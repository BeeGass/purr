//! Random requests of ordinary users, sane ones with a few fields pushed to the extreme, fed
//! to the real controller. Whatever they ask for, it must not give up, panic, take long, or
//! lose track of itself: the recorded events must give back its state.

mod requests;

use std::collections::BTreeMap;
use std::time::Instant;

use purr_core::cluster::{
    ClusterConfig, CountConfig, DeviceConfig, NodeConfig, Params, PartitionConfig, PriorityWeights,
};
use purr_core::ids::{ConnId, NodeIdx, Run};
use purr_core::job::{EndCause, Exit, Job, NodeEnd};
use purr_core::machine::{Caller, Core, Effect, Input};
use purr_core::msg::{
    CtlMsg, GpuMem, GpuReport, GpuState, GpuUse, Hardware, NodeHello, NodeMsg, Reply, Report,
    Request,
};
use purr_core::spec::{Cred, MemReq};
use purr_core::state::State;
use purr_core::time::{Span, Time};
use purr_core::topology::Topology;
use purr_core::view::ScopeFilter;

use crate::rng::Rng;

/// The longest one input and what follows from it may take, in a debug build.
const SLOWEST_MS: u128 = 5_000;

const NODES: u32 = 3;
const CORES: u16 = 8;
const MEM_MB: u64 = 32_000;

/// What a history did.
#[derive(Clone, Debug, Default)]
pub struct Stats {
    /// Requests of users.
    pub requests: u64,
    /// Jobs that were queued.
    pub accepted: u64,
    /// Runs that began.
    pub launches: u64,
    /// Controller restarts.
    pub restarts: u64,
    /// The longest a request or a pass took, in milliseconds.
    pub slowest_ms: u128,
    /// What that was.
    pub slowest: String,
}

// GUARDRAIL-ALLOW(DESIGN-STRINGLY-ERR): owner=API-DESIGN reason=preserves simulator CLI Result<_, String> contract
/// Plays one history of `steps` inputs.
///
/// # Errors
/// Says what the controller did that it must not do.
pub fn run(seed: u64, steps: u32) -> Result<Stats, String> {
    let mut fuzz = Fuzz::new(seed);
    for step in 0..steps {
        fuzz.step().map_err(|e| format!("step {step}: {e}"))?;
        if fuzz.stats.slowest_ms > SLOWEST_MS {
            let (took, what) = (fuzz.stats.slowest_ms, &fuzz.stats.slowest);
            return Err(format!("step {step} took {took} ms: {what}"));
        }
    }
    fuzz.check_replay()?;
    Ok(fuzz.stats)
}

struct Fuzz {
    rng: Rng,
    config: ClusterConfig,
    core: Core,
    now: Time,
    /// Every event applied as it was made.
    shadow: State,
    /// Runs the nodes hold, and why each was told to end.
    running: BTreeMap<(NodeIdx, Run), Option<EndCause>>,
    /// Connections that are open for something.
    conns: Vec<ConnId>,
    next_conn: u64,
    stats: Stats,
    /// Every input is printed before it is given.
    trace: bool,
}

