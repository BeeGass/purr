//! A node daemon with its spool and the processes under it. It follows the rules the real
//! daemon has to follow, and the simulator's promises hold only for a daemon that does:
//!
//! - a run is recorded in the spool before anything of it starts;
//! - a launch for a recorded run is ignored;
//! - a report is kept until the controller confirms it;
//! - after a welcome, reports that the hello did not contain are sent;
//! - an order to end a run the node never heard of is answered with a report;
//! - after a reboot, recorded runs without an exit record are reported as lost;
//! - a daemon that starts with a new spool has a new epoch and first kills every job
//!   process it finds.

use std::collections::{BTreeMap, BTreeSet};

use purr_core::bits::BitSet;
use purr_core::cluster::NodeParams;
use purr_core::ids::{ConnId, Run};
use purr_core::job::{EndCause, Exit, NodeAlloc, NodeEnd};
use purr_core::msg::{
    Enforcement, GpuMem, GpuReport, GpuState, GpuUse, Hardware, Launch, NodeHello, NodeMsg, Report,
};
use purr_core::outcome;
use purr_core::spec::JobKind;
use purr_core::time::{Span, Time};

use super::setup::{SHARDS, START, Shape};
use crate::rng::Rng;

/// How long an interactive run waits for its client.
const ATTACH_TIMEOUT: Span = Span::from_secs(60);

/// Memory of each GPU in MB, and how much of it something else than a job uses.
const GPU_MB: u64 = 96 * 1024;
const DISPLAY_MB: u64 = 500;

/// Something the node wants done.
#[derive(Debug)]
pub(super) enum Out {
    /// Send this to the controller.
    Send(NodeMsg),
    /// Call [`Node::due`] with these at this time.
    Due(Run, u64, Time),
    /// A run was recorded and started here.
    Started(Run),
    /// The processes of a run are gone, and why. `ordered` if the controller asked.
    Exited {
        run: Run,
        rank: u32,
        exit: Exit,
        end: NodeEnd,
        ordered: bool,
    },
}

/// The processes of one run.
#[derive(Debug)]
// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal flags (attached, frozen, guest, yielding, orphaned)
pub(super) struct Proc {
    pub(super) alloc: NodeAlloc,
    rank: u32,
    limit: Span,
    /// Time it has run before `since`.
    ran: Span,
    since: Time,
    /// Its tasks are started. False while an interactive run waits for its client.
    attached: bool,
    frozen: bool,
    /// How long it would run by itself, and how it would end.
    work: Span,
    fate: (Exit, NodeEnd),
    /// When the order to end it takes effect.
    kill_at: Option<Time>,
    timer: u64,
    /// It runs on what others leave idle, and may use what another job holds if that one lends.
    pub(super) guest: bool,
    /// How long it may take to leave.
    grace: Span,
    /// It was told to leave.
    yielding: bool,
    /// Its client went away, which is why it is being ended.
    orphaned: bool,
    /// GPU memory it uses on each device it holds, and the most it has used.
    gpu: Vec<GpuMem>,
    /// When its GPUs last computed.
    computed: Time,
}

impl Proc {
    /// What it ends as if it does so because it was told to.
    const fn ordered(&self) -> NodeEnd {
        match (self.yielding, self.orphaned) {
            (true, _) => NodeEnd::Yielded,
            (false, true) => NodeEnd::ClientGone,
            (false, false) => NodeEnd::Ended,
        }
    }
}

/// How much goes wrong on this node.
#[derive(Clone, Copy, Debug)]
pub(super) struct Odds {
    /// Percent of launches that fail.
    pub(super) bad_launch: u64,
    /// Percent of kills that hang.
    pub(super) unkillable: u64,
    /// Longest a process runs by itself; set while the world calms down.
    pub(super) longest_work: Option<Span>,
    pub(super) kill_wait: Span,
}

