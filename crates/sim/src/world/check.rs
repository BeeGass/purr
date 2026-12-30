//! The promises, and the facts needed to hold the controller to them.

pub(super) mod budgets;
pub(super) mod licenses;
mod limits;
mod network;
mod records;
mod starts;
mod waiting;

use std::collections::{BTreeMap, BTreeSet};

use purr_core::cluster::NodeAdmin;
use purr_core::event::Event;
use purr_core::ids::{JobId, NodeIdx, Run};
use purr_core::job::{EndCause, Exit, Job, JobState, NodeEnd};
use purr_core::machine::{Core, Input};
use purr_core::msg::{GpuReport, NodeTarget, Request};
use purr_core::spec::JobKind;
use purr_core::state::State;
use purr_core::time::Time;

use super::{World, client, ids};

pub(super) use licenses::handed_out;
pub(super) use limits::{Grants, decision as within_limits, settled as counts_right};
pub(super) use starts::decision;
pub(super) use waiting::disturbs;

/// What has happened, as far as the promises need to know.
#[derive(Debug, Default)]
pub(super) struct Facts {
    /// Job ids a client was told about.
    told: BTreeSet<JobId>,
    /// The final result told to anyone, with the attempt it was for.
    reported: BTreeMap<JobId, (u32, JobState, Exit)>,
    /// Jobs somebody asked to requeue.
    requeue_asked: BTreeSet<JobId>,
    /// Runs given up although their processes live on a node out of reach.
    pub(super) strays: BTreeSet<Run>,
    /// How processes ended that nobody asked to end, by run and rank.
    natural: BTreeMap<Run, BTreeMap<u32, (Exit, NodeEnd)>>,
    /// Ranks whose report the controller took, and whether the run was not yet being
    /// ended then. A rank that was given up for lost never spoke.
    heard: BTreeMap<(Run, u32), bool>,
    /// Why each run was ended, from the log.
    causes: BTreeMap<Run, EndCause>,
    /// Job history records, by run.
    records: BTreeMap<Run, (JobState, Exit)>,
    /// The latest attempt of every job in the log.
    attempts: BTreeMap<JobId, u32>,
    /// Runs that were started on a node, by node.
    pub(super) started: BTreeSet<(usize, Run)>,
    /// The start the first waiting job was given.
    promise: Option<Promise>,
    /// Something happened that may rightly move a promised start.
    pub(super) disturbed: bool,
    /// When a node daemon of another version last knocked, by node name.
    pub(super) knocked: BTreeMap<String, Time>,
    /// The last measurement of each node that the controller took.
    pub(super) reports: BTreeMap<NodeIdx, GpuReport>,
    /// Runs of which some part was lost or could not be started.
    lost: BTreeSet<Run>,
    /// When a node last said of a run that it was lost there, and has not greeted since.
    pub(super) losing: BTreeMap<NodeIdx, Time>,
    /// Owners that should not have to wait much longer for guests, and since when.
    pub(super) held_up: BTreeMap<JobId, Time>,
    /// Runs whose cancellation was taken back, whose result may be another one now, and how
    /// many more records than one each of them may have.
    undone: BTreeSet<Run>,
    superseded: BTreeMap<Run, u32>,
}

/// A planned start and when it was given.
#[derive(Debug)]
struct Promise {
    job: JobId,
    at: Time,
    made: Time,
}

impl Facts {
    pub(super) fn asked(&mut self, request: &Request, state: &State) {
        let Request::Requeue { jobs, .. } = request else {
            return;
        };
        for sel in jobs {
            match state.array_ids(sel.job) {
                Some(tasks) => self.requeue_asked.extend(tasks.map(JobId)),
                None => {
                    self.requeue_asked.insert(sel.job);
                }
            }
        }
    }

