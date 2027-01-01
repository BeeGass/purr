//! The state of the cluster as the sum of all events so far.
//!
//! [`State::apply`] is the only function that changes it. The controller uses it for every
//! new event and recovery uses it for every logged one, so both arrive at the same state.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::acct::{Accounts, Books};
use crate::bits::BitSet;
use crate::cluster::PartitionState;
use crate::event::{Event, NameKind};
use crate::ids::{GresIdx, JobId, NodeIdx, PartIdx, Run};
use crate::job::{
    ArrayTask, EndCause, Ending, Exit, Hold, Job, JobState, Machine, NodeEnd, Reason, SuspendCause,
    Usage,
};
use crate::keys::Keys;
use crate::msg::{Hardware, JobChange, NodeStatus, Report};
use crate::outcome;
use crate::reserve::Reservation;
use crate::scope::{Limits, Scope, Scopes};
use crate::spec::JobSpec;
use crate::time::{Span, Time};

/// How many finished jobs are remembered after they were purged, for dependencies.
const OUTCOMES_KEPT: usize = 65_536;

/// How many arrays are remembered.
const ARRAYS_KEPT: usize = 8192;

/// What stays known about a job after it was purged.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Outcome {
    /// Final state.
    pub state: JobState,
    /// Exit status.
    pub exit: Exit,
}

/// Facts about a job array as a whole.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArrayMeta {
    /// Number of tasks.
    pub count: u32,
    /// Smallest task index.
    pub min: u32,
    /// Largest task index.
    pub max: u32,
    /// Distance between indices, or one if they are irregular.
    pub step: u32,
    /// Most tasks that may run at once.
    pub max_running: Option<u32>,
}

/// What is known about a node beyond its configuration.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeRecord {
    /// Administrative state.
    pub status: NodeStatus,
    /// Hardware at the last registration.
    pub hardware: Option<Arc<Hardware>>,
    /// Time of the last registration.
    pub seen: Option<Time>,
    /// Identity of its spool directory at that time.
    pub epoch: [u8; 16],
    /// Layout that the allocations of its jobs refer to.
    pub layout: String,
    /// What the records of its jobs say about it.
    pub machine: Arc<Machine>,
}

/// See the module documentation.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct State {
    /// Node names by index.
    pub node_names: Vec<String>,
    /// Partition names by index.
    pub part_names: Vec<String>,
    /// Generic resource names by index.
    pub gres_names: Vec<String>,
    /// Nodes by index.
    pub nodes: Vec<NodeRecord>,
    /// Partition states set by hand, by index.
    pub part_states: Vec<Option<PartitionState>>,
    /// Jobs that are waiting, running or recently finished.
    pub jobs: JobTable,
    /// Arrays by job id.
    pub arrays: BTreeMap<JobId, ArrayMeta>,
    /// Results of finished jobs, including purged ones.
    pub outcomes: BTreeMap<JobId, Outcome>,
    /// Reservations by name.
    pub reservations: BTreeMap<String, Reservation>,
    /// Scopes, including those that were over a short while ago.
    pub scopes: Scopes,
    /// Jobs that were submitted with a key.
    pub keys: Keys,
    /// Next free job id.
    pub next_job: u32,
    /// Number of events applied so far.
    pub applied: u64,
    /// Accounts, users, associations and QOS.
    #[serde(deserialize_with = "crate::format::since_2")]
    pub accounts: Arc<Accounts>,
    /// What they have used.
    #[serde(deserialize_with = "crate::format::since_2")]
    pub usage: Arc<Books>,
    /// For a cancelled run whose nodes finished cleaning up, the controller's
    /// cancellation time. Until then it is in `Ending`. A pending job ends at once.
    #[serde(deserialize_with = "crate::format::since_3")]
    pub cancelled_at: BTreeMap<JobId, Time>,
    /// Membership survives restart even when rank zero is being replaced.
    #[serde(deserialize_with = "crate::format::since_4")]
    pub services: BTreeMap<JobId, crate::service::Membership>,
    /// Final debits and outstanding reservations by authenticated user.
    #[serde(deserialize_with = "crate::format::since_4")]
    pub credits: BTreeMap<u32, crate::credits::Balance>,
    /// Private, allocation-owned work queues. Only totals survive a final job result.
    #[serde(deserialize_with = "crate::format::since_4")]
    pub sweeps: BTreeMap<JobId, Arc<crate::sweep::Queue>>,
    /// Bounded, per-user GPU workload history.
    #[serde(deserialize_with = "crate::format::since_4")]
    pub gpu_profiles: crate::pairing::Profiles,
    /// User- and workload-specific power history for admission.
    #[serde(deserialize_with = "crate::format::since_4")]
    pub power_profiles: crate::pressure::Profiles,
    /// Home choices and local execution receipts outlive job history.
    #[serde(deserialize_with = "crate::format::since_4")]
    pub federation: crate::federation::Book,
    /// Opted-in, bounded template sizing history.
    #[serde(deserialize_with = "crate::format::since_4")]
    pub sizing: Arc<crate::sizing::Book>,
    /// Opted-in notifications and their provider receipts, independent of job retention.
    #[serde(
        deserialize_with = "crate::format::since_5",
        skip_serializing_if = "crate::format::before_5"
    )]
    pub mail: Arc<crate::mail::Outbox>,
    /// Pending, issued and blocked administrative restart tickets.
    #[serde(
        deserialize_with = "crate::format::since_5",
        skip_serializing_if = "crate::format::before_5"
    )]
    pub reboots: BTreeMap<NodeIdx, crate::reboot::Record>,
    /// Active and unconfirmed fabric claims indexed by original node.
    #[serde(
        deserialize_with = "crate::format::since_5",
        skip_serializing_if = "crate::format::before_5"
    )]
    pub backing: BTreeMap<NodeIdx, crate::equipment::Backing>,
    /// Installed `scrontab` entries by owner user id.
    #[serde(
        deserialize_with = "crate::format::since_6",
        skip_serializing_if = "crate::format::before_6"
    )]
    pub crontabs: BTreeMap<u32, crate::scron::Crontab>,
    /// Registered event triggers (`strigger`).
    #[serde(
        deserialize_with = "crate::format::since_6",
        skip_serializing_if = "crate::format::before_6"
    )]
    pub triggers: crate::trigger::TriggerBook,
    /// Open out-of-service node availability spans.
    #[serde(
        deserialize_with = "crate::format::since_6",
        skip_serializing_if = "crate::format::before_6"
    )]
    pub node_spans: BTreeMap<NodeIdx, crate::node_history::OpenNodeSpan>,
    /// HA leader election epoch (`0` in single-node mode, added in Format 7).
    #[serde(
        default,
        deserialize_with = "crate::format::since_7",
        skip_serializing_if = "crate::format::before_7"
    )]
    pub ha_epoch: u64,
    /// HA term sequence index within `ha_epoch` (added in Format 7).
    #[serde(
        default,
        deserialize_with = "crate::format::since_7",
        skip_serializing_if = "crate::format::before_7"
    )]
    pub ha_term_index: u64,
    /// Dynamically registered nodes outside static configuration (added in Format 7).
    #[serde(
        default,
        deserialize_with = "crate::format::since_7",
        skip_serializing_if = "crate::format::before_7"
    )]
    pub dynamic_nodes: Vec<crate::dynamic_nodes::DynamicNodeRecord>,
    /// Durable ecosystem coordinator state for WCKeys, burst buffers, power save, and remote
    /// licenses (added in Format 7).
    #[serde(
        default,
        deserialize_with = "crate::format::since_7",
        skip_serializing_if = "crate::format::before_7"
    )]
    pub ecosystem: crate::machine::ecosystem::EcosystemState,
    /// Live partition configuration overrides from `scontrol update PartitionName=...`
    /// (added in Format 7).
    #[serde(
        default,
        deserialize_with = "crate::format::since_7",
        skip_serializing_if = "crate::format::before_7"
    )]
    pub part_overrides: BTreeMap<String, crate::cluster::PartitionOverride>,
}