/// See the module documentation.
#[derive(Debug)]
// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal flags (powered, running, cut_off, welcomed)
pub(super) struct Node {
    index: usize,
    pub(super) shape: Shape,
    /// Memory the hardware reports, which falls short after a fault.
    pub(super) mem_reported: u64,
    pub(super) powered: bool,
    pub(super) running: bool,
    /// Counts stops of the daemon, so that old plans to start or connect are dropped.
    pub(super) life: u32,
    pub(super) boots: u32,
    /// The network does not reach it.
    pub(super) cut_off: bool,
    /// Until then the daemon runs another version than the controller.
    pub(super) outdated_until: Time,
    epoch: [u8; 16],
    /// Records by run; `None` while it runs, the report once it is over.
    pub(super) spool: BTreeMap<Run, Option<Report>>,
    pub(super) procs: BTreeMap<Run, Proc>,
    pub(super) conn: Option<ConnId>,
    pub(super) welcomed: bool,
    over_time: Span,
    /// Reports that went out on this connection.
    sent: BTreeSet<Run>,
    /// Runs whose client knocked before the launch order came.
    knocked: BTreeSet<Run>,
    timers: u64,
}

impl Node {
    pub(super) fn new(index: usize, shape: Shape, rng: &mut Rng) -> Self {
        Self {
            index,
            shape,
            mem_reported: shape.mem_mb,
            powered: true,
            running: false,
            life: 0,
            boots: 0,
            cut_off: false,
            outdated_until: START,
            epoch: new_epoch(rng),
            spool: BTreeMap::new(),
            procs: BTreeMap::new(),
            conn: None,
            welcomed: false,
            over_time: Span(0),
            sent: BTreeSet::new(),
            knocked: BTreeSet::new(),
            timers: 0,
        }
    }

    pub(super) fn name(&self) -> String {
        format!("n{}", self.index)
    }

    // --- the daemon -----------------------------------------------------------------

    /// The daemon comes up and reads its spool. Recorded runs without processes are over
    /// and nobody will ever know how.
    pub(super) fn start_daemon(&mut self) {
        self.running = true;
        for (run, record) in &mut self.spool {
            if record.is_none() && !self.procs.contains_key(run) {
                *record = Some(Report {
                    run: *run,
                    end: NodeEnd::Lost,
                    note: Some("the node rebooted".into()),
                    ..Report::default()
                });
            }
        }
    }

    pub(super) fn stop_daemon(&mut self) {
        self.running = false;
        self.life += 1;
        self.disconnected();
    }

    pub(super) fn disconnected(&mut self) {
        self.conn = None;
        self.welcomed = false;
        self.sent.clear();
    }

    /// Everything dies; the spool stays.
    pub(super) fn power_off(&mut self) {
        self.stop_daemon();
        self.powered = false;
        self.procs.clear();
        self.knocked.clear();
    }

    pub(super) fn power_on(&mut self) {
        self.powered = true;
        self.boots += 1;
    }

    /// The spool is gone. The next start kills whatever it does not know, which is all.
    pub(super) fn lose_spool(&mut self, rng: &mut Rng) {
        self.stop_daemon();
        self.spool.clear();
        self.procs.clear();
        self.knocked.clear();
        self.epoch = new_epoch(rng);
    }

    pub(super) fn hello(&mut self) -> NodeHello {
        let running = self.spool.iter().filter(|r| r.1.is_none()).map(|r| *r.0);
        let finished: Vec<Report> = self.spool.values().flatten().cloned().collect();
        self.sent = finished.iter().map(|r| r.run).collect();
        NodeHello {
            name: self.name(),
            version: "sim".into(),
            epoch: self.epoch,
            hardware: Hardware {
                sockets: 1,
                cores_per_socket: self.shape.cores,
                threads_per_core: 2,
                mem_mb: self.mem_reported,
                tmp_mb: 0,
                caches: vec![
                    BitSet::first(usize::from(self.shape.cores) / 2),
                    (usize::from(self.shape.cores) / 2..usize::from(self.shape.cores)).collect(),
                ],
                gpus: Vec::new(),
                os: String::new(),
                arch: String::new(),
                cpu: String::new(),
                gpu_driver: String::new(),
                booted: START + Span(i64::from(self.boots) * 1000),
                boot_id: format!("synthetic-{}", self.boots),
                enforcement: Enforcement::default(),
                io_topology: std::sync::Arc::default(),
                device_drivers: std::collections::BTreeMap::new(),
                socket_topology: false,
            },
            running: running.collect(),
            finished,
        }
    }