fn config(rng: &mut Rng) -> ClusterConfig {
    let nodes: Vec<NodeConfig> = (0..NODES)
        .map(|i| {
            let mut n = NodeConfig::simple(&format!("n{i}"), CORES, 2, MEM_MB);
            n.devices = vec![DeviceConfig {
                kind: "gpu".into(),
                model: None,
                file: None,
                units: 96,
                shared_as: Some("shard".into()),
            }];
            n.counts = vec![CountConfig {
                kind: "lic".into(),
                model: None,
                count: 4,
            }];
            n.features = vec![["alpha", "beta", "gamma"][i as usize].into()];
            n
        })
        .collect();
    let names: Vec<String> = nodes.iter().map(|n| n.name.clone()).collect();
    let part = |name: &str| PartitionConfig::simple(name, names.clone());
    let mut main = part("main");
    main.default = true;
    let mut debug = part("debug");
    debug.default = false;
    debug.priority_tier = 2;
    debug.max_time = Span::from_mins(2);
    let mut spare = part("spare");
    spare.default = false;
    spare.sharing.spare = true;
    spare.sharing.grace = Span::from_secs(rng.range(0, 30));
    let mut lend = part("lend");
    lend.default = false;
    lend.sharing.lend = true;
    let mut agents = part("agents");
    agents.default = false;
    agents.require_scope = true;
    let mut small = part("small");
    small.default = false;
    small.max_nodes = Some(1);
    small.allow_gids = vec![1001];
    small.max_mem = Some(MemReq::PerNode(8_000));
    let mut kept = part("kept");
    kept.default = false;
    kept.require_reservation = true;
    let weight = |rng: &mut Rng| *rng.pick(&[0, 1000, 1_000_000, u32::MAX]).unwrap_or(&0);
    let params = Params {
        min_job_age: Span::from_secs(rng.range(0, 5)),
        over_time: Span::from_secs(rng.range(0, 2)),
        operators: vec![2000],
        reserve_depth: *rng.pick(&[0, 1, 4, 100, u32::MAX]).unwrap_or(&100),
        requeue: rng.percent(70),
        max_requeue: rng.below(4) as u32,
        kill_invalid_dep: rng.percent(30),
        max_jobs: *rng.pick(&[50, 2000, 10_000]).unwrap_or(&2000),
        licenses: vec![
            ("tool".into(), 4),
            ("disk".into(), *rng.pick(&[0, 1, u32::MAX]).unwrap_or(&1)),
        ],
        allow_zero_lic: rng.percent(20),
        weights: PriorityWeights {
            age: weight(rng),
            job_size: weight(rng),
            partition: weight(rng),
            favor_small: rng.percent(50),
            max_age: Span::from_mins(rng.range(0, 10_000)),
            ..PriorityWeights::default()
        },
        ..Params::default()
    };
    ClusterConfig {
        name: "fuzz".into(),
        nodes,
        partitions: vec![main, debug, spare, lend, agents, small, kept],
        gres_types: vec!["gpu".into(), "shard".into(), "lic".into()],
        params,
        topology: Topology::default(),
    }
}

impl Fuzz {
    fn new(seed: u64) -> Self {
        let mut rng = Rng::new(seed);
        let config = config(&mut rng);
        let now = Time(1_000_000);
        let core = Core::new(config.clone(), State::default(), now);
        let mut fuzz = Self {
            rng,
            config,
            core,
            now,
            shadow: State::default(),
            running: BTreeMap::new(),
            conns: Vec::new(),
            next_conn: 1000,
            stats: Stats::default(),
            trace: std::env::var_os("FUZZ_TRACE").is_some(),
        };
        // Nothing has gone wrong before the first step, and nothing can in it.
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=initial empty-state absorb before step 0 cannot fail
        let _ = fuzz.absorb();
        for node in 0..NODES {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=initial node hello registration before step 0 cannot fail
            let _ = fuzz.hello(NodeIdx(node));
        }
        fuzz
    }

    fn hello(&mut self, node: NodeIdx) -> Result<(), String> {
        let running = self
            .running
            .keys()
            .filter(|(n, _)| *n == node)
            .map(|(_, run)| *run)
            .collect();
        let hello = NodeHello {
            name: format!("n{}", node.0),
            version: env!("CARGO_PKG_VERSION").into(),
            epoch: [7; 16],
            hardware: Hardware {
                sockets: 1,
                cores_per_socket: CORES,
                threads_per_core: 2,
                mem_mb: MEM_MB,
                ..Hardware::default()
            },
            running,
            finished: Vec::new(),
        };
        let conn = ConnId(u64::from(node.0) + 1);
        self.core.handle(
            self.now,
            Input::Hello {
                conn,
                hello: Box::new(hello),
            },
        );
        self.settle()
    }

    /// Takes what the controller produced, and does to the simulated nodes what it says.
    fn absorb(&mut self) -> Result<(), String> {
        let out = self.core.take();
        if let Some(why) = out.fatal {
            return Err(format!("the controller gave up: {why}"));
        }
        for event in &out.events {
            self.shadow
                .apply(event)
                .map_err(|e| format!("{e}: {event:?}"))?;
        }
        for effect in out.effects {
            match effect {
                Effect::Launch { node, info, .. } => {
                    self.stats.launches += 1;
                    self.running.insert((node, info.run), None);
                }
                Effect::ToNode(node, CtlMsg::End { run, cause }) => {
                    self.running.insert((node, run), Some(cause));
                }
                Effect::Reply(_, Reply::Submitted { .. }) => self.stats.accepted += 1,
                Effect::Reply(_, _)
                | Effect::Accept(_, _)
                | Effect::Refuse(_, _)
                | Effect::ToNode(_, _)
                | Effect::History(_)
                | Effect::Prolog(_)
                | Effect::Epilog(_)
                | Effect::Log(_)
                | Effect::Trigger(_)
                | Effect::NodeHistory(_) => {}
            }
        }
        Ok(())
    }