pub use crate::table::JobTable;

/// An event that contradicts the state: the log is damaged or there is a bug.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Inconsistent(pub String);

impl fmt::Display for Inconsistent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "event contradicts the state: {}", self.0)
    }
}

impl std::error::Error for Inconsistent {}

fn wrong<T>(what: impl Into<String>) -> Result<T, Inconsistent> {
    Err(Inconsistent(what.into()))
}

impl State {
    /// Index of a node name.
    #[must_use]
    pub fn node(&self, name: &str) -> Option<NodeIdx> {
        position(&self.node_names, name).map(|i| NodeIdx(i as u32))
    }

    /// Index of a partition name.
    #[must_use]
    pub fn part(&self, name: &str) -> Option<PartIdx> {
        position(&self.part_names, name).map(|i| PartIdx(i as u16))
    }

    /// Index of a generic resource name.
    #[must_use]
    pub fn gres(&self, name: &str) -> Option<GresIdx> {
        position(&self.gres_names, name).map(|i| GresIdx(i as u8))
    }

    /// Final state of a job, if it is over and still remembered.
    #[must_use]
    pub fn outcome(&self, job: JobId) -> Option<Outcome> {
        self.outcomes.get(&job).copied()
    }

    /// Ids of the tasks of an array, whether they still exist or not.
    #[must_use]
    pub fn array_ids(&self, base: JobId) -> Option<std::ops::Range<u32>> {
        self.arrays.get(&base).map(|a| base.0..base.0 + a.count)
    }

    /// Id of the task with a given index in an array, whether it still exists or not.
    #[must_use]
    pub fn array_task(&self, base: JobId, meta: &ArrayMeta, task: u32) -> Option<JobId> {
        let regular = meta.min + (meta.count - 1) * meta.step == meta.max;
        if regular {
            let offset = task.checked_sub(meta.min)?;
            let fits = offset.is_multiple_of(meta.step) && task <= meta.max;
            return fits.then(|| JobId(base.0 + offset / meta.step));
        }
        (base.0..base.0 + meta.count).map(JobId).find(|id| {
            let job = self.jobs.get(*id);
            job.and_then(|j| j.array).is_some_and(|a| a.task == task)
        })
    }

    /// The job, provided that `run` is its current run.
    fn current(&mut self, run: Run) -> Result<&mut Job, Inconsistent> {
        match self.jobs.get_mut(run.job) {
            Some(job) if job.attempt == run.attempt => Ok(job),
            Some(job) => wrong(format!("run {run} is not current, job is at {}", job.run())),
            None => wrong(format!("job {} does not exist", run.job)),
        }
    }

    fn job(&mut self, id: JobId) -> Result<&mut Job, Inconsistent> {
        self.jobs
            .get_mut(id)
            .ok_or_else(|| Inconsistent(format!("job {id} does not exist")))
    }