    pub(super) fn welcome(&mut self, params: &NodeParams, out: &mut Vec<Out>) {
        self.welcomed = true;
        self.over_time = params.over_time;
        let missed: Vec<Report> = (self.spool.values().flatten())
            .filter(|r| !self.sent.contains(&r.run))
            .cloned()
            .collect();
        for report in missed {
            self.sent.insert(report.run);
            out.push(Out::Send(NodeMsg::Report(Box::new(report))));
        }
        let runs: Vec<Run> = self.procs.keys().copied().collect();
        for run in runs {
            self.plan(run, out);
        }
    }

    // --- orders ---------------------------------------------------------------------

    pub(super) fn launch(
        &mut self,
        launch: &Launch,
        now: Time,
        rng: &mut Rng,
        odds: Odds,
        out: &mut Vec<Out>,
    ) {
        let info = &launch.info;
        let run = info.run;
        if self.spool.contains_key(&run) {
            return;
        }
        let rank = launch.rank;
        let Some(alloc) = info.alloc.nodes.get(rank as usize) else {
            return;
        };
        self.spool.insert(run, None);
        out.push(Out::Started(run));
        if rng.percent(odds.bad_launch) {
            let end = if rng.percent(50) {
                NodeEnd::BadNode
            } else {
                NodeEnd::BadJob
            };
            let exit = Exit { code: 1, signal: 0 };
            out.push(Out::Exited {
                run,
                rank,
                exit,
                end,
                ordered: false,
            });
            let report = Report {
                run,
                end,
                exit,
                note: Some("launch failed".into()),
                ..Report::default()
            };
            return self.report(report, out);
        }
        let kind = info.spec.kind;
        let script_here = kind == JobKind::Batch && rank == 0;
        let (mut work, fate) = if script_here || kind == JobKind::Run {
            (work(rng, info.limit), fate(rng))
        } else {
            (Span::UNLIMITED, (Exit::default(), NodeEnd::Ended))
        };
        // What others may borrow of a job counts only after some minutes, so half of those
        // that lend run for long.
        if info.sharing.lends(&info.spec.res) && rng.percent(50) {
            work = work.max(Span::from_mins(8));
        }
        if let Some(longest) = odds.longest_work {
            work = work.min(Span(rng.range(0, longest.0)));
        }
        let attached = kind != JobKind::Run || self.knocked.remove(&run);
        let proc = Proc {
            alloc: alloc.clone(),
            rank,
            limit: info.limit,
            ran: Span(0),
            since: now,
            attached,
            frozen: false,
            work,
            fate,
            kill_at: None,
            timer: 0,
            guest: info.alloc.guest,
            grace: info.sharing.grace,
            yielding: false,
            orphaned: false,
            gpu: (alloc.devices.iter())
                .map(|d| GpuMem {
                    device: d.device,
                    ..GpuMem::default()
                })
                .collect(),
            computed: now,
        };
        self.procs.insert(run, proc);
        self.plan(run, out);
    }

    pub(super) fn end(
        &mut self,
        run: Run,
        cause: EndCause,
        now: Time,
        rng: &mut Rng,
        odds: Odds,
        out: &mut Vec<Out>,
    ) {
        if let Some(p) = self.procs.get_mut(&run) {
            if p.kill_at.is_some() {
                return;
            }
            if cause == EndCause::Yield {
                // Now and then it was over by itself just then.
                if rng.percent(10) {
                    let (exit, end) = p.fate;
                    return self.exit(run, end, exit, false, out);
                }
                p.yielding = true;
                let delay = if p.frozen { 0 } else { rng.range(0, p.grace.0) };
                p.kill_at = Some(now + Span(delay));
                return self.plan(run, out);
            }
            p.orphaned = cause == EndCause::ClientGone;
            let mut delay = if p.frozen {
                Span(0)
            } else {
                Span(rng.range(0, odds.kill_wait.0))
            };
            if rng.percent(odds.unkillable) {
                delay = Span(rng.range(30_000, 200_000));
                out.push(Out::Send(NodeMsg::Unkillable(run)));
            }
            p.kill_at = Some(now + delay);
            self.plan(run, out);
        } else if !self.spool.contains_key(&run) {
            self.report(Report::never_ran(run, cause), out);
        }
    }

