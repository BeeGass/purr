//! A cluster in which everything but the controller's state machine is simulated: nodes
//! that follow the rules of the node daemon, users, a network that loses connections, a
//! log that becomes durable some time after it is written, and a controller process that
//! crashes and recovers.
//!
//! One seed decides everything, so a failing history plays again exactly.

mod accounting;
mod agent;
mod books;
mod chaos;
mod check;
mod client;
mod ctl;
mod network;
mod node;
mod reserve;
mod setup;
mod trace;

use std::collections::{BTreeMap, BTreeSet};

use purr_core::cluster::ClusterConfig;
use purr_core::ids::{ConnId, JobId, Run};
use purr_core::job::Exit;
use purr_core::msg::{CtlMsg, NodeHello, NodeMsg, Reply, Request};
use purr_core::spec::{Cred, JobSpec};
use purr_core::time::{Span, Time};

use crate::rng::Rng;
use setup::{START, Setup};

/// What one history showed.
pub struct Report {
    /// The first promise that was broken.
    pub failure: Option<String>,
    /// How often each kind of thing happened.
    pub counts: BTreeMap<&'static str, u64>,
}

/// Plays the history of `seed`. With `trace`, every step is written there, and the steps
/// remain even if the state machine panics.
#[must_use]
pub fn play(seed: u64, trace: Option<&mut Vec<String>>) -> Report {
    let mut world = World::new(seed, trace);
    world.run();
    Report {
        failure: world.failure,
        counts: world.counts,
    }
}

/// Who is at the far end of a connection to the controller.
#[derive(Clone, Copy, Debug)]
enum Peer {
    Node(usize),
    Client(usize),
}

/// One direction of a connection delivers in order until it is cut, after which nothing
/// more arrives, not even what was on its way.
#[derive(Debug)]
struct Wire {
    peer: Peer,
    cut_to_ctl: bool,
    cut_to_peer: bool,
    last_to_ctl: Time,
    last_to_peer: Time,
}

#[derive(Debug)]
enum Msg {
    Hello(Box<NodeHello>),
    Node(NodeMsg),
    Request(Cred, Request),
    /// A connection goes into a scope; the job is the one that the sender runs in.
    Enter(Cred, String, Option<JobId>),
    /// A daemon of another version knocks, under this node name.
    Outdated(String),
    Ctl(Box<CtlMsg>),
    Reply(Box<Reply>),
}

#[derive(Debug)]
enum Action {
    Deliver {
        conn: ConnId,
        to_ctl: bool,
        msg: Msg,
    },
    /// One end finds out that a connection is gone.
    Notice {
        conn: ConnId,
        at_ctl: bool,
    },
    Settle(u32),
    Synced(u32),
    Wake(u32, Time),
    CtlStart,
    DaemonStart {
        node: usize,
        life: u32,
    },
    Connect {
        node: usize,
        life: u32,
    },
    /// Unless it has been off since.
    PowerOff {
        node: usize,
        boots: u32,
    },
    PowerOn {
        node: usize,
    },
    ProcDue {
        node: usize,
        run: Run,
        timer: u64,
    },
    Healed {
        node: usize,
    },
    Restored {
        node: usize,
    },
    Client(usize),
    Attach {
        client: usize,
        node: usize,
        run: Run,
    },
    ClientGone {
        node: usize,
        run: Run,
    },
    Arrival,
    Fault,
    /// The operator puts things right after the faults have stopped.
    Tidy,
    /// The node daemons report what their GPUs do.
    Measure,
}