    /// Applies one event.
    ///
    /// # Errors
    /// If the event contradicts the state. The state may then be partly changed and must
    /// not be used any further.
    pub fn apply(&mut self, event: &Event) -> Result<(), Inconsistent> {
        self.applied += 1;
        crate::mail::observe(&mut self.mail, &self.jobs, self.applied, event)?;
        // The same log entry that removes the attempt also revokes its
        // membership. Recovery cannot observe a promoted and an expired rank.
        if !self.services.is_empty() {
            let withdrawing = match event {
                Event::Ending { run, .. }
                | Event::Requeued { run, .. }
                | Event::Finished { run, .. } => Some(*run),
                Event::NodeDone { report, .. } => Some(report.run),
                Event::Suspended { job, cause, .. } => {
                    if *cause == Some(SuspendCause::Preempt) {
                        None
                    } else {
                        self.jobs.get(*job).map(|j| j.run())
                    }
                }
                Event::Named(..)
                | Event::Submitted { .. }
                | Event::Started { .. }
                | Event::Held { .. }
                | Event::Changed { .. }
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
                | Event::Reboot(..)
                | Event::MemoryReleased(..)
                | Event::Crontab(_)
                | Event::Trigger(_)
                | Event::SuspendUpdated { .. }
                | Event::EpochFence { .. }
                | Event::DynamicNode(_)
                | Event::Ecosystem(_)
                | Event::JobResized { .. }
                | Event::PartitionConfigUpdated { .. } => None,
            };
            if let Some(run) = withdrawing
                && let Some(slot) = self.jobs.get(run.job).and_then(|j| j.array)
                && let Some(m) = self.services.get_mut(&slot.base)
            {
                m.withdraw(run);
                if matches!(event, Event::Finished { .. }) {
                    m.enabled.retain(|id| *id != run.job);
                }
            }
        }
        match event {
            Event::Named(kind, names) => self.named(*kind, names),
            Event::Submitted {
                first,
                spec,
                tasks,
                parts,
                limit,
                priority,
                at,
            } => return self.submitted(*first, spec, tasks, parts, *limit, *priority, *at),
            Event::Started {
                run,
                part,
                alloc,
                eligible,
                at,
                cut,
                inventory,
                attachments,
            } => {
                let mut machines: Vec<Arc<Machine>> = Vec::new();
                for node in alloc
                    .nodes
                    .iter()
                    .filter_map(|a| self.nodes.get(a.node.idx()))
                {
                    if !machines.contains(&node.machine) {
                        machines.push(Arc::clone(&node.machine));
                    }
                }
                let job = self.current(*run)?;
                if job.state != JobState::Pending || !job.active.is_empty() {
                    return wrong(format!("job {} started while {:?}", run.job, job.state));
                }
                let granted = cut.unwrap_or(job.limit);
                if granted > job.limit || job.spec.res.time_min().is_some_and(|min| granted < min) {
                    return wrong(format!("job {} started outside its time bounds", run.job));
                }
                if job.spec.deadline.is_some_and(|end| *at > end - granted) {
                    return wrong(format!(
                        "job {} started too late to meet its deadline",
                        run.job
                    ));
                }
                job.state = JobState::Running;
                job.reason = Reason::None;
                job.note = None;
                job.parts = vec![*part];
                job.active = BitSet::first(alloc.nodes.len());
                job.alloc = Some(Arc::clone(alloc));
                job.tail = None;
                job.machines = machines;
                if !inventory.is_empty() {
                    job.trace
                        .get_or_insert_default()
                        .devices
                        .clone_from(inventory);
                }
                if let Some(limit) = *cut {
                    job.uncut = Some(job.limit);
                    job.limit = limit;
                }
                job.eligible = *eligible;
                job.start = Some(*at);
                job.end = None;
                job.exit = Exit::default();
                job.usage = Usage::default();
                job.steps.clear();
                job.node_end = NodeEnd::Ended;
                job.suspended = None;
                job.suspended_for = Span(0);
                job.suspend_cause = None;
                job.resumed_at = None;
                if let Some((key, _)) = alloc
                    .licenses
                    .iter()
                    .find(|(key, _)| crate::equipment::pooled(key))
                {
                    if attachments.len() != alloc.nodes.len() {
                        return wrong("missing memory grant bindings");
                    }
                    for (a, binding) in alloc.nodes.iter().zip(attachments) {
                        let Some(at) = self.nodes.get(a.node.idx()) else {
                            return wrong("unknown attachment node");
                        };
                        let hold = crate::equipment::Backing {
                            run: *run,
                            epoch: at.epoch,
                            key: key.clone(),
                            binding: binding.clone(),
                            returning: false,
                        };
                        if self.backing.insert(a.node, hold).is_some() {
                            return wrong("second memory grant before node release");
                        }
                    }
                } else if !attachments.is_empty() {
                    return wrong("memory binding without a pool claim");
                }
            }
            Event::Ending { run, cause, at } => {
                let job = self.current(*run)?;
                // A cancellation may follow another cause, so that a run on its way back to
                // the queue does not come back.
                let cancels = matches!(cause, EndCause::Cancelled(_) | EndCause::ScopeEnded);
                if job.active.is_empty() || (job.ending.is_some() && !cancels) {
                    return wrong(format!("run {run} cannot be ended now"));
                }
                job.ending = Some(Ending {
                    cause: *cause,
                    since: *at,
                });
                match cause {
                    EndCause::Cancelled(uid) => {
                        job.state = JobState::Cancelled;
                        job.cancelled_by = Some(*uid);
                    }
                    EndCause::ClientGone | EndCause::ScopeEnded => job.state = JobState::Cancelled,
                    EndCause::NodeFail => job.state = JobState::NodeFail,
                    EndCause::Released(exit) => job.exit = *exit,
                    EndCause::Yield => job.state = JobState::Preempted,
                    EndCause::GpuIdle | EndCause::UsageLimit => job.state = JobState::Timeout,
                    EndCause::Done | EndCause::Requeue { .. } => {}
                }
            }
            Event::NodeDone { rank, report, .. } => {
                self.node_done(*rank, report)?;
                if !self.backing.is_empty()
                    && let Some(a) = self.jobs.get(report.run.job).and_then(|j| j.alloc.as_ref())
                    && let Some(n) = a.nodes.get(*rank as usize)
                    && let Some(hold) = self.backing.get_mut(&n.node)
                    && hold.run == report.run
                {
                    hold.returning = true;
                }
            }
            Event::MemoryReleased(node, run) => {
                if !self.backing.get(node).is_some_and(|h| {
                    h.returning && h.run == *run && self.nodes[node.idx()].epoch == h.epoch
                }) {
                    return wrong("invalid or stale fabric clearance");
                }
                self.backing.remove(node);
            }
            Event::Finished {
                run,
                state,
                exit,
                reason,
                by,
                at,
            } => {
                let job = self.current(*run)?;
                if !job.active.is_empty() || !state.is_final() || job.end.is_some() {
                    return wrong(format!("job {} cannot finish now", run.job));
                }
                if job.alloc.is_none() {
                    // Also cover pending attempts restored from older snapshots.
                    clear_run_data(job);
                }
                job.state = *state;
                job.exit = *exit;
                job.reason = *reason;
                let cancelled = job.ending.take().filter(|e| {
                    *state == JobState::Cancelled && matches!(e.cause, EndCause::Cancelled(_))
                });
                if let Some(since) = job.suspended.take() {
                    job.suspended_for = job.suspended_for + (*at - since);
                }
                job.suspend_cause = None;
                job.resumed_at = None;
                job.start = job.start.or(Some(*at));
                job.end = Some(*at);
                job.cancelled_by = job.cancelled_by.or(*by);
                let outcome = Outcome {
                    state: *state,
                    exit: *exit,
                };
                let job = Job::clone(job);
                if let Some(price) = job.spec.price() {
                    self.credits
                        .entry(job.spec.cred.uid)
                        .or_default()
                        .settle(price, job.elapsed(*at), false)
                        .ok_or_else(|| {
                            Inconsistent(format!("missing credit reservation for {run}"))
                        })?;
                }
                if let Some(queue) = self.sweeps.get_mut(&run.job) {
                    Arc::make_mut(queue).close();
                }
                if let Some(dispatch) = &job.spec.dispatch {
                    self.federation
                        .finished(&dispatch.route, job.id, job.state)?;
                }
                if let Some(ending) = cancelled {
                    self.cancelled_at.insert(run.job, ending.since);
                }
                self.scopes.note(&job);
                let measured = crate::sizing::Book::observation(&job, *at, Some(&self.nodes));
                crate::sizing::Book::record(&mut self.sizing, measured, *at);
                self.outcomes.insert(run.job, outcome);
                if self.outcomes.len() > OUTCOMES_KEPT {
                    self.outcomes.pop_first();
                }
                self.give_up_key(job.spec.cred.uid, job.array.map_or(job.id, |a| a.base));
            }
            Event::Requeued {
                run,
                hold,
                reason,
                launch_failures,
                at,
            } => {
                let job = self.current(*run)?;
                if !job.active.is_empty() {
                    return wrong(format!("run {run} still holds resources"));
                }
                let previous = job
                    .spec
                    .price()
                    .map(|p| (job.spec.cred.uid, p, job.end.is_some(), job.elapsed(*at)));
                let interrupted = crate::sizing::Book::observation(job, *at, None);
                queue_again(job, *hold, *reason, *at);
                job.launch_failures = *launch_failures;
                if let Some((uid, price, ended, elapsed)) = previous {
                    let balance = self.credits.entry(uid).or_default();
                    let applied = if ended {
                        balance.hold(price.reserve)
                    } else {
                        balance.settle(price, elapsed, true)
                    };
                    applied.ok_or_else(|| {
                        Inconsistent(format!("invalid credits on requeue of {run}"))
                    })?;
                }
                if let Some(queue) = self.sweeps.get_mut(&run.job) {
                    if queue.status().closed {
                        self.sweeps.remove(&run.job);
                    } else {
                        Arc::make_mut(queue).requeue();
                    }
                }
                crate::sizing::Book::record(&mut self.sizing, interrupted, *at);
                self.outcomes.remove(&run.job);
                self.cancelled_at.remove(&run.job);
            }
            Event::Undone { run, at } => {
                self.undone(*run, *at)?;
                if self.sweeps.get(&run.job).is_some_and(|q| q.status().closed) {
                    self.sweeps.remove(&run.job);
                }
                self.cancelled_at.remove(&run.job);
            }
            Event::Sweep { run, at, change } => {
                use crate::sweep::{Change, Queue};
                let valid = |job: &Arc<Job>| {
                    job.run() == *run
                        && job.ending.is_none()
                        && job.state == JobState::Running
                        && job.holds_resources()
                };
                if !self.jobs.get(run.job).is_some_and(valid) {
                    return wrong("sweep change outside a live allocation");
                }
                if let Change::Opened(plan) = change.as_ref() {
                    if self.sweeps.contains_key(&run.job) {
                        return wrong("a sweep already exists");
                    }
                    let queue = Queue::new(plan.clone()).map_err(|e| Inconsistent(e.into()))?;
                    self.sweeps.insert(run.job, Arc::new(queue));
                } else {
                    let Some(queue) = self.sweeps.get_mut(&run.job) else {
                        return wrong("no sweep on this job");
                    };
                    Arc::make_mut(queue)
                        .apply(change, *at)
                        .map_err(|e| Inconsistent(e.into()))?;
                }
            }
            Event::Work { run, work, .. } => self.current(*run)?.work = Some(work.clone()),
            Event::Artifact(descriptor) => {
                let j = self.current(descriptor.run)?;
                let fields = descriptor.fields();
                let work = j.work.get_or_insert_with(Default::default);
                if j.state != JobState::Running
                    || j.ending.is_some()
                    || !crate::artifact::valid(&descriptor.name)
                    || descriptor.bytes as usize > crate::artifact::LIMIT
                    || descriptor.rows > descriptor.bytes
                    || work.artifacts.len() >= crate::artifact::MOST
                    || work.artifacts.iter().any(|a| a.name == descriptor.name)
                    || !outcome::fits(&j.spec.labels, &fields)
                {
                    return wrong("invalid artifact attachment");
                }
                work.artifacts.push(*descriptor.clone());
                outcome::merge(&mut Arc::make_mut(&mut j.spec).labels, &fields);
            }
            Event::Service(members) => {
                let Some(previous) = self.services.get_mut(&members.base) else {
                    return wrong("missing service");
                };
                if previous.plan != members.plan || previous.generation > members.generation {
                    return wrong("invalid service generation");
                }
                previous.clone_from(members);
            }
            Event::PowerProfile { run, at, watts } => {
                let job = self.current(*run)?;
                if job.start.is_none() || job.end.is_some() || job.holds_resources() || *watts == 0
                {
                    return wrong(format!("invalid historical power record of {run}"));
                }
                let spec = Arc::clone(&job.spec);
                self.power_profiles.learn(&spec, *at, *watts);
            }
            Event::GpuProfile { run, at, load } => {
                let job = self.current(*run)?;
                if job.start.is_none()
                    || job.end.is_some()
                    || job.holds_resources()
                    || !load.valid()
                {
                    return wrong(format!("invalid measured profile of {run}"));
                }
                let spec = Arc::clone(&job.spec);
                self.gpu_profiles.learn(&spec, *at, *load);
            }
            Event::Routed { uid, route, cancel } => {
                self.federation.record(*uid, route, *cancel, None)?;
            }
            Event::Phase { run, interval } => {
                let job = self.current(*run)?;
                if job.end.is_some() || !interval.kind.controller() || interval.rank.is_some() {
                    return wrong(format!("invalid controller phase for {run}"));
                }
                job.trace
                    .get_or_insert_default()
                    .record(*interval, crate::trace::PER_ATTEMPT);
            }
            Event::Mail(_) => {}
            Event::Reboot(node, next) => {
                if node.idx() >= self.nodes.len() {
                    return wrong("unknown reboot node".to_owned());
                }
                if let Some(ticket) = next {
                    self.reboots.insert(*node, ticket.clone());
                } else {
                    self.reboots.remove(node);
                }
            }
            Event::Eligible { run, at } => {
                let job = self.current(*run)?;
                if job.state != JobState::Pending || *at < job.submit {
                    return wrong(format!("invalid eligibility time for {run}"));
                }
                job.eligible = *at;
                job.reason = Reason::None;
            }
            Event::Held { job, hold, at } => {
                let job = self.job(*job)?;
                if job.hold.is_some()
                    && hold.is_none()
                    && job.state == JobState::Pending
                    && let Some(since) = at
                {
                    job.eligible = crate::accrual::eligible_since(job.submit, job.eligible, *since);
                }
                if job.hold == Some(Hold::SpecialExit) && *hold != job.hold {
                    job.exit = Exit::default();
                }
                job.hold = *hold;
                job.reason = match hold {
                    Some(Hold::User | Hold::SpecialExit) => Reason::JobHeldUser,
                    Some(Hold::Admin) => Reason::JobHeldAdmin,
                    None => Reason::None,
                };
                if hold.is_none() {
                    job.launch_failures = 0;
                }
            }
            Event::Changed { job, change, parts } => {
                self.changed(*job, change, parts.as_deref())?;
            }
            Event::Relicensed { job, licenses } => {
                let job = self.job(*job)?;
                let Some(alloc) = &mut job.alloc else {
                    return wrong(format!("job {} holds nothing", job.id));
                };
                Arc::make_mut(alloc).licenses.clone_from(licenses);
            }
            Event::Suspended { job, at, cause } => {
                let job = self.job(*job)?;
                job.state = JobState::Suspended;
                job.suspended = Some(*at);
                job.suspend_cause = *cause;
            }
            Event::Resumed { job, at } => {
                let job = self.job(*job)?;
                job.state = JobState::Running;
                if let Some(since) = job.suspended.take() {
                    job.suspended_for = job.suspended_for + (*at - since);
                }
                job.suspend_cause = None;
                job.resumed_at = Some(*at);
            }
            Event::SuspendUpdated { job, cause, at: _ } => {
                let job = self.job(*job)?;
                if job.state != JobState::Suspended || job.suspended.is_none() {
                    return wrong(format!("job {} is not suspended", job.id));
                }
                job.suspend_cause = Some(*cause);
            }
            Event::Crontab(change) => match change {
                crate::scron::ScronChange::Installed { uid, crontab } => {
                    if crontab.uid != *uid {
                        return wrong(format!("crontab uid {} does not match {uid}", crontab.uid));
                    }
                    self.crontabs
                        .insert(*uid, crate::scron::Crontab::clone(crontab));
                }
                crate::scron::ScronChange::Removed { uid } => {
                    self.crontabs.remove(uid);
                }
                crate::scron::ScronChange::Fired {
                    uid,
                    entry,
                    slot,
                    job,
                } => {
                    let Some(tab) = self.crontabs.get_mut(uid) else {
                        return wrong(format!("crontab for uid {uid} does not exist"));
                    };
                    let Some(item) = tab.entries.get_mut(*entry as usize) else {
                        return wrong(format!(
                            "crontab entry {entry} for uid {uid} does not exist"
                        ));
                    };
                    item.last_slot = Some(*slot);
                    item.last_job = Some(*job);
                }
            },
            Event::Trigger(event) => {
                if let Err(why) = self.triggers.apply(event) {
                    return wrong(why.to_string());
                }
            }
            Event::EpochFence { epoch, at: _ } => {
                if *epoch < self.ha_epoch {
                    return wrong(format!(
                        "stale HA epoch {epoch} < current {}",
                        self.ha_epoch
                    ));
                }
                if *epoch > self.ha_epoch {
                    self.ha_epoch = *epoch;
                    self.ha_term_index = 0;
                } else {
                    self.ha_term_index = self.ha_term_index.saturating_add(1);
                }
            }
            Event::DynamicNode(ev) => {
                if let Err(why) =
                    crate::dynamic_nodes::apply(&mut self.dynamic_nodes, &self.node_names, ev)
                {
                    return wrong(why.to_string());
                }
            }
            Event::Ecosystem(ev) => {
                if let Err(why) = self.ecosystem.apply(ev) {
                    return wrong(why.to_string());
                }
            }
            Event::JobResized {
                job,
                min_nodes,
                max_nodes,
                alloc,
                active,
                added: _,
                removed: _,
            } => {
                let mut machines: Vec<Arc<Machine>> = Vec::new();
                if let Some(alloc) = alloc {
                    for node in alloc
                        .nodes
                        .iter()
                        .filter_map(|a| self.nodes.get(a.node.idx()))
                    {
                        if !machines.contains(&node.machine) {
                            machines.push(Arc::clone(&node.machine));
                        }
                    }
                }
                let entry = self.job(*job)?;
                if let (Some(alloc), Some(active)) = (alloc, active) {
                    if !entry.holds_resources() {
                        return wrong(format!(
                            "job {} resized allocation while {:?}",
                            entry.id, entry.state
                        ));
                    }
                    if active.is_empty() || active.len() > alloc.nodes.len() {
                        return wrong(format!("job {} resized to invalid active set", entry.id));
                    }
                    entry.alloc = Some(Arc::clone(alloc));
                    entry.active = active.clone();
                    entry.machines = machines;
                }
                let res = &mut Arc::make_mut(&mut entry.spec).res;
                res.min_nodes = *min_nodes;
                res.max_nodes = *max_nodes;
            }
            Event::PartitionConfigUpdated {
                part,
                override_patch,
            } => {
                let Some(name) = self.part_names.get(part.idx()).cloned() else {
                    return wrong(format!("partition {part} does not exist"));
                };
                if let Some(state) = override_patch.state
                    && let Some(p) = self.part_states.get_mut(part.idx())
                {
                    *p = Some(state);
                }
                self.part_overrides
                    .entry(name)
                    .or_default()
                    .merge_from(override_patch);
            }
            Event::Purged(jobs) => {
                for id in jobs {
                    self.cancelled_at.remove(id);
                    let base = self
                        .jobs
                        .get(*id)
                        .and_then(|j| j.array)
                        .map(|a| a.base)
                        .filter(|b| self.services.contains_key(b));
                    self.sweeps.remove(id);
                    if self.jobs.remove(*id).is_none() {
                        return wrong(format!("purged job {id} does not exist"));
                    }
                    if let Some(base) = base
                        && self.services[&base]
                            .slots()
                            .all(|slot| self.jobs.get(slot).is_none())
                    {
                        self.services.remove(&base);
                    }
                }
            }
            Event::NodeSet { node, status, at } => {
                match self.nodes.get_mut(node.idx()) {
                    Some(n) => n.status = status.clone(),
                    None => return wrong(format!("node {node} does not exist")),
                }
                if let Some(at) = at {
                    match crate::node_history::NodeSpanKind::from_admin(status.admin) {
                        Some(kind) => {
                            let reason = status.reason.as_ref().map(|r| r.text.clone());
                            match self.node_spans.entry(*node) {
                                std::collections::btree_map::Entry::Vacant(slot) => {
                                    slot.insert(crate::node_history::OpenNodeSpan {
                                        kind,
                                        start: *at,
                                        reason,
                                    });
                                }
                                std::collections::btree_map::Entry::Occupied(mut slot) => {
                                    if slot.get().kind != kind {
                                        slot.insert(crate::node_history::OpenNodeSpan {
                                            kind,
                                            start: *at,
                                            reason,
                                        });
                                    }
                                }
                            }
                        }
                        None => {
                            self.node_spans.remove(node);
                        }
                    }
                }
            }
            Event::NodeSeen {
                node,
                hardware,
                epoch,
                at,
            } => match self.nodes.get_mut(node.idx()) {
                Some(n) => {
                    n.epoch = *epoch;
                    n.machine = Arc::new(Machine::from(&**hardware));
                    n.hardware = Some(Arc::clone(hardware));
                    n.seen = Some(*at);
                }
                None => return wrong(format!("node {node} does not exist")),
            },
            Event::PartitionSet { part, state } => match self.part_states.get_mut(part.idx()) {
                Some(p) => {
                    *p = Some(*state);
                    if let Some(name) = self.part_names.get(part.idx())
                        && let Some(ov) = self.part_overrides.get_mut(name)
                    {
                        ov.state = Some(*state);
                    }
                }
                None => return wrong(format!("partition {part} does not exist")),
            },
            Event::Accounts(change) => {
                if let Err(why) = Arc::make_mut(&mut self.accounts).apply(change) {
                    return wrong(why);
                }
                Arc::make_mut(&mut self.usage).apply(&self.accounts, change);
            }
            Event::Accrual(list) => {
                for (run, clock) in list {
                    let job = self.current(*run)?;
                    if job.state != JobState::Pending
                        || clock.banked.0 < 0
                        || clock.since.is_some() && clock.waiting.is_none()
                    {
                        return wrong(format!("invalid age interval for {run}"));
                    }
                    job.accrual = Some(Box::new(*clock));
                }
            }
            Event::Reprioritized(list) => {
                for (id, priority) in list {
                    self.job(*id)?.priority = *priority;
                }
            }
            Event::Layouts(list) => {
                for (node, layout) in list {
                    match self.nodes.get_mut(node.idx()) {
                        Some(n) => n.layout.clone_from(layout),
                        None => return wrong(format!("node {node} does not exist")),
                    }
                }
            }
            Event::ScopeOpened {
                uid,
                path,
                limits,
                at,
            } => {
                if self.scopes.get(*uid, path).is_some() {
                    return wrong(format!("scope {path} of user {uid} exists already"));
                }
                let scope = Scope {
                    opened: *at,
                    limits: Limits::clone(limits),
                    ..Scope::default()
                };
                self.scopes.insert(*uid, path, scope);
            }
            Event::ScopeEnded { uid, path, why, at } => {
                self.scope(*uid, path)?.ended = Some((*why, *at));
            }
            Event::ScopeResumed { uid, path } => {
                let scope = self.scope(*uid, path)?;
                (scope.stopped, scope.in_a_row, scope.last_failure) = (false, 0, None);
            }
            Event::ScopeSpent { job, cost } => {
                let spec = Arc::clone(&self.job(*job)?.spec);
                if let Some(path) = &spec.scope {
                    self.scopes.spend(spec.cred.uid, path, *cost);
                }
            }
            Event::Reserved(r) => {
                self.reservations
                    .insert(r.name.clone(), Reservation::clone(r));
            }
            Event::Unreserved(name) => {
                if self.reservations.remove(name).is_none() {
                    return wrong(format!("reservation {name} does not exist"));
                }
            }
            Event::ScopesForgotten { uid, paths } => {
                for path in paths {
                    if !self.scopes.remove(*uid, path) {
                        return wrong(format!("scope {path} of user {uid} does not exist"));
                    }
                }
            }
        }
        Ok(())
    }