    fn settle(&mut self) -> Result<(), String> {
        let begun = Instant::now();
        self.core.settle(self.now);
        self.note_time(begun, || "a pass".into());
        self.absorb()
    }

    fn note_time(&mut self, begun: Instant, what: impl FnOnce() -> String) {
        let took = begun.elapsed().as_millis();
        if took > self.stats.slowest_ms {
            self.stats.slowest_ms = took;
            self.stats.slowest = what().chars().take(400).collect();
        }
    }

    fn advance(&mut self) -> Result<(), String> {
        let ms = match self.rng.weighted(&[60, 30, 8, 2]) {
            0 => self.rng.range(0, 200),
            1 => self.rng.range(200, 60_000),
            2 => self.rng.range(60_000, 3_600_000),
            _ => self.rng.range(3_600_000, 400 * 86_400_000),
        };
        let until = self.now + Span(ms);
        // From one deadline to the next, but not forever if they come without end.
        for _ in 0..1000 {
            match self.core.next_deadline() {
                Some(t) if t <= until => {
                    self.now = self.now.max(t);
                    self.settle()?;
                }
                _ => break,
            }
        }
        self.now = until;
        self.settle()
    }

    /// One input.
    fn step(&mut self) -> Result<(), String> {
        self.advance()?;
        match self.rng.weighted(&[60, 4, 4, 14, 2, 6, 1, 1]) {
            0 => self.request(),
            1 => self.enter(),
            2 => self.close(),
            3 => self.node_report(),
            4 => self.gpu_report(),
            5 => self.query(),
            6 => self.restart()?,
            _ => self.reconfigure(),
        }
        self.settle()
    }

    fn request(&mut self) {
        self.stats.requests += 1;
        let mut caller = self.caller();
        let request = self.random_request(&caller);
        // Only operators get anywhere with reservations.
        if matches!(request, Request::Reserve(_) | Request::Unreserve(_)) && self.rng.percent(80) {
            caller = Caller::from(Cred::default());
        }
        let conn = self.conn();
        if self.trace {
            let short: String = format!("{request:?}").chars().take(600).collect();
            eprintln!("{} by {:?}: {short}", self.now.0, caller.cred.uid);
        }
        let copy = request.clone();
        let input = Input::Request {
            conn,
            caller,
            request,
        };
        let begun = Instant::now();
        self.core.handle(self.now, input);
        self.note_time(begun, || format!("{copy:?}"));
    }

    fn enter(&mut self) {
        let caller = self.caller();
        let path = self.scope_path();
        if self.core.may_enter(&caller, &path).is_ok() {
            let conn = self.conn();
            let uid = caller.cred.uid;
            self.core.handle(
                self.now,
                Input::Entered {
                    conn,
                    uid,
                    path,
                    job: None,
                },
            );
        }
    }

    fn close(&mut self) {
        if !self.conns.is_empty() {
            let at = self.rng.below(self.conns.len() as u64) as usize;
            let conn = self.conns.swap_remove(at);
            self.core.handle(self.now, Input::Closed(conn));
        }
    }

    fn node_report(&mut self) {
        if self.running.is_empty() {
            return;
        }
        let at = self.rng.below(self.running.len() as u64) as usize;
        let Some((&(node, run), &cause)) = self.running.iter().nth(at) else {
            return;
        };
        self.running.remove(&(node, run));
        let end = match (cause, self.rng.weighted(&[60, 15, 10, 5, 5, 5])) {
            (Some(EndCause::Yield), _) => NodeEnd::Yielded,
            (_, 0 | 1) => NodeEnd::Ended,
            (_, 2) => NodeEnd::TimeLimit,
            (_, 3) => NodeEnd::OutOfMemory,
            (_, 4) => NodeEnd::BadNode,
            _ => NodeEnd::Lost,
        };
        let code = if self.rng.percent(60) {
            0
        } else {
            self.rng.below(256) as u8
        };
        let report = Report {
            run,
            end,
            exit: Exit { code, signal: 0 },
            ..Report::default()
        };
        self.node_says(node, NodeMsg::Report(Box::new(report)));
    }