    pub(super) fn signal(&mut self, run: Run, signal: i32, rng: &mut Rng, out: &mut Vec<Out>) {
        let dies = signal == 9 || rng.percent(30);
        let doomed = self.procs.get(&run).is_some_and(|p| p.kill_at.is_none());
        if dies && doomed {
            let signal = u8::try_from(signal).unwrap_or(9);
            self.exit(run, NodeEnd::Ended, Exit { code: 0, signal }, false, out);
        }
    }

    pub(super) fn set_limit(&mut self, run: Run, limit: Span, out: &mut Vec<Out>) {
        if let Some(p) = self.procs.get_mut(&run) {
            p.limit = limit;
            self.plan(run, out);
        }
    }

    pub(super) fn freeze(&mut self, run: Run, on: bool, now: Time, out: &mut Vec<Out>) {
        let Some(p) = self.procs.get_mut(&run) else {
            return;
        };
        if on && !p.frozen {
            if p.attached {
                p.ran = p.ran + (now - p.since);
            }
            p.frozen = true;
        } else if !on && p.frozen {
            p.since = now;
            p.frozen = false;
        }
        self.plan(run, out);
    }

    /// Returns false if the confirmed run still has processes, which must not happen.
    pub(super) fn confirm(&mut self, run: Run) -> bool {
        if self.procs.contains_key(&run) || self.spool.get(&run).is_some_and(Option::is_none) {
            return false;
        }
        self.spool.remove(&run);
        true
    }

    // --- clients and time -----------------------------------------------------------

    pub(super) fn attach(&mut self, run: Run, now: Time, out: &mut Vec<Out>) {
        match self.procs.get_mut(&run) {
            Some(p) if !p.attached => {
                p.attached = true;
                p.since = now;
                self.plan(run, out);
            }
            None if !self.spool.contains_key(&run) => {
                self.knocked.insert(run);
            }
            Some(_) | None => {}
        }
    }

    pub(super) fn client_gone(&mut self, run: Run, out: &mut Vec<Out>) {
        if self.procs.get(&run).is_some_and(|p| p.kill_at.is_none()) {
            let exit = Exit {
                code: 0,
                signal: 15,
            };
            self.exit(run, NodeEnd::ClientGone, exit, false, out);
        }
    }

    /// A timer set by [`Out::Due`] went off.
    pub(super) fn due(&mut self, run: Run, timer: u64, now: Time, out: &mut Vec<Out>) {
        let Some(p) = self.procs.get(&run) else {
            return;
        };
        if p.timer != timer {
            return;
        }
        let killed = Exit {
            code: 0,
            signal: 15,
        };
        if p.kill_at.is_some_and(|at| at <= now) {
            return self.exit(run, p.ordered(), killed, true, out);
        }
        if p.frozen {
            return;
        }
        if p.attached {
            let ran = p.ran + (now - p.since);
            if ran >= p.limit + self.over_time {
                return self.exit(run, NodeEnd::TimeLimit, killed, false, out);
            }
            if ran >= p.work {
                let (exit, end) = p.fate;
                return self.exit(run, end, exit, false, out);
            }
        } else if p.since + ATTACH_TIMEOUT <= now {
            return self.exit(run, NodeEnd::ClientGone, killed, false, out);
        }
        self.plan(run, out);
    }

    /// The machine goes down in good order: every process is told to go, and the daemon can still
    /// say that its runs are lost.
    pub(super) fn end_all(&mut self, out: &mut Vec<Out>) {
        let ends: Vec<_> = (self.procs.iter())
            .map(|(run, p)| match p.kill_at {
                Some(_) => (*run, p.ordered(), true),
                None => (*run, NodeEnd::Lost, false),
            })
            .collect();
        for (run, end, ordered) in ends {
            let exit = Exit {
                code: 0,
                signal: 15,
            };
            self.exit(run, end, exit, ordered, out);
        }
    }