    pub(super) fn durable(&mut self, event: &Event) {
        match event {
            Event::Submitted { first, tasks, .. } => {
                for id in ids(*first, tasks.len() as u32) {
                    self.attempts.insert(id, 0);
                }
            }
            Event::Requeued { run, .. } => {
                self.attempts.insert(run.job, run.attempt + 1);
            }
            Event::Ending { run, cause, .. } => {
                self.causes.insert(*run, *cause);
            }
            Event::NodeDone { rank, report, .. } => {
                if matches!(report.end, NodeEnd::Lost | NodeEnd::BadNode) {
                    self.lost.insert(report.run);
                }
                if report.end != NodeEnd::Lost {
                    let before = !self.causes.contains_key(&report.run);
                    self.heard.insert((report.run, *rank), before);
                }
            }
            Event::Named(_, _)
            | Event::Started { .. }
            | Event::Finished { .. }
            | Event::Held { .. }
            | Event::Changed { .. }
            | Event::Suspended { .. }
            | Event::Resumed { .. }
            | Event::Purged(_)
            | Event::NodeSet { .. }
            | Event::NodeSeen { .. }
            | Event::PartitionSet { .. }
            | Event::Reprioritized(_)
            | Event::Layouts(_)
            | Event::ScopeOpened { .. }
            | Event::ScopeEnded { .. }
            | Event::ScopeResumed { .. }
            | Event::ScopeSpent { .. }
            | Event::ScopesForgotten { .. }
            | Event::Reserved(_)
            | Event::Unreserved(_)
            | Event::Accounts(_)
            | Event::Relicensed { .. }
            | Event::Undone { .. }
            | Event::Work { .. }
            | Event::Service(_)
            | Event::Sweep { .. }
            | Event::GpuProfile { .. }
            | Event::PowerProfile { .. }
            | Event::Routed { .. }
            | Event::Artifact(_)
            | Event::Phase { .. }
            | Event::Accrual(_)
            | Event::Eligible { .. }
            | Event::Mail(_)
            | Event::Reboot(_, _)
            | Event::MemoryReleased(_, _)
            | Event::Crontab(_)
            | Event::Trigger(_)
            | Event::SuspendUpdated { .. }
            | Event::EpochFence { .. }
            | Event::DynamicNode(_)
            | Event::Ecosystem(_)
            | Event::JobResized { .. }
            | Event::PartitionConfigUpdated { .. } => {}
        }
    }

    /// What a cancellation that was taken back changes, seen in the state after it: a job
    /// that had run has another attempt, one that was still ending goes back to the queue.
    pub(super) fn took_back(&mut self, run: Run, job: Option<&Job>) {
        let Some(job) = job else {
            return;
        };
        if job.attempt > run.attempt {
            self.attempts.insert(run.job, job.attempt);
        }
        if job.ending.is_some() && job.run() == run {
            let again = EndCause::Requeue { hold: false };
            self.causes.insert(run, again);
        }
    }

    /// True if a job has ended by itself, whether its nodes have been able to tell or not.
    pub(super) fn is_over(&self, job: &Job) -> bool {
        let natural = self.natural.get(&job.run());
        natural.is_some_and(|n| over_by_itself(job, n) || script_over(job, n))
    }

    pub(super) fn exited(&mut self, run: Run, rank: u32, exit: Exit, end: NodeEnd, ordered: bool) {
        if !ordered {
            self.natural
                .entry(run)
                .or_default()
                .insert(rank, (exit, end));
        }
    }
}

/// True if every part of a run came to an end without having to be told to, and not only
/// because its client was gone.
fn over_by_itself(job: &Job, natural: &BTreeMap<u32, (Exit, NodeEnd)>) -> bool {
    let nodes = job.alloc.as_ref().map_or(0, |a| a.nodes.len());
    let ran = |end| !matches!(end, NodeEnd::ClientGone | NodeEnd::BadNode);
    natural.len() == nodes && natural.values().all(|n| ran(n.1))
}

/// True if the script of a batch job ended by itself: then what became of the other parts
/// does not matter.
fn script_over(job: &Job, natural: &BTreeMap<u32, (Exit, NodeEnd)>) -> bool {
    let ran = |n: &(Exit, NodeEnd)| matches!(n.1, NodeEnd::Ended | NodeEnd::BadJob);
    job.spec.kind == JobKind::Batch && natural.get(&0).is_some_and(ran)
}

/// True if guests may use what a running job holds but does not use.
fn lends(core: &Core, job: &Job) -> bool {
    let part = job.parts.first().and_then(|p| core.part_config(*p));
    part.is_some_and(|p| p.sharing.lends(&job.spec.res))
}