struct World<'a> {
    rng: Rng,
    now: Time,
    agenda: BTreeMap<(Time, u64), Action>,
    seq: u64,
    wires: BTreeMap<ConnId, Wire>,
    conns: u64,
    ctl: Option<ctl::Ctl>,
    /// Counts controller processes, so that plans of a dead one are dropped.
    life: u32,
    disk: ctl::Disk,
    /// The configuration file.
    config: ClusterConfig,
    original: ClusterConfig,
    nodes: Vec<node::Node>,
    clients: Vec<client::Client>,
    facts: check::Facts,
    /// What the controller that runs has said and seen of scopes, keys and tied jobs.
    books: books::Books,
    /// What was submitted with each key, by user.
    keyed: BTreeMap<(u32, String), JobSpec>,
    /// Runs that may stay in a reservation, because it was made with `IGNORE_JOBS`.
    ignored: BTreeSet<(Run, String)>,
    /// Runs whose limit an administrator has changed.
    stretched: BTreeSet<Run>,
    /// `OverTimeLimit` when that was last looked at.
    over_time: Span,
    /// When the controller last settled.
    settled_at: Time,
    setup: Setup,
    /// The exit status each `salloc` command gave back.
    released: BTreeMap<JobId, Vec<Exit>>,
    /// Since when nothing breaks any more.
    calm: Option<Time>,
    slow_log_until: Time,
    counts: BTreeMap<&'static str, u64>,
    trace: Option<&'a mut Vec<String>>,
    failure: Option<String>,
}

impl<'a> World<'a> {
    fn new(seed: u64, trace: Option<&'a mut Vec<String>>) -> Self {
        let mut rng = Rng::new(seed);
        let mut setup = Setup::new(&mut rng);
        let mut config = setup::config(&setup, &mut rng);
        let nodes = (setup.nodes.iter().enumerate())
            .map(|(i, shape)| node::Node::new(i, *shape, &mut rng))
            .collect();
        let mut books = Rng::new(seed ^ 0x6163_636f_756e_7473);
        setup.accounting = books.percent(35);
        if setup.accounting {
            accounting::configure(&mut config, &mut books);
        }
        // Leave the other histories, including their stream of random numbers, untouched.
        let mut budgets = Rng::new(seed ^ 0x6275_6467_6574);
        if budgets.percent(20) {
            setup::budgets(&mut config, &mut budgets);
        }
        Self {
            rng,
            now: START,
            agenda: BTreeMap::new(),
            seq: 0,
            wires: BTreeMap::new(),
            conns: 0,
            ctl: None,
            life: 0,
            disk: ctl::Disk::default(),
            original: config.clone(),
            config,
            nodes,
            clients: Vec::new(),
            facts: check::Facts::default(),
            books: books::Books::default(),
            keyed: BTreeMap::new(),
            ignored: BTreeSet::new(),
            stretched: BTreeSet::new(),
            over_time: Span(0),
            settled_at: START,
            setup,
            released: BTreeMap::new(),
            calm: None,
            slow_log_until: START,
            counts: BTreeMap::new(),
            trace,
            failure: None,
        }
    }

    fn run(&mut self) {
        self.boot();
        let end = START + self.setup.horizon;
        while self.failure.is_none() && self.step(end) {}
        if self.failure.is_none() {
            self.calm_down();
        }
        let deadline = self.now + Span::from_mins(3 * 24 * 60);
        let mut quiet_since = None;
        while self.failure.is_none() {
            if self.at_rest() {
                // Let late messages and purges happen before looking.
                if self.now - *quiet_since.get_or_insert(self.now) > Span::from_mins(10) {
                    break;
                }
            } else {
                quiet_since = None;
            }
            if !self.step(deadline) {
                break;
            }
        }
        if self.failure.is_none() {
            self.check_end();
        }
    }

    fn boot(&mut self) {
        self.start_ctl();
        if self.setup.accounting {
            self.open_accounts();
        }
        for node in 0..self.nodes.len() {
            let soon = Span(self.rng.range(0, 500));
            self.later(soon, Action::DaemonStart { node, life: 0 });
        }
        let first = Span(self.rng.range(0, 1_000));
        self.later(first, Action::Arrival);
        if self.setup.troubles.iter().any(|w| *w > 0) {
            let first = Span(self.rng.range(0, 2 * self.setup.fault_every.0));
            self.later(first, Action::Fault);
        }
        if self.setup.guests {
            self.later(Span(1_000), Action::Measure);
        }
    }

