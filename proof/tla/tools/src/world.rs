//! The world around the controller: how a history starts, and what can be asked of it.

mod choice;
mod controller;
mod parts;
mod step;

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use purr_core::cluster::{ClusterConfig, NodeAdmin, NodeConfig, PartitionConfig};
use purr_core::event::Event;
use purr_core::ids::{ConnId, JobId, NodeIdx};
use purr_core::job::{Exit, NodeEnd};
use purr_core::machine::{Caller, Core, Input};
use purr_core::msg::{Hardware, NodeHello, Report};
use purr_core::spec::{Cred, JobKind, JobSpec, MemReq, Resources};
use purr_core::state::State;
use purr_core::time::{Span, Time};

use crate::tla::R;
use crate::{JOBS, NODES, Res, Rng, SALLOC, SRUN, TIED, USER, WIDE, is_srun};
use parts::{Batch, Budget, Client, Daemon, Net, Order};

pub(crate) struct World {
    cfg: ClusterConfig,
    core: Core,
    now: i64,
    /// Every event of the core, and how much of it is on disk.
    log: Vec<Event>,
    durable: usize,
    pending: VecDeque<Batch>,
    /// The connection of each node's last released `Accept`.
    released: [u32; NODES],
    net: [Net; NODES],
    node: [Daemon; NODES],
    client: [Client; JOBS as usize],
    /// The connection of the client of each interactive job, `vol.owner`.
    owner: BTreeMap<u32, ConnId>,
    /// Jobs a client was told about, and those whose end someone heard.
    acked: BTreeSet<u32>,
    told_end: BTreeSet<u32>,
    silent_due: [Option<i64>; NODES],
    /// The core's timers for lost links. It keeps the entry of a link that came back, so
    /// the order in which it gets to two nodes goes by their oldest entries.
    silent_queue: BTreeSet<(i64, usize)>,
    orphan_due: BTreeMap<u32, i64>,
    /// Nodes of each run, to turn ranks into nodes.
    alloc: BTreeMap<R, Vec<usize>>,
    next_conn: u64,
    left: Budget,
    /// Never declare a node down whose runs may still be alive.
    strict: bool,
    no_requeue: bool,
    rng: Rng,
    pub(crate) steps: Vec<String>,
}

fn node_conn(n: usize, c: u32) -> ConnId {
    ConnId((n as u64 + 1) * 1000 + u64::from(c))
}

fn root() -> Caller {
    Caller::from(Cred::default())
}

fn user() -> Caller {
    Caller::from(Cred {
        uid: USER,
        gid: USER,
        groups: Vec::new(),
    })
}

fn config(rts: u8) -> ClusterConfig {
    let names: Vec<String> = (1..=NODES).map(|i| format!("n{i}")).collect();
    let mut cfg = ClusterConfig {
        name: "trace".into(),
        nodes: names
            .iter()
            .map(|n| NodeConfig::simple(n, 2, 1, 1000))
            .collect(),
        partitions: vec![PartitionConfig::simple("main", names)],
        ..ClusterConfig::default()
    };
    cfg.params.return_to_service = rts;
    cfg.params.min_job_age = Span(0);
    cfg
}

