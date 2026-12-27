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
    ArrayTask, EndCause, Ending, Exit, Hold, Job, JobState, Machine, NodeEnd, Reason, Usage,
};
use crate::keys::Keys;
use crate::msg::{Hardware, JobChange, NodeStatus, Report};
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
    pub fn node(&self, name: &str) -> Option<NodeIdx> {
        position(&self.node_names, name).map(|i| NodeIdx(i as u32))
    }

    /// Index of a partition name.
    pub fn part(&self, name: &str) -> Option<PartIdx> {
        position(&self.part_names, name).map(|i| PartIdx(i as u16))
    }

    /// Index of a generic resource name.
    pub fn gres(&self, name: &str) -> Option<GresIdx> {
        position(&self.gres_names, name).map(|i| GresIdx(i as u8))
    }

    /// Final state of a job, if it is over and still remembered.
    pub fn outcome(&self, job: JobId) -> Option<Outcome> {
        self.outcomes.get(&job).copied()
    }

    /// Ids of the tasks of an array, whether they still exist or not.
    pub fn array_ids(&self, base: JobId) -> Option<std::ops::Range<u32>> {
        self.arrays.get(&base).map(|a| base.0..base.0 + a.count)
    }

    /// Id of the task with a given index in an array, whether it still exists or not.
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
                job.state = JobState::Running;
                job.reason = Reason::None;
                job.note = None;
                job.parts = vec![*part];
                job.active = BitSet::first(alloc.nodes.len());
                job.alloc = Some(Arc::clone(alloc));
                job.tail = None;
                job.machines = machines;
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
            Event::NodeDone { rank, report, .. } => return self.node_done(*rank, report),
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
                job.state = *state;
                job.exit = *exit;
                job.reason = *reason;
                job.ending = None;
                if let Some(since) = job.suspended.take() {
                    job.suspended_for = job.suspended_for + (*at - since);
                }
                job.start = job.start.or(Some(*at));
                job.end = Some(*at);
                job.cancelled_by = job.cancelled_by.or(*by);
                let outcome = Outcome {
                    state: *state,
                    exit: *exit,
                };
                let job = Job::clone(job);
                self.scopes.note(&job);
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
                job.state = JobState::Pending;
                job.attempt += 1;
                job.ending = None;
                job.reason = *reason;
                job.hold = hold.or(job.hold);
                job.launch_failures = *launch_failures;
                job.limit = job.uncut.take().unwrap_or(job.limit);
                if job.end.is_some() && job.spec.tied {
                    // Whoever waited for it has had an answer. Now it runs for its own sake.
                    Arc::make_mut(&mut job.spec).tied = false;
                }
                job.alloc = None;
                job.start = None;
                job.end = None;
                job.submit = *at;
                job.eligible = *at;
                job.exit = Exit::default();
                job.cancelled_by = None;
                job.suspended = None;
                self.outcomes.remove(&run.job);
            }
            Event::Held { job, hold } => {
                let job = self.job(*job)?;
                job.hold = *hold;
                job.reason = match hold {
                    Some(Hold::User) => Reason::JobHeldUser,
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
            Event::Suspended { job, at } => {
                let job = self.job(*job)?;
                job.state = JobState::Suspended;
                job.suspended = Some(*at);
            }
            Event::Resumed { job, at } => {
                let job = self.job(*job)?;
                job.state = JobState::Running;
                if let Some(since) = job.suspended.take() {
                    job.suspended_for = job.suspended_for + (*at - since);
                }
            }
            Event::Purged(jobs) => {
                for id in jobs {
                    if self.jobs.remove(*id).is_none() {
                        return wrong(format!("purged job {id} does not exist"));
                    }
                }
            }
            Event::NodeSet { node, status } => match self.nodes.get_mut(node.idx()) {
                Some(n) => n.status = status.clone(),
                None => return wrong(format!("node {node} does not exist")),
            },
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
                Some(p) => *p = Some(*state),
                None => return wrong(format!("partition {part} does not exist")),
            },
            Event::Accounts(change) => {
                if let Err(why) = Arc::make_mut(&mut self.accounts).apply(change) {
                    return wrong(why);
                }
                Arc::make_mut(&mut self.usage).apply(&self.accounts, change);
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
        if let Some(key) = &spec.key {
            self.keys.insert(spec.cred.uid, first, key.clone(), at);
        }
        let hold = spec.hold.then_some(Hold::User);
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
            let gaps: Vec<u32> = tasks.windows(2).map(|w| w[1] - w[0]).collect();
            let regular = gaps.windows(2).all(|w| w[0] == w[1]);
            self.arrays.insert(
                first,
                ArrayMeta {
                    count,
                    min: tasks[0],
                    max: tasks[tasks.len() - 1],
                    step: gaps.first().copied().filter(|_| regular).unwrap_or(1),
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
        if job.node_end == NodeEnd::Ended && !too_late {
            job.node_end = end;
        }
        if job.note.is_none() {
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
            ending.cause = EndCause::Done;
            if matches!(job.node_end, NodeEnd::Yielded | NodeEnd::ClientGone) {
                job.node_end = report.end;
            }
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
            JobChange::Dependency(d) => Arc::make_mut(spec).dependency.clone_from(d),
            JobChange::Partitions(p) => Arc::make_mut(spec).partitions.clone_from(p),
            JobChange::Requeue(r) => Arc::make_mut(spec).requeue = Some(*r),
            JobChange::Reservation(r) => Arc::make_mut(spec).res.reservation.clone_from(r),
            JobChange::Account { name, assoc } => {
                let spec = Arc::make_mut(spec);
                (spec.account, spec.assoc) = (Some(name.clone()), *assoc);
            }
            JobChange::Qos(name) => Arc::make_mut(spec).qos = Some(name.clone()),
            JobChange::Throttle(_) => {}
        }
        Ok(())
    }
}

/// Adds a node's part of a step to what other nodes reported about it.
fn merge_step(steps: &mut Vec<crate::job::Step>, step: &crate::job::Step) {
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