    /// Frees the key of a job, or of an array, that is over without a result of its own: then the
    /// same submission is worth another try.
    fn give_up_key(&mut self, uid: u32, first: JobId) {
        if !self.keys.has(uid, first) {
            return;
        }
        let mut tasks = self.array_ids(first).unwrap_or(first.0..first.0 + 1);
        let without = |id: u32| {
            self.outcome(JobId(id))
                .is_some_and(|o| !o.state.is_result())
        };
        if tasks.all(without) {
            self.keys.remove(uid, first);
        }
    }

    /// Takes back the cancellation of a job. One that is still on its way out goes back to the
    /// queue once it is gone. One that never ran waits again as it did, with its age. One that
    /// ran is queued for another attempt, as after a requeue.
    fn undone(&mut self, run: Run, at: Time) -> Result<(), Inconsistent> {
        let job = self.current(run)?;
        if let Some(ending) = &mut job.ending {
            if !matches!(ending.cause, EndCause::Cancelled(_)) {
                return wrong(format!("run {run} is not being cancelled"));
            }
            ending.cause = EndCause::Requeue { hold: false };
            job.state = if job.suspended.is_some() {
                JobState::Suspended
            } else {
                JobState::Running
            };
            job.cancelled_by = None;
            // A replacement may have taken and released the key while the
            // original attempt was stopping. Reclaim it before we requeue.
            let spec = Arc::clone(&job.spec);
            let first = job.array.map_or(job.id, |a| a.base);
            self.reclaim_undo_key(&spec, first, at);
            return Ok(());
        }
        if job.state != JobState::Cancelled || job.end.is_none() || !job.active.is_empty() {
            return wrong(format!("job {} was not cancelled", run.job));
        }
        // What the scopes of the job noted when it ended does not stand.
        let ended = Job::clone(job);
        let hold = match job.hold {
            Some(Hold::User | Hold::SpecialExit) => Reason::JobHeldUser,
            Some(Hold::Admin) => Reason::JobHeldAdmin,
            None => Reason::None,
        };
        if job.alloc.is_some() {
            queue_again(job, None, hold, at);
        } else {
            if let Some(clock) = &mut job.accrual {
                **clock = clock.decide(job.end.unwrap_or(at), false, false);
            }
            job.state = JobState::Pending;
            job.reason = hold;
            (job.start, job.end, job.cancelled_by) = (None, None, None);
            job.exit = Exit::default();
            untie(job);
        }
        job.note = None;
        self.outcomes.remove(&run.job);
        self.scopes.unnote(&ended);
        self.reserve_credits(&ended.spec, 1)?;
        let first = ended.array.map_or(ended.id, |a| a.base);
        self.reclaim_undo_key(&ended.spec, first, at);
        Ok(())
    }