impl World {
    pub(crate) fn new(seed: u64, strict: bool, rts: u8, no_requeue: bool) -> Res<Self> {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        for _ in 0..8 {
            rng.next();
        }
        let cfg = config(rts);
        let budget = |rng: &mut Rng, most: u32| rng.below(most as usize + 1) as u32;
        let left = Budget {
            crash: budget(&mut rng, 2),
            cut: budget(&mut rng, 4),
            dcrash: budget(&mut rng, 2),
            reboot: budget(&mut rng, 1),
            spool: budget(&mut rng, 1),
            badlaunch: budget(&mut rng, 1),
            cancel: budget(&mut rng, 2),
            requeue: budget(&mut rng, 2),
            die: budget(&mut rng, 3),
            admin: budget(&mut rng, 2),
            suspend: budget(&mut rng, 3),
        };
        let core = Core::new(cfg.clone(), State::default(), Time(0));
        let mut w = Self {
            cfg,
            core,
            now: 0,
            log: Vec::new(),
            durable: 0,
            pending: VecDeque::new(),
            released: [0; NODES],
            net: Default::default(),
            node: Default::default(),
            client: [Client::None; JOBS as usize],
            owner: BTreeMap::new(),
            acked: BTreeSet::new(),
            told_end: BTreeSet::new(),
            silent_due: [None; NODES],
            silent_queue: BTreeSet::new(),
            orphan_due: BTreeMap::new(),
            alloc: BTreeMap::new(),
            next_conn: 0,
            left,
            strict,
            no_requeue,
            rng,
            steps: Vec::new(),
        };
        // Both nodes register and everything is stored: the specification's `Init`.
        for n in 0..NODES {
            w.node[n].up = true;
            w.net[n] = Net {
                conn: 1,
                last: 1,
                ..Net::default()
            };
            let hello = Self::hello_for(n, 0, 0, &[], &[]);
            let input = Input::Hello {
                conn: node_conn(n, 1),
                hello: Box::new(hello),
            };
            w.control(Some(input), None)?;
        }
        while w.release() {}
        let seen = |e: &&Event| matches!(e, Event::NodeSeen { .. });
        if w.released != [1, 1] || w.log.iter().filter(seen).count() != NODES {
            return Err(format!("unexpected start: {:?}", w.log));
        }
        w.steps.clear();
        Ok(w)
    }

    fn hello_for(
        n: usize,
        epoch: u8,
        boot: u8,
        running: &[R],
        finished: &[(R, NodeEnd, u8)],
    ) -> NodeHello {
        let report = |&(r, end, code): &(R, NodeEnd, u8)| Report {
            run: r.run(),
            end,
            exit: Exit { code, signal: 0 },
            ..Report::default()
        };
        NodeHello {
            name: format!("n{}", n + 1),
            version: String::new(),
            epoch: [epoch; 16],
            hardware: Hardware {
                sockets: 1,
                cores_per_socket: 2,
                threads_per_core: 1,
                mem_mb: 1000,
                booted: Time(i64::from(boot)),
                ..Hardware::default()
            },
            running: running.iter().map(|r| r.run()).collect(),
            finished: finished.iter().map(report).collect(),
        }
    }

    fn spec_for(&self, j: u32) -> JobSpec {
        let wide = j == WIDE || j == SRUN || j == TIED;
        let nodes = if wide { 2 } else { 1 };
        JobSpec {
            name: format!("job{j}"),
            kind: if is_srun(j) {
                JobKind::Run
            } else if j == SALLOC {
                JobKind::Alloc
            } else {
                JobKind::Batch
            },
            limit: Some(Span::from_secs(3600)),
            requeue: (self.no_requeue && j == 1).then_some(false),
            tied: j == TIED,
            res: Resources {
                min_nodes: nodes,
                max_nodes: Some(nodes),
                ntasks: Some(nodes),
                cpus_per_task: Some(1),
                mem: Some(MemReq::PerNode(100)),
                ..Resources::default()
            },
            ..JobSpec::default()
        }
    }

    fn job(&self, j: u32) -> Option<&purr_core::job::Job> {
        self.core.state().jobs.get(JobId(j)).map(|job| &**job)
    }

    fn admin(&self, n: usize) -> NodeAdmin {
        self.core
            .state()
            .nodes
            .get(n)
            .map_or(NodeAdmin::Up, |r| r.status.admin)
    }

    fn link(&self, n: usize) -> Option<ConnId> {
        self.core.link(NodeIdx(n as u32)).and_then(|l| l.conn)
    }

    fn broken(&self, n: usize, conn: ConnId) -> bool {
        conn != node_conn(n, self.net[n].conn) || self.net[n].cut
    }

    /// Nothing of a run is left on the node or can still appear there.
    fn dead(&self, n: usize) -> bool {
        self.node[n].shep.is_empty()
            && self.node[n].todo.is_empty()
            && !self.net[n]
                .down
                .iter()
                .any(|m| matches!(m, Order::Launch(_)))
    }
}