    /// Makes processes that would run for ever end within `longest` from now.
    pub(super) fn wind_down(
        &mut self,
        now: Time,
        rng: &mut Rng,
        longest: Span,
        out: &mut Vec<Out>,
    ) {
        let runs: Vec<Run> = self.procs.keys().copied().collect();
        for run in runs {
            if let Some(p) = self.procs.get_mut(&run) {
                let ran = if p.attached && !p.frozen {
                    p.ran + (now - p.since)
                } else {
                    p.ran
                };
                p.work = p.work.min(ran + Span(rng.range(0, longest.0)));
                self.plan(run, out);
            }
        }
    }

    fn plan(&mut self, run: Run, out: &mut Vec<Out>) {
        let over = self.over_time;
        let Some(p) = self.procs.get_mut(&run) else {
            return;
        };
        let at = if let Some(at) = p.kill_at {
            at
        } else if p.frozen {
            return;
        } else if p.attached {
            let budget = p.work.min(p.limit + over);
            if budget.is_unlimited() {
                return;
            }
            p.since + Span((budget.0 - p.ran.0).max(0))
        } else {
            p.since + ATTACH_TIMEOUT
        };
        self.timers += 1;
        p.timer = self.timers;
        out.push(Out::Due(run, self.timers, at));
    }

    fn exit(&mut self, run: Run, end: NodeEnd, exit: Exit, ordered: bool, out: &mut Vec<Out>) {
        let Some(p) = self.procs.remove(&run) else {
            return;
        };
        out.push(Out::Exited {
            run,
            rank: p.rank,
            exit,
            end,
            ordered,
        });
        // Some jobs have written what they found to their file.
        let value = (run.job.0 % 3).to_string();
        let found = [("loss".to_owned(), value)];
        let first = run.job.0.wrapping_add(run.attempt).is_multiple_of(3);
        let report = Report {
            run,
            end,
            exit,
            note: first.then(|| outcome::attach(None, &found)).flatten(),
            ..Report::default()
        };
        self.report(report, out);
    }

    fn report(&mut self, report: Report, out: &mut Vec<Out>) {
        self.spool.insert(report.run, Some(report.clone()));
        if self.running && self.welcomed {
            self.sent.insert(report.run);
            out.push(Out::Send(NodeMsg::Report(Box::new(report))));
        }
    }

    /// What the daemon measures on its GPUs. No run uses more than it was given, and the most
    /// it has used only grows.
    pub(super) fn measure(&mut self, now: Time, rng: &mut Rng, out: &mut Vec<Out>) {
        if !self.running || !self.welcomed || self.shape.gpus == 0 {
            return;
        }
        let unit = GPU_MB / u64::from(SHARDS);
        let mut used = vec![DISPLAY_MB; self.shape.gpus];
        let mut runs = Vec::new();
        for (run, p) in &mut self.procs {
            if p.gpu.is_empty() {
                continue;
            }
            let computes = !p.frozen && rng.percent(40);
            if computes {
                p.computed = now;
            }
            for (held, d) in p.gpu.iter_mut().zip(&p.alloc.devices) {
                let most = u64::from(d.units) * unit;
                let free = used
                    .get(usize::from(d.device))
                    .map_or(0, |u| GPU_MB.saturating_sub(*u));
                held.used_mb = if rng.percent(10) {
                    most
                } else {
                    rng.below(most / 2 + 1)
                }
                .min(free);
                held.peak_mb = held.peak_mb.max(held.used_mb);
                if let Some(u) = used.get_mut(usize::from(d.device)) {
                    *u += held.used_mb;
                }
            }
            runs.push(GpuUse {
                run: *run,
                memory: p.gpu.clone(),
                busy: if computes { 80 } else { 0 },
                idle: now - p.computed,
                frozen: false,
            });
        }
        let devices = used
            .into_iter()
            .map(|used_mb| {
                Some(GpuState {
                    mem_mb: GPU_MB,
                    used_mb,
                    quiet: rng.percent(70),
                    ..GpuState::default()
                })
            })
            .collect();
        let report = GpuReport { devices, runs };
        out.push(Out::Send(NodeMsg::Gpus(Box::new(report))));
    }