    /// Performs the next action unless it lies after `until`.
    fn step(&mut self, until: Time) -> bool {
        if self
            .agenda
            .first_key_value()
            .is_none_or(|((at, _), _)| *at > until)
        {
            return false;
        }
        let Some(((at, _), action)) = self.agenda.pop_first() else {
            return false;
        };
        self.now = self.now.max(at);
        self.count("actions");
        self.perform(action);
        self.check_nodes();
        true
    }

    fn perform(&mut self, action: Action) {
        match action {
            Action::Deliver { conn, to_ctl, msg } => self.deliver(conn, to_ctl, msg),
            Action::Notice { conn, at_ctl } => self.notice(conn, at_ctl),
            Action::Settle(life) if life == self.life => self.settle(),
            Action::Synced(life) if life == self.life => self.synced(),
            Action::Wake(life, at) if life == self.life => self.wake(at),
            Action::Settle(_) | Action::Synced(_) | Action::Wake(..) => {}
            Action::CtlStart => self.start_ctl(),
            Action::DaemonStart { node, life } => self.daemon_start(node, life),
            Action::Connect { node, life } => self.node_connect(node, life),
            Action::PowerOff { node, boots } => self.power_off(node, boots),
            Action::PowerOn { node } => self.power_on(node),
            Action::ProcDue { node, run, timer } => {
                let mut out = Vec::new();
                self.nodes[node].due(run, timer, self.now, &mut out);
                self.node_out(node, out);
            }
            Action::Healed { node } => self.nodes[node].cut_off = false,
            Action::Restored { node } => self.restore_hardware(node),
            Action::Client(id) => self.client_wake(id),
            Action::Attach { client, node, run } => self.attach(client, node, run),
            Action::ClientGone { node, run } => {
                let mut out = Vec::new();
                self.nodes[node].client_gone(run, &mut out);
                self.node_out(node, out);
            }
            Action::Arrival => {
                if self.calm.is_none() {
                    self.arrive();
                    let next = Span(self.rng.range(0, 2 * self.setup.arrive_every.0));
                    self.later(next, Action::Arrival);
                }
            }
            Action::Fault => {
                if self.calm.is_none() {
                    self.fault();
                    let next = Span(self.rng.range(0, 2 * self.setup.fault_every.0));
                    self.later(next, Action::Fault);
                }
            }
            Action::Tidy => self.tidy(),
            Action::Measure => {
                for n in 0..self.nodes.len() {
                    let mut out = Vec::new();
                    self.nodes[n].measure(self.now, &mut self.rng, &mut out);
                    self.node_out(n, out);
                }
                // Until there is nothing left to measure.
                if self.calm.is_none() || !self.at_rest() {
                    let next = Span(self.rng.range(500, 5_000));
                    self.later(next, Action::Measure);
                }
            }
        }
    }

    fn at(&mut self, at: Time, action: Action) {
        self.seq += 1;
        self.agenda.insert((at, self.seq), action);
    }

    fn later(&mut self, delay: Span, action: Action) {
        self.at(self.now + delay, action);
    }

    fn count(&mut self, what: &'static str) {
        *self.counts.entry(what).or_insert(0) += 1;
    }

    /// Adds a line to the trace.
    fn note(&mut self, line: impl FnOnce() -> String) {
        if let Some(trace) = &mut self.trace {
            let t = (self.now - START).0;
            trace.push(format!("{:>9}.{:03}  {}", t / 1000, t % 1000, line()));
        }
    }

    fn fail(&mut self, why: impl Into<String>) {
        if self.failure.is_none() {
            let why = why.into();
            self.note(|| format!("BROKEN: {why}"));
            self.failure = Some(why);
        }
    }