/// How two states differ, leaving out derived waiting reasons.
pub(super) fn difference(a: &State, b: &State) -> Option<String> {
    let names = |s: &State| {
        (
            s.node_names.clone(),
            s.part_names.clone(),
            s.gres_names.clone(),
        )
    };
    if names(a) != names(b) {
        return Some(format!("names {:?} and {:?}", names(a), names(b)));
    }
    // A controller that starts raises it to `FirstJobId`, which is 1 here, without an event.
    if a.next_job.max(1) != b.next_job.max(1) {
        return Some(format!("next job {} and {}", a.next_job, b.next_job));
    }
    if a.nodes != b.nodes {
        return Some(format!("nodes {:?} and {:?}", a.nodes, b.nodes));
    }
    if a.part_states != b.part_states {
        return Some("partition states".into());
    }
    if a.arrays != b.arrays {
        return Some(format!("arrays {:?} and {:?}", a.arrays, b.arrays));
    }
    if a.scopes != b.scopes {
        return Some(format!("scopes {:?} and {:?}", a.scopes, b.scopes));
    }
    if a.keys != b.keys {
        return Some(format!("keys {:?} and {:?}", a.keys, b.keys));
    }
    if a.reservations != b.reservations {
        return Some("reservations".into());
    }
    if a.outcomes != b.outcomes {
        return Some(format!("outcomes {:?} and {:?}", a.outcomes, b.outcomes));
    }
    if a.accounts != b.accounts {
        return Some("accounts".into());
    }
    if a.sizing != b.sizing {
        return Some("sizing measurements".into());
    }
    if a.usage != b.usage {
        return Some(format!("usage {:?} and {:?}", a.usage, b.usage));
    }
    if a.gpu_profiles != b.gpu_profiles {
        return Some("learned GPU workload profiles".into());
    }
    if a.federation != b.federation {
        return Some("federation records".into());
    }
    if a.jobs.len() != b.jobs.len() {
        return Some(format!("{} and {} jobs", a.jobs.len(), b.jobs.len()));
    }
    a.jobs.iter().zip(b.jobs.iter()).find_map(|(x, y)| {
        let mut x = Job::clone(x);
        x.reason = y.reason;
        (x != **y).then(|| format!("job {}: {x:?} and {y:?}", x.id))
    })
}