    fn reclaim_undo_key(&mut self, spec: &JobSpec, first: JobId, at: Time) {
        if let Some(key) = &spec.key
            && self.keys.find(spec.cred.uid, key).is_none()
        {
            self.keys.insert(spec.cred.uid, first, key.clone(), at);
        }
    }

    fn scope(&mut self, uid: u32, path: &str) -> Result<&mut Scope, Inconsistent> {
        let scope = self.scopes.get_mut(uid, path);
        scope.ok_or_else(|| Inconsistent(format!("scope {path} of user {uid} does not exist")))
    }

    fn named(&mut self, kind: NameKind, names: &[String]) {
        let list = match kind {
            NameKind::Node => &mut self.node_names,
            NameKind::Partition => &mut self.part_names,
            NameKind::Gres => &mut self.gres_names,
        };
        list.extend(names.iter().cloned());
        self.nodes
            .resize_with(self.node_names.len(), NodeRecord::default);
        self.part_states.resize(self.part_names.len(), None);
    }

    #[allow(clippy::too_many_arguments)]
    fn submitted(
        &mut self,
        first: JobId,
        spec: &Arc<JobSpec>,
        tasks: &[u32],
        parts: &[PartIdx],
        limit: Span,
        priority: u32,
        at: Time,
    ) -> Result<(), Inconsistent> {
        let count = tasks.len().max(1) as u32;
        if first.0 < self.next_job {
            return wrong(format!("job id {first} was used before"));
        }
        self.reserve_credits(spec, count)?;
        if let Some(dispatch) = &spec.dispatch {
            if count != 1 || dispatch.cancel || dispatch.seal != [0; 32] {
                return wrong("invalid federated submission".to_owned());
            }
            self.federation
                .record(spec.cred.uid, &dispatch.route, false, Some(first))?;
        }
        if let Some(key) = &spec.key {
            self.keys.insert(spec.cred.uid, first, key.clone(), at);
        }
        let hold = spec.hold.then_some(Hold::User);
        if let Some(plan) = spec.service {
            if !plan.accepts(spec) || count != plan.capacity || first.0.checked_add(count).is_none()
            {
                return wrong("invalid service slots");
            }
            self.services
                .insert(first, crate::service::Membership::new(first, plan));
        }
        let blank = Job {
            id: first,
            array: None,
            spec: Arc::clone(spec),
            parts: parts.to_vec(),
            state: JobState::Pending,
            ending: None,
            reason: if spec.hold {
                Reason::JobHeldUser
            } else {
                Reason::None
            },
            note: None,
            hold,
            priority,
            priority_fixed: false,
            submit: at,
            eligible: at,
            start: None,
            end: None,
            limit,
            uncut: None,
            attempt: 0,
            launch_failures: 0,
            alloc: None,
            active: BitSet::new(),
            exit: Exit::default(),
            cancelled_by: None,
            usage: Usage::default(),
            steps: Vec::new(),
            tail: None,
            machines: Vec::new(),
            node_end: NodeEnd::Ended,
            suspended: None,
            suspended_for: Span(0),
            work: None,
            trace: None,
            accrual: None,
            suspend_cause: None,
            resumed_at: None,
        };
        if tasks.is_empty() {
            self.jobs.insert(blank);
        } else {
            for (i, task) in tasks.iter().enumerate() {
                self.jobs.insert(Job {
                    id: JobId(first.0 + i as u32),
                    array: Some(ArrayTask {
                        base: first,
                        task: *task,
                    }),
                    ..blank.clone()
                });
            }
            let mut gaps = tasks.windows(2).map(|w| w[1] - w[0]);
            let step = gaps
                .next()
                .filter(|first| gaps.all(|gap| gap == *first))
                .unwrap_or(1);
            self.arrays.insert(
                first,
                ArrayMeta {
                    count,
                    min: tasks[0],
                    max: tasks[tasks.len() - 1],
                    step,
                    max_running: spec.array.as_ref().and_then(|a| a.max_running),
                },
            );
            if self.arrays.len() > ARRAYS_KEPT {
                self.arrays.pop_first();
            }
        }
        self.next_job = first.0 + count;
        Ok(())
    }