    // --- nodes ------------------------------------------------------------------------

    fn daemon_start(&mut self, n: usize, life: u32) {
        let node = &mut self.nodes[n];
        if node.life != life || !node.powered || node.running {
            return;
        }
        node.start_daemon();
        self.note(|| format!("n{n}: daemon starts"));
        self.later(Span(0), Action::Connect { node: n, life });
    }

    fn reconnect(&mut self, n: usize) {
        let delay = Span(if self.rng.percent(80) {
            self.rng.range(50, 2_000)
        } else {
            self.rng.range(2_000, 30_000)
        });
        let life = self.nodes[n].life;
        self.later(delay, Action::Connect { node: n, life });
    }

    fn node_connect(&mut self, n: usize, life: u32) {
        let node = &self.nodes[n];
        if node.life != life || !node.running || node.conn.is_some() {
            return;
        }
        if node.cut_off {
            return self.reconnect(n);
        }
        let Some(conn) = self.connect(Peer::Node(n)) else {
            return self.reconnect(n);
        };
        self.nodes[n].conn = Some(conn);
        if self.now < self.nodes[n].outdated_until {
            let name = self.nodes[n].name();
            self.note(|| format!("n{n}: knocks with another version on {conn}"));
            return self.send(conn, true, Msg::Outdated(name));
        }
        let hello = self.nodes[n].hello();
        self.note(|| {
            let done: Vec<String> = hello.finished.iter().map(|r| r.run.to_string()).collect();
            let running: Vec<String> = hello.running.iter().map(Run::to_string).collect();
            format!("n{n}: hello running {running:?} finished {done:?} on {conn}")
        });
        self.send(conn, true, Msg::Hello(Box::new(hello)));
    }

    fn odds(&self) -> node::Odds {
        node::Odds {
            bad_launch: if self.calm.is_some() {
                0
            } else {
                self.setup.bad_launch
            },
            unkillable: if self.calm.is_some() {
                0
            } else {
                self.setup.unkillable
            },
            longest_work: self.calm.map(|_| Span::from_mins(1)),
            kill_wait: self.original.params.kill_wait,
        }
    }

    fn node_receive(&mut self, n: usize, msg: CtlMsg) {
        let odds = self.odds();
        let mut out = Vec::new();
        self.note(|| format!("n{n}: <- {}", trace::order(&msg)));
        let welcomed = self.nodes[n].welcomed;
        match msg {
            CtlMsg::Welcome { params, .. } => self.nodes[n].welcome(&params, &mut out),
            CtlMsg::Refused(_) => {
                self.nodes[n].disconnected();
                if self.now < self.nodes[n].outdated_until {
                    // It knocks again well within any node timeout.
                    let again = Span(self.rng.range(1_000, 5_000));
                    let life = self.nodes[n].life;
                    self.later(again, Action::Connect { node: n, life });
                } else {
                    self.reconnect(n);
                }
            }
            _ if !welcomed => self.fail(format!("n{n} got an order before its welcome")),
            CtlMsg::Seed(..)
            | CtlMsg::Invite { .. }
            | CtlMsg::ArmCancel(..)
            | CtlMsg::SpreadCancel(..)
            | CtlMsg::Reboot(_) => {
                self.fail("relay transport is outside the pure controller");
            }
            CtlMsg::Probe(_) | CtlMsg::AbortProbe(_) => {
                self.fail("node qualification needs a probe fixture");
            }
            CtlMsg::Launch(l) => {
                self.nodes[n].launch(&l, self.now, &mut self.rng, odds, &mut out);
            }
            CtlMsg::End { run, cause } => {
                self.nodes[n].end(run, cause, self.now, &mut self.rng, odds, &mut out);
            }
            CtlMsg::Signal { run, signal, .. } => {
                self.nodes[n].signal(run, signal, &mut self.rng, &mut out);
            }
            CtlMsg::Limit { run, limit } => self.nodes[n].set_limit(run, limit, &mut out),
            CtlMsg::Freeze { run, on } => self.nodes[n].freeze(run, on, self.now, &mut out),
            CtlMsg::CheckMemory(run) => {
                if !self.nodes[n].procs.contains_key(&run) {
                    out.push(node::Out::Send(purr_core::msg::NodeMsg::MemoryReleased(
                        run,
                    )));
                }
            }
            CtlMsg::Confirm(run) => {
                if !self.nodes[n].confirm(run) {
                    self.fail(format!(
                        "n{n} was told to forget run {run}, which still runs"
                    ));
                }
            }
        }
        self.node_out(n, out);
    }