    fn gpu_report(&mut self) {
        let node = NodeIdx(self.rng.below(u64::from(NODES)) as u32);
        let state = GpuState {
            mem_mb: 98_304,
            used_mb: self.large().min(98_304),
            quiet: self.rng.percent(50),
            ..GpuState::default()
        };
        let runs: Vec<Run> = self
            .running
            .keys()
            .filter(|k| k.0 == node)
            .map(|k| k.1)
            .collect();
        let runs = runs
            .into_iter()
            .map(|run| GpuUse {
                run,
                memory: vec![GpuMem {
                    device: 0,
                    used_mb: self.large(),
                    peak_mb: self.large(),
                }],
                busy: self.rng.below(101) as u8,
                idle: self.span(),
                frozen: self.rng.percent(10),
            })
            .collect();
        let report = GpuReport {
            devices: vec![Some(state)],
            runs,
        };
        self.node_says(node, NodeMsg::Gpus(Box::new(report)));
    }

    fn node_says(&mut self, node: NodeIdx, msg: NodeMsg) {
        let conn = ConnId(u64::from(node.0) + 1);
        self.core.handle(self.now, Input::Node { conn, node, msg });
    }

    /// What the controller is asked on behalf of users without changing anything.
    fn query(&mut self) {
        match self.rng.weighted(&[50, 25, 25]) {
            0 => {
                let id = self.job_id();
                // The controller asks with its own clock.
                let now = self.now;
                let begun = Instant::now();
                self.core.explain(id, now);
                self.note_time(begun, || format!("explain {id}"));
            }
            1 => {
                let filter = ScopeFilter {
                    uid: self.rng.percent(50).then(|| self.uid()),
                    within: self.rng.percent(50).then(|| self.scope_path()),
                };
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=fuzz driver exercises scopes() query path
                let _ = self.core.scopes(&filter);
            }
            _ => {
                let caller = self.caller();
                let path = self.scope_path();
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=fuzz query discards authorization result after checking it does not panic
                let _ = self.core.may_enter(&caller, &path);
            }
        }
    }

    /// The controller starts again from what was recorded, and the nodes register again.
    fn restart(&mut self) -> Result<(), String> {
        self.check_replay()?;
        self.stats.restarts += 1;
        self.core = Core::new(self.config.clone(), self.shadow.clone(), self.now);
        self.conns.clear();
        self.absorb()?;
        for node in 0..NODES {
            self.hello(NodeIdx(node))?;
        }
        Ok(())
    }

    /// The administrator changes the size of a node, or a partition's limits.
    fn reconfigure(&mut self) {
        let at = self.rng.below(u64::from(NODES)) as usize;
        let cores = *self.rng.pick(&[1, 4, CORES]).unwrap_or(&CORES);
        self.config.nodes[at].cores_per_socket = cores;
        let p = self.rng.below(self.config.partitions.len() as u64) as usize;
        let part = &mut self.config.partitions[p];
        part.max_time = *self
            .rng
            .pick(&[Span::UNLIMITED, Span::from_mins(2), Span(0)])
            .unwrap_or(&Span::UNLIMITED);
        let config = Box::new(self.config.clone());
        self.core.handle(self.now, Input::Configured(config));
    }

    fn check_replay(&mut self) -> Result<(), String> {
        let live = self.core.state();
        let replay = &self.shadow;
        let differ = |what: &str| Err(format!("the events do not give back the {what}"));
        if live.jobs.len() != replay.jobs.len() {
            return differ("jobs");
        }
        for (a, b) in replay.jobs.iter().zip(live.jobs.iter()) {
            let mut a = Job::clone(a);
            a.reason = b.reason;
            if a != **b {
                return Err(format!("the events give {a:?}, the controller has {b:?}"));
            }
        }
        if live.arrays != replay.arrays {
            return differ("arrays");
        }
        if live.scopes != replay.scopes {
            return differ("scopes");
        }
        if live.keys != replay.keys {
            return differ("keys");
        }
        if live.reservations != replay.reservations {
            return differ("reservations");
        }
        if live.outcomes != replay.outcomes {
            return differ("outcomes");
        }
        if live.nodes != replay.nodes {
            return differ("nodes");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A sample of what `purr-sim fuzz` plays by the thousand.
    #[test]
    fn extreme_requests_break_nothing() {
        for seed in 0..8 {
            // Shown if the state machine panics, which carries no seed of its own.
            println!("purr-sim fuzz --seed {seed} --steps 600");
            assert_eq!(run(seed, 600).err(), None, "seed {seed}");
        }
    }
}