    fn node_done(&mut self, rank: u32, report: &Report) -> Result<(), Inconsistent> {
        let job = self.current(report.run)?;
        if !job.active.contains(rank as usize) {
            return wrong(format!("node {rank} of run {} was done before", report.run));
        }
        job.active.remove(rank as usize);
        if let Some(trace) = &report.trace {
            job.trace.get_or_insert_default().receive(rank, trace);
        }
        job.usage = job.usage.plus(report.usage);
        for step in &report.steps {
            merge_step(&mut job.steps, step);
        }
        if let Some(tail) = &report.tail {
            job.tail = Some(Arc::new(tail.clone()));
        }
        // What went wrong anywhere counts; otherwise the first node speaks for the job.
        // A node lost, a launch failing or a client going away once the run is already
        // being ended changes nothing: it must not queue again a script that finished, or
        // a cancelled job, nor turn a lost node into a cancellation. The same goes for a
        // node that sends a guest away. But if one of these is why the run is ending, the
        // node says whether it was over by itself before it heard.
        let cause = job.ending.as_ref().map(|e| e.cause);
        let gone = matches!(report.end, NodeEnd::Lost | NodeEnd::BadNode);
        let end = match report.end {
            // It cannot say that any more.
            NodeEnd::Lost | NodeEnd::BadNode if cause == Some(EndCause::ClientGone) => {
                NodeEnd::ClientGone
            }
            // Nor was it over by itself if the node sent it away.
            NodeEnd::Yielded if cause == Some(EndCause::ClientGone) => NodeEnd::ClientGone,
            // A guest whose client went while it was on its way out has left all the same.
            NodeEnd::ClientGone if cause == Some(EndCause::Yield) => NodeEnd::Yielded,
            end => end,
        };
        let too_late = match cause {
            None | Some(EndCause::Yield | EndCause::ClientGone) => false,
            Some(_) => gone || matches!(end, NodeEnd::ClientGone | NodeEnd::Yielded),
        };
        // A cooperative batch retry must count a lost secondary even if the
        // script reported first. A client step has no retry and its first
        // terminal report must keep its original result.
        let saving = job.spec.kind == crate::spec::JobKind::Batch
            && cause == Some(EndCause::Yield)
            && (job.spec.save_and_yield
                || job
                    .work
                    .as_ref()
                    .and_then(|w| w.displaced)
                    .is_some_and(|d| d.attempt == job.attempt));
        let lost_while_saving = saving && job.node_end == NodeEnd::Yielded && gone;
        let first_result = job.node_end == NodeEnd::Ended && !too_late;
        // A natural failure outranks a peer's acknowledgement of a yield or
        // disconnect order. A spontaneous ClientGone is itself a result.
        let own_failure = matches!(cause, Some(EndCause::Yield | EndCause::ClientGone))
            && matches!(job.node_end, NodeEnd::Yielded | NodeEnd::ClientGone)
            && matches!(
                end,
                NodeEnd::TimeLimit | NodeEnd::OutOfMemory | NodeEnd::ShardLimit | NodeEnd::BadJob
            );
        // The peer's launch failed before the script host was lost. We
        // cannot infer that its script never ran, even with no step record.
        let leader_lost = rank == 0
            && job.spec.kind == crate::spec::JobKind::Batch
            && job.node_end == NodeEnd::BadNode
            && end == NodeEnd::Lost;
        // Any agent may report a failed reset, including the last peer
        // after a failure elsewhere would normally trigger a batch retry.
        if first_result
            || own_failure
            || lost_while_saving
            || leader_lost
            || end == NodeEnd::CleanupFailed
        {
            job.node_end = end;
        }
        if job.note.is_none()
            || own_failure && report.note.is_some()
            || end == NodeEnd::CleanupFailed
        {
            job.note.clone_from(&report.note);
        }
        // What processes did on their own counts. What ending them did to them does not: a
        // job must not turn into a failure because its leftovers were killed.
        let counts = rank == 0 || !matches!(job.spec.kind, crate::spec::JobKind::Batch);
        // A guest that was over before it heard that it should leave has ended by itself, and
        // so has a job that was over before its client went away.
        let by_itself = match cause {
            None => true,
            Some(EndCause::Yield | EndCause::ClientGone) => {
                matches!(report.end, NodeEnd::Ended | NodeEnd::BadJob)
            }
            Some(_) => false,
        };
        if counts && by_itself {
            job.exit = job.exit.worst(report.exit);
        }
        // A script that ended by itself leaves nothing to take up again, even if another
        // node has yet to be sent away, or has already answered that it was: from here on
        // the run is simply over.
        if by_itself
            && rank == 0
            && job.spec.kind == crate::spec::JobKind::Batch
            && let Some(ending) = &mut job.ending
        {
            // A natural script result that preceded the yield takes priority
            // over a secondary node lost while responding to that order.
            if matches!(job.node_end, NodeEnd::Yielded | NodeEnd::ClientGone)
                || saving && matches!(job.node_end, NodeEnd::Lost | NodeEnd::BadNode)
            {
                job.node_end = report.end;
            }
            ending.cause = EndCause::Done;
        }
        Ok(())
    }