    fn node_out(&mut self, n: usize, out: Vec<node::Out>) {
        for o in out {
            match o {
                node::Out::Send(msg) => {
                    let node = &self.nodes[n];
                    if let Some(conn) = node.conn.filter(|_| node.welcomed) {
                        self.note(|| format!("n{n}: -> {}", trace::news(&msg)));
                        self.send(conn, true, Msg::Node(msg));
                    }
                }
                node::Out::Due(run, timer, at) => {
                    let at = at.max(self.now);
                    self.at(
                        at,
                        Action::ProcDue {
                            node: n,
                            run,
                            timer,
                        },
                    );
                }
                node::Out::Started(run) => {
                    self.note(|| format!("n{n}: starts {run}"));
                    self.count("launches");
                    if !self.facts.started.insert((n, run)) {
                        self.fail(format!("run {run} was started twice on n{n}"));
                    }
                }
                node::Out::Exited {
                    run,
                    rank,
                    exit,
                    end,
                    ordered,
                } => {
                    self.note(|| {
                        let why = if ordered { " as ordered" } else { "" };
                        format!(
                            "n{n}: {run} is over: {end:?} {}:{}{why}",
                            exit.code, exit.signal
                        )
                    });
                    self.facts.exited(run, rank, exit, end, ordered);
                }
            }
        }
    }

    /// Nothing is left to happen.
    fn at_rest(&self) -> bool {
        self.ctl.as_ref().is_some_and(ctl::Ctl::idle)
            && self.disk.state.jobs.iter().all(|j| j.end.is_some())
            && self
                .nodes
                .iter()
                .all(|n| n.procs.is_empty() && n.spool.is_empty())
    }
}

/// Ids a client was told about, expanded to every task of an array.
fn ids(job: JobId, tasks: u32) -> BTreeSet<JobId> {
    (job.0..job.0 + tasks.max(1)).map(JobId).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_blocked_partition_does_not_promote_a_backfill_in_the_guest_check() {
        // The job exceeds the high-tier partition's time limit. Its
        // lower-tier entry can fit ahead of an owner's plan only without
        // the additional time needed to reclaim guest resources.
        let report = play(183_438, None);
        assert_eq!(report.failure, None);
    }

    #[test]
    fn undoing_cancellation_of_a_yielding_guest_records_preempted() {
        // A two-node guest job begins yielding, one node reports Yielded, the user cancels and
        // then undoes the cancellation before the second node finishes yielding: the attempt's
        // history record legitimately stays Preempted while the job returns to the queue.
        let report = play(41_046_571, None);
        assert_eq!(report.failure, None);
    }

    /// A sample of the histories that `purr-sim faults` plays by the million.
    #[test]
    fn histories_keep_their_promises() {
        let mut covered = BTreeSet::new();
        for seed in 0..200 {
            // Shown if the state machine panics, which carries no seed of its own.
            println!("purr-sim faults --seed {seed}");
            let report = play(seed, None);
            assert_eq!(report.failure, None, "seed {seed}");
            covered.extend(report.counts.into_keys());
        }
        assert!(covered.contains("budgeted starts"));
        assert!(covered.contains("budget rebindings"));
    }
}