    // --- promises -------------------------------------------------------------------

    /// The node never runs more than it has. A guest may use the cores and, within what was
    /// measured, the GPU memory of a job that lends them; nobody else shares anything.
    ///
    /// `lends` and `leaves` say whether the controller sees it so by now: lending can begin and
    /// end while jobs run, and then guests are told to leave.
    pub(super) fn check(
        &self,
        lends: impl Fn(Run) -> bool,
        leaves: impl Fn(Run) -> bool,
    ) -> Result<(), String> {
        let name = self.name();
        for (i, (run, p)) in self.procs.iter().enumerate() {
            for (other, q) in self.procs.iter().skip(i + 1) {
                let (guest, owner) = if p.guest { (run, other) } else { (other, run) };
                let lent = p.guest != q.guest && (lends(*owner) || leaves(*guest));
                if !lent && p.alloc.cores.intersects(&q.alloc.cores) {
                    return Err(format!("{name}: runs {run} and {other} share a core"));
                }
            }
        }
        let mut cores = BitSet::new();
        let mut mem = 0;
        // Units that owners hold, and whether all of them lend.
        let mut owned = vec![(0_u32, true); self.shape.gpus];
        let mut units = vec![0_u32; self.shape.gpus];
        let mut licences = 0;
        for (run, p) in &self.procs {
            let a = &p.alloc;
            cores.union_with(&a.cores);
            mem += a.mem_mb;
            for d in &a.devices {
                let i = usize::from(d.device);
                let Some(u) = units.get_mut(i) else {
                    return Err(format!(
                        "{name}: run {run} got GPU {} of {}",
                        d.device, self.shape.gpus
                    ));
                };
                *u += if leaves(*run) { 0 } else { d.units };
                if !p.guest {
                    owned[i] = (owned[i].0 + d.units, owned[i].1 && lends(*run));
                }
            }
            licences += a.counts.iter().map(|c| c.units).sum::<u32>();
        }
        if let Some(c) = cores.iter().find(|c| *c >= usize::from(self.shape.cores)) {
            return Err(format!("{name}: core {c} does not exist"));
        }
        if mem > self.shape.mem_mb {
            let have = self.shape.mem_mb;
            return Err(format!("{name}: runs hold {mem} MB of {have}"));
        }
        for (g, (u, (by_owners, lends))) in units.iter().zip(&owned).enumerate() {
            if *by_owners > SHARDS || *u > SHARDS && !lends {
                return Err(format!("{name}: GPU {g} has {u} units in use"));
            }
        }
        if licences > self.shape.licences {
            return Err(format!("{name}: {licences} licences in use"));
        }
        Ok(())
    }
}

fn new_epoch(rng: &mut Rng) -> [u8; 16] {
    let mut e = [0; 16];
    e[..8].copy_from_slice(&rng.bits().to_le_bytes());
    e[8..].copy_from_slice(&rng.bits().to_le_bytes());
    e
}

/// How long a process runs by itself.
fn work(rng: &mut Rng, limit: Span) -> Span {
    Span(match rng.weighted(&[35, 30, 20, 10, 5]) {
        0 => rng.range(0, 2_000),
        1 => rng.range(2_000, 30_000),
        2 => rng.range(30_000, 600_000),
        3 => return Span::UNLIMITED,
        _ => return limit,
    })
}

/// How a process ends if nobody interferes.
fn fate(rng: &mut Rng) -> (Exit, NodeEnd) {
    let exit = |code, signal| Exit { code, signal };
    match rng.weighted(&[70, 15, 8, 4, 3]) {
        0 => (Exit::default(), NodeEnd::Ended),
        1 => (exit(1 + rng.below(3) as u8, 0), NodeEnd::Ended),
        2 => (
            exit(0, *rng.pick(&[9, 11, 15]).unwrap_or(&9)),
            NodeEnd::Ended,
        ),
        3 => (exit(0, 9), NodeEnd::OutOfMemory),
        _ => (exit(0, 9), NodeEnd::ShardLimit),
    }
}