    fn changed(
        &mut self,
        id: JobId,
        change: &JobChange,
        parts: Option<&[PartIdx]>,
    ) -> Result<(), Inconsistent> {
        if let JobChange::Throttle(n) = change {
            let base = self.job(id)?.array.map_or(id, |a| a.base);
            if let Some(a) = self.arrays.get_mut(&base) {
                a.max_running = (*n > 0).then_some(*n);
            }
            return Ok(());
        }
        let job = self.job(id)?;
        if let Some(parts) = parts {
            job.parts = parts.to_vec();
        }
        let spec = &mut job.spec;
        match change {
            JobChange::Limit(limit) => (job.limit, job.uncut) = (*limit, None),
            JobChange::Priority(p) => {
                job.priority = *p;
                job.priority_fixed = true;
            }
            JobChange::Nice(n) => Arc::make_mut(spec).nice = *n,
            JobChange::Name(n) => Arc::make_mut(spec).name.clone_from(n),
            JobChange::Comment(c) => Arc::make_mut(spec).comment.clone_from(c),
            JobChange::Begin(t) => Arc::make_mut(spec).begin = Some(*t),
            JobChange::Deadline(t) => Arc::make_mut(spec).deadline = *t,
            JobChange::Specialization(request) => {
                let spec = Arc::make_mut(spec);
                spec.res.exclusive = true;
                spec.res.set_extras(|e| e.specialization = Some(*request));
            }
            JobChange::NumNodes { min, max } => {
                let res = &mut Arc::make_mut(spec).res;
                res.min_nodes = *min;
                res.max_nodes = *max;
            }
            JobChange::Dependency(d) => Arc::make_mut(spec).dependency.clone_from(d),
            JobChange::Partitions(p) => Arc::make_mut(spec).partitions.clone_from(p),
            JobChange::Requeue(r) => Arc::make_mut(spec).requeue = Some(*r),
            JobChange::Reservation(r) => Arc::make_mut(spec).res.reservation.clone_from(r),
            JobChange::Account { name, assoc } => {
                let spec = Arc::make_mut(spec);
                (spec.account, spec.assoc) = (Some(name.clone()), *assoc);
            }
            JobChange::Qos(name) => Arc::make_mut(spec).qos = Some(name.clone()),
            JobChange::Outcome(entries) => outcome::merge(&mut Arc::make_mut(spec).labels, entries),
            JobChange::Licenses(l) => Arc::make_mut(spec)
                .res
                .set_extras(|extras| extras.licenses.clone_from(l)),
            JobChange::Switches(s) => Arc::make_mut(spec)
                .res
                .set_extras(|extras| extras.switches = *s),
            JobChange::Throttle(_) => {}
        }
        Ok(())
    }
}

/// Whoever waited for a job that had ended has had an answer. Now it runs for its own sake.
fn untie(job: &mut Job) {
    if job.spec.tied {
        Arc::make_mut(&mut job.spec).tied = false;
    }
}

/// Node measurements belong to one attempt. The previous record has
/// already been copied for history before the next attempt is created.
fn clear_run_data(job: &mut Job) {
    job.note = None;
    job.usage = Usage::default();
    job.steps.clear();
    job.tail = None;
    job.machines.clear();
    job.node_end = NodeEnd::Ended;
    job.suspended = None;
    job.suspended_for = Span(0);
    job.suspend_cause = None;
    job.resumed_at = None;
}

/// Puts a job that holds nothing back into the queue as its next attempt.
fn queue_again(job: &mut Job, hold: Option<Hold>, reason: Reason, at: Time) {
    clear_run_data(job);
    job.state = JobState::Pending;
    job.attempt += 1;
    job.trace = None;
    if let Some(work) = &mut job.work {
        work.pause = crate::work::Pause::default();
        work.artifacts.clear();
        work.warnings.clear();
        work.idle_warning = None;
    }
    job.ending = None;
    job.reason = reason;
    job.hold = hold.or(job.hold);
    job.limit = job.uncut.take().unwrap_or(job.limit);
    if job.end.is_some() {
        untie(job);
    }
    // What the last attempt found is not what the next one will.
    if outcome::of(&job.spec.labels).next().is_some() {
        outcome::forget(&mut Arc::make_mut(&mut job.spec).labels);
    }
    job.alloc = None;
    job.start = None;
    job.end = None;
    job.submit = at;
    job.eligible = at;
    job.accrual = None;
    if job.hold != Some(Hold::SpecialExit) {
        job.exit = Exit::default();
    }
    job.cancelled_by = None;
    job.suspended = None;
}