impl World<'_> {
    /// Every node runs no more than it has, and no job runs twice at once.
    pub(super) fn check_nodes(&mut self) {
        if self.failure.is_some() {
            return;
        }
        let mut attempts: BTreeMap<JobId, BTreeSet<u32>> = BTreeMap::new();
        let known = |run: Run| {
            let core = &self.ctl.as_ref()?.core;
            let job = core.state().jobs.get(run.job);
            Some((core, job.filter(|j| j.run() == run)?))
        };
        // Whoever the controller does not know, or is not there to say anything about, may be
        // anything. So may a run that it has given up with its node, which goes on there.
        let stray = |run| self.facts.strays.contains(&run);
        let is_lending = |run| stray(run) || known(run).is_none_or(|(core, job)| lends(core, job));
        let leaves = |run| stray(run) || known(run).is_none_or(|(_, job)| job.ending.is_some());
        for node in &self.nodes {
            if let Err(e) = node.check(is_lending, leaves) {
                return self.fail(e);
            }
            for run in node.procs.keys() {
                if !self.facts.strays.contains(run) {
                    attempts.entry(run.job).or_default().insert(run.attempt);
                }
            }
        }
        if let Some((job, a)) = attempts.iter().find(|(_, a)| a.len() > 1) {
            let why = format!("attempts {a:?} of job {job} run at the same time");
            self.fail(why);
        }
    }

    /// A node whose daemon keeps knocking, if only to be turned away, is not given up.
    pub(super) fn check_silenced(&mut self, event: &Event) {
        let Event::NodeSet { node, status, .. } = event else {
            return;
        };
        if status.admin != NodeAdmin::Down || !status.reason.as_ref().is_some_and(|r| r.silent) {
            return;
        }
        let Some(ctl) = &self.ctl else {
            return;
        };
        let Some(name) = ctl.core.state().node_names.get(node.idx()) else {
            return;
        };
        let timeout = ctl.core.config().params.node_timeout;
        if let Some(&knock) = self.facts.knocked.get(name)
            && self.now - knock < timeout
        {
            let why = format!(
                "{name} was given up {:?} after it knocked",
                self.now - knock
            );
            self.fail(why);
        }
    }

    /// A batch job is not ended because a client went away.
    pub(super) fn check_abandoned(&mut self, event: &Event) {
        let Event::Ending {
            run,
            cause: EndCause::ClientGone,
            ..
        } = event
        else {
            return;
        };
        let batch = (self.ctl.as_ref())
            .and_then(|c| c.core.state().jobs.get(run.job))
            .is_some_and(|j| j.spec.kind == JobKind::Batch && !j.spec.tied);
        if batch {
            self.fail(format!(
                "batch job {} was ended because a client went away",
                run.job
            ));
        }
    }

    /// A launch order never goes to a node the controller holds to be down.
    pub(super) fn check_launch(&mut self, node: NodeIdx, run: Run) {
        let state = &self.disk.state;
        let live = state
            .jobs
            .get(run.job)
            .is_some_and(|j| j.attempt == run.attempt && j.end.is_none() && j.ending.is_none());
        let down = (state.nodes.get(node.idx())).is_some_and(|n| n.status.admin == NodeAdmin::Down);
        if live && down {
            self.fail(format!("run {run} is launched on {node}, which is down"));
        }
    }

    /// Every id a client heard of is still known.
    pub(super) fn check_told(&mut self) {
        let state = &self.disk.state;
        let lost = (self.facts.told.iter())
            .find(|id| state.jobs.get(**id).is_none() && state.outcome(**id).is_none());
        if let Some(id) = lost {
            self.fail(format!("job {id} was accepted and is now unknown"));
        }
    }

    /// After the faults: every job is over, everything is free and recorded once.
    pub(super) fn check_end(&mut self) {
        let stuck: Vec<String> = (self.disk.state.jobs.iter())
            .filter(|j| j.end.is_none())
            .take(5)
            .map(|j| {
                let queued = self
                    .ctl
                    .as_ref()
                    .is_some_and(|c| c.core.scheduler().is_queued(j.id));
                format!(
                    "{} {:?} {:?} attempt {} hold {:?} ending {:?} active {:?} queued {queued} dep {:?} array {:?} in {:?}",
                    j.id,
                    j.state,
                    j.reason,
                    j.attempt,
                    j.hold,
                    j.ending.as_ref().map(|e| e.cause),
                    j.active.iter().collect::<Vec<_>>(),
                    j.spec.dependency.as_ref().map(|d| &d.terms),
                    j.array,
                    j.parts,
                )
            })
            .collect();
        if !stuck.is_empty() {
            return self.fail(format!("jobs never ended: {}", stuck.join("; ")));
        }
        self.check_told();
        let missing = (self.facts.attempts.iter())
            .flat_map(|(job, last)| (0..=*last).map(|attempt| Run { job: *job, attempt }))
            .find(|run| !self.facts.records.contains_key(run));
        if let Some(run) = missing {
            return self.fail(format!("run {run} has no history record"));
        }
        for node in &self.nodes {
            if let Some(run) = node.procs.keys().next() {
                let why = format!("{} still runs {run}", node.name());
                return self.fail(why);
            }
            if let Some(run) = node.spool.keys().next() {
                let why = format!("{} still keeps the report of {run}", node.name());
                return self.fail(why);
            }
        }
        self.check_freed();
    }

    /// The scheduler holds nothing for anybody.
    fn check_freed(&mut self) {
        // Draining and resuming makes it start over, which drops what lies in the past.
        let names: Vec<String> = self.config.nodes.iter().map(|n| n.name.clone()).collect();
        for state in [NodeTarget::Drain, NodeTarget::Resume] {
            let request = Request::UpdateNode {
                nodes: names.clone(),
                state: Some(state),
                reason: Some("checking".into()),
            };
            self.input(Input::Request {
                conn: purr_core::ids::ConnId(0),
                caller: client::cred(0).into(),
                request,
            });
            self.settle();
        }
        let Some(ctl) = &self.ctl else {
            return;
        };
        let core = &ctl.core;
        let mut why = None;
        for i in 0..core.state().node_names.len() {
            let node = NodeIdx(i as u32);
            let Some(cfg) = core.node_config(node) else {
                continue;
            };
            let name = &core.state().node_names[i];
            if let Some(job) = core.jobs_on(node).next() {
                why = Some(format!("{name} still counts job {job}"));
            }
            let mut all = vec![cfg.cores(), cfg.mem_mb as u32];
            all.extend(cfg.counts.iter().map(|c| c.count));
            all.extend(cfg.devices.iter().map(|d| d.units.max(1)));
            let free = core.scheduler().free_now(node);
            if free != Some(&all[..]) {
                why = Some(format!("{name} has {free:?} free of {all:?}"));
            }
        }
        let sched = core.scheduler();
        if sched.queued() > 0 || !sched.planned().is_empty() {
            why = Some(format!(
                "the scheduler still has {} queued jobs and plans {:?}",
                sched.queued(),
                sched.planned()
            ));
        }
        if let Some(why) = why {
            self.fail(why);
        }
    }
}