/// Adds a node's part of a step to what other nodes reported about it.
pub fn merge_step(steps: &mut Vec<crate::job::Step>, step: &crate::job::Step) {
    if let Some(s) = steps.iter_mut().find(|s| s.id == step.id) {
        s.start = s.start.min(step.start);
        s.end = s.end.max(step.end);
        s.exit = s.exit.worst(step.exit);
        s.state = s.state.max(step.state);
        s.tasks += step.tasks;
        s.cpus += step.cpus;
        s.nodes += step.nodes;
        s.usage = s.usage.plus(step.usage);
    } else {
        steps.push(step.clone());
        steps.sort_by_key(|s| s.id);
    }
}

fn position(names: &[String], name: &str) -> Option<usize> {
    names.iter().position(|n| n == name)
}

#[cfg(test)]
mod ecosystem_tests {
    use super::*;
    use crate::machine::burst_buffer::BbPhase;
    use crate::machine::ecosystem::{EcosystemEvent, parse_bb_directives};
    use crate::machine::power_save::PowerState;

    #[test]
    fn format7_durable_ecosystem_state_and_fixtures() -> Result<(), Box<dyn std::error::Error>> {
        let events = vec![
            Event::Ecosystem(Box::new(EcosystemEvent::ConfigureBbPool {
                plugin_type: Some("burst_buffer/datawarp".to_owned()),
                name: "default".to_owned(),
                total_gib: 100,
            })),
            Event::Ecosystem(Box::new(EcosystemEvent::BbCreatePersistent {
                name: "scratch-p".to_owned(),
                pool: "default".to_owned(),
                gib: 20,
                owner_uid: 1000,
            })),
            Event::Ecosystem(Box::new(EcosystemEvent::BbReserve {
                job: JobId(7),
                pool: "default".to_owned(),
                gib: 16,
            })),
            Event::Ecosystem(Box::new(EcosystemEvent::BbBeginStageIn { job: JobId(7) })),
            Event::Ecosystem(Box::new(EcosystemEvent::BbFinishStageIn {
                job: JobId(7),
                ok: true,
            })),
            Event::Ecosystem(Box::new(EcosystemEvent::BbBeginStageOut { job: JobId(7) })),
            Event::Ecosystem(Box::new(EcosystemEvent::BbFinishStageOut {
                job: JobId(7),
                ok: true,
            })),
            Event::Ecosystem(Box::new(EcosystemEvent::WckeyConfigure {
                track_wckey: false,
                def_wckey: Some("default-key".to_owned()),
            })),
            Event::Ecosystem(Box::new(EcosystemEvent::WckeyAdmit {
                job: JobId(7),
                user: "alice".to_owned(),
                key: Some("Proj-Alpha".to_owned()),
            })),
            Event::Ecosystem(Box::new(EcosystemEvent::WckeyAccrue {
                job: JobId(7),
                cpu_secs: 42,
            })),
            Event::Ecosystem(Box::new(EcosystemEvent::PowerConfigure {
                suspend_time: Some(Span::from_secs(60)),
                resume_timeout: Span::from_secs(30),
                suspend_rate: 4,
                resume_rate: 4,
                suspend_program: Some("/bin/true".to_owned()),
                resume_program: Some("/bin/true".to_owned()),
            })),
            Event::Ecosystem(Box::new(EcosystemEvent::PowerRegisterNode {
                node: NodeIdx(0),
                name: "n0".to_owned(),
                at: Time::from_secs(0),
            })),
            Event::Ecosystem(Box::new(EcosystemEvent::PowerBeginSuspend {
                node: NodeIdx(0),
                at: Time::from_secs(60),
            })),
            Event::Ecosystem(Box::new(EcosystemEvent::PowerFinishSuspend {
                node: NodeIdx(0),
                ok: true,
            })),
            Event::Ecosystem(Box::new(EcosystemEvent::RemoteLicenseSync {
                name: "fluent".to_owned(),
                server: "licdb".to_owned(),
                quota: 8,
                at: Time::from_secs(60),
            })),
        ];

        let mut st = State::default();
        for ev in &events {
            st.apply(ev)?;
        }

        // Format-7 round-trip preserves every ecosystem sub-book.
        let bytes_v7 = postcard::to_stdvec(&st)?;
        let restored: State = postcard::from_bytes(&bytes_v7)?;
        assert_eq!(restored.ecosystem, st.ecosystem);

        // Deterministic WAL replay matches live state.
        let mut replayed = State::default();
        for ev in &events {
            replayed.apply(ev)?;
        }
        assert_eq!(replayed.ecosystem, st.ecosystem);

        let view = restored.ecosystem.view(Time::from_secs(60));
        assert_eq!(view.burst_buffers.pools.len(), 1);
        assert_eq!(view.burst_buffers.pools[0].used_gib, 20);
        assert_eq!(view.burst_buffers.pools[0].free_gib, 80);
        assert_eq!(view.persistent_buffers.len(), 1);
        assert_eq!(view.recent_bb.len(), 1);
        assert_eq!(view.recent_bb[0].phase, BbPhase::Released);
        assert_eq!(view.wckeys.len(), 1);
        assert_eq!(view.wckeys[0].name, "proj-alpha");
        assert_eq!(view.wckeys[0].jobs, 1);
        assert_eq!(view.wckeys[0].cpu_secs, 42);
        assert_eq!(view.power_save.nodes[0].state, PowerState::Suspended);
        assert_eq!(view.remote_licenses.len(), 1);
        assert_eq!(view.remote_licenses[0].1.quota, 8);

        // Format-6 compatibility: omitting Format-7 tail fields decodes to Default.
        let bytes_v6 = crate::format::reply_as(6, || postcard::to_stdvec(&st))?;
        let restored_v6: State = crate::format::read_as(6, || postcard::from_bytes(&bytes_v6))?;
        assert_eq!(
            restored_v6.ecosystem,
            crate::machine::ecosystem::EcosystemState::default()
        );

        // JobSpec Format-7 round-trip and Format-6 omission compatibility.
        let spec = JobSpec {
            name: "eco-job".to_owned(),
            wckey: Some("proj-alpha".to_owned()),
            burst_buffer: Some("capacity=4G".to_owned()),
            ..JobSpec::default()
        };
        let spec_v7 = postcard::to_stdvec(&spec)?;
        let spec_restored: JobSpec = postcard::from_bytes(&spec_v7)?;
        assert_eq!(spec_restored.wckey.as_deref(), Some("proj-alpha"));
        assert_eq!(spec_restored.burst_buffer.as_deref(), Some("capacity=4G"));

        let spec_v6 = crate::format::reply_as(6, || postcard::to_stdvec(&spec))?;
        let spec_from_v6: JobSpec = crate::format::read_as(6, || postcard::from_bytes(&spec_v6))?;
        assert_eq!(spec_from_v6.wckey, None);
        assert_eq!(spec_from_v6.burst_buffer, None);

        // Directive parser sanity.
        let parsed = parse_bb_directives("#DW jobdw capacity=4G type=scratch\n")?;
        assert_eq!(parsed.len(), 1);
        Ok(())
    }
}
