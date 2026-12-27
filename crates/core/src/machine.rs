//! The controller's state machine: inputs in, events and effects out.
//!
//! The caller feeds inputs to [`Core::handle`], calls [`Core::settle`] once per batch,
//! stores the events and only then carries out the effects. Nothing here waits, reads a
//! clock or talks to anyone.

mod accounting;
mod configure;
mod depend;
mod nodes;
mod priority;
mod requests;
mod reserve;
mod runs;
mod scopes;
mod submit;
#[cfg(test)]
mod tests;
mod usage;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use crate::cluster::{ClusterConfig, NodeConfig, PartitionConfig};
use crate::event::Event;
use crate::ids::{ConnId, JobId, NodeIdx, PartIdx, Run};
use crate::job::{EndCause, Job, JobState, Reason};
use crate::msg::{CtlMsg, GpuReport, JobEvent, NodeHello, NodeMsg, Reply, Request, RunInfo};
use crate::sched::{Explanation, Lookups, SHORTEST, Scheduler};
use crate::spec::{Cred, JobKind};
use crate::state::{Inconsistent, State};
use crate::time::{Span, Time};
use accounting::Accounting;
use scopes::{Presence, Yardstick};

/// How long an interactive job may be without its client after the controller restarted.
const ORPHAN_GRACE: Span = Span::from_secs(60);

/// Jobs started in one go before events are handed out.
const START_BATCH: usize = 4096;

/// How much the scheduler looks at before requests get their turn: some tens of milliseconds.
/// See [`Scheduler::refill`].
const LOOKED_AT: usize = 1 << 20;

/// Who makes a request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Caller {
    /// The user.
    pub cred: Cred,
    /// Another cluster vouches for the user. A guest is never an operator, not even if the
    /// user of that name is one here.
    pub guest: bool,
    /// The scope that the caller is confined to, with the rights of an ordinary user.
    pub scope: Option<String>,
    /// The name of the user, if the host knows one. Accounts are by name.
    pub name: Option<Arc<str>>,
}

impl From<Cred> for Caller {
    fn from(cred: Cred) -> Self {
        Self {
            cred,
            guest: false,
            scope: None,
            name: None,
        }
    }
}

/// Something that happened outside the controller.
#[derive(Clone, Debug)]
pub enum Input {
    /// A client sent a request.
    Request {
        /// Its connection.
        conn: ConnId,
        /// Who it is.
        caller: Caller,
        /// What it wants.
        request: Request,
    },
    /// Somebody of this user is in a scope for as long as their connection is open. Whether they
    /// may has been checked with [`Core::may_enter`].
    Entered {
        /// The connection.
        conn: ConnId,
        /// The user.
        uid: u32,
        /// The path of the scope.
        path: String,
        /// The job that they are, or run in. A job does not keep alive what it belongs to.
        job: Option<JobId>,
    },
    /// A client connection closed.
    Closed(ConnId),
    /// A node daemon introduced itself.
    Hello {
        /// Its connection.
        conn: ConnId,
        /// What it said.
        hello: Box<NodeHello>,
    },
    /// A registered node sent a message.
    Node {
        /// Its connection.
        conn: ConnId,
        /// The node.
        node: NodeIdx,
        /// The message.
        msg: NodeMsg,
    },
    /// The connection of a registered node closed.
    NodeLost {
        /// The connection.
        conn: ConnId,
        /// The node.
        node: NodeIdx,
    },
    /// The daemon of the node with this name was turned away because it runs another version.
    /// It gets no work, but its jobs are alive and must not be given up.
    Outdated(String),
    /// The configuration was read again.
    Configured(Box<ClusterConfig>),
    /// `PriorityUsageResetPeriod` has come: all usage starts anew. Whoever knows the local
    /// calendar says so.
    ResetUsage,
}

/// Something to be done outside the controller, once the events are stored.
#[derive(Clone, Debug, PartialEq)]
pub enum Effect {
    /// Answer a client.
    Reply(ConnId, Reply),
    /// Treat a connection as the link to a node from now on. An older link to the same node
    /// is obsolete and should be closed.
    Accept(ConnId, NodeIdx),
    /// Turn a node daemon away.
    Refuse(ConnId, String),
    /// Send a message to a node.
    ToNode(NodeIdx, CtlMsg),
    /// Send a launch order. The caller adds the script and the environment.
    Launch {
        /// The node.
        node: NodeIdx,
        /// Its position in the job.
        rank: u32,
        /// The run.
        info: Arc<RunInfo>,
    },
    /// Store the record of an attempt that is over.
    History(Box<Job>),
    /// Run `PrologSlurmctld`.
    Prolog(Box<Job>),
    /// Run `EpilogSlurmctld`.
    Epilog(Box<Job>),
    /// Tell the administrator.
    Log(String),
}

/// What a batch of inputs led to.
#[derive(Debug, Default)]
pub struct Output {
    /// Events to store, in order.
    pub events: Vec<Event>,
    /// Effects to carry out afterwards, in order.
    pub effects: Vec<Effect>,
    /// Set if the state machine contradicted itself. The caller must stop without storing
    /// anything from this batch and recover from the log.
    pub fatal: Option<Inconsistent>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Timer {
    /// A pending job may have become eligible.
    Eligible(JobId),
    /// A node may have been silent for too long.
    Silent(NodeIdx),
    /// An interactive job may still be without a client.
    Orphan(JobId),
    /// Finished jobs may be old enough to drop.
    Purge,
    /// Priorities that depend on time are due.
    Priorities,
    /// A scope may have to end, or be forgotten.
    Scopes,
    /// A reservation begins or ends.
    Reservations,
    /// A node has rested, or it is no longer expected back any moment.
    Rested(NodeIdx),
    /// Usage has decayed enough for a job to start, or has reached a limit.
    Usage,
}

/// The connection to a node and what it last said.
#[derive(Clone, Debug, Default)]
pub struct Link {
    /// The connection, if the node is there.
    pub conn: Option<ConnId>,
    /// The last one it had. They are numbered in the order in which they began.
    pub latest: Option<ConnId>,
    /// Since when there is none.
    pub silent_since: Time,
    /// Until when it is expected back any moment.
    pub expected_until: Time,
    /// Until when it gets nothing new although it is there.
    pub resting_until: Time,
    /// Free memory in MB.
    pub free_mem_mb: u64,
    /// Load average times 100.
    pub load: u32,
    /// What its GPUs are doing, once it has said so.
    pub gpus: Option<Box<GpuReport>>,
    /// Runs it still has that the controller has given up. It is ending them, and gets no
    /// new work until it has reported them: their processes still hold what they held.
    pub strays: Vec<Run>,
    /// Signals for its runs that could not be passed on while it was away.
    pub owed: Vec<CtlMsg>,
}

/// The controller's state machine.
#[derive(Debug)]
pub struct Core {
    cfg: ClusterConfig,
    /// Configuration of each node by index; `None` if no longer configured.
    nodes: Vec<Option<Arc<NodeConfig>>>,
    /// Configuration and current state of each partition by index.
    parts: Vec<Option<PartitionConfig>>,
    node_ids: HashMap<String, NodeIdx>,
    st: State,
    sched: Scheduler,
    now: Time,
    started: Time,
    timers: BTreeSet<(Time, Timer)>,
    links: Vec<Link>,
    /// Jobs that hold resources on each node.
    on_node: Vec<BTreeSet<JobId>>,
    /// Nodes whose jobs hold something that the present configuration does not have, or not
    /// in the same place, and since when. They get no new jobs until that is over.
    unsettled: BTreeMap<NodeIdx, Time>,
    /// Jobs waiting for a job or array to change.
    dependents: HashMap<JobId, BTreeSet<JobId>>,
    /// Pending jobs with a `singleton` dependency.
    singletons: BTreeSet<JobId>,
    /// Jobs that started or finished, while the jobs that wait for them are looked at.
    changed_jobs: Vec<Arc<Job>>,
    /// Connections that want to hear about a job.
    watchers: HashMap<JobId, Vec<ConnId>>,
    /// Jobs that the last client left while they were ending. A new controller does not
    /// know of them, but it waits for their clients anew.
    abandoned: BTreeSet<JobId>,
    /// Jobs each connection watches.
    watched: HashMap<ConnId, Vec<JobId>>,
    /// The client of each interactive job.
    owners: BTreeMap<JobId, ConnId>,
    /// Who is in which scope.
    presence: Presence,
    /// Tells what a request takes.
    yardstick: Yardstick,
    /// What is kept about accounts.
    acct: Accounting,

    /// Interactive jobs of this batch whose client has not heard whether they started.
    announce: Vec<JobId>,
    /// Runs whose `PrologSlurmctld` has been started by this controller, or must have been
    /// done before, since a node has them.
    prepared: BTreeSet<Run>,
    /// Finished jobs by the time they finished.
    finished: BTreeSet<(Time, JobId)>,
    /// A purge timer is set.
    purge_set: bool,
    out: Output,
}

impl Core {
    /// Starts from a recovered state, or from [`State::default`] for a new cluster.
    pub fn new(cfg: ClusterConfig, mut st: State, now: Time) -> Self {
        st.next_job = st.next_job.max(cfg.params.first_job).max(1);
        let mut core = Self {
            cfg: ClusterConfig::default(),
            nodes: Vec::new(),
            parts: Vec::new(),
            node_ids: HashMap::new(),
            st,
            sched: Scheduler::default(),
            now,
            started: now,
            timers: BTreeSet::new(),
            links: Vec::new(),
            on_node: Vec::new(),
            unsettled: BTreeMap::new(),
            dependents: HashMap::new(),
            singletons: BTreeSet::new(),
            changed_jobs: Vec::new(),
            watchers: HashMap::new(),
            abandoned: BTreeSet::new(),
            watched: HashMap::new(),
            owners: BTreeMap::new(),
            presence: Presence::default(),
            yardstick: Yardstick::default(),
            acct: Accounting::default(),
            announce: Vec::new(),
            prepared: BTreeSet::new(),
            finished: BTreeSet::new(),
            purge_set: false,
            out: Output::default(),
        };
        core.configure(cfg);
        for job in core.st.jobs.clone().iter() {
            if let Some(end) = job.end {
                core.finished.insert((end, job.id));
                continue;
            }
            core.track_scope(job.id);
            let kind = job.spec.kind;
            if job.spec.tied
                || kind.is_interactive() && !(kind == JobKind::Run && job.holds_resources())
            {
                // The nodes of a running `srun` watch its client themselves. For all others
                // the client has to come back.
                core.timer(now + ORPHAN_GRACE, Timer::Orphan(job.id));
            }
        }

        core.look_after_scopes(now);
        // Some may have been over before this controller started.
        core.timer(now, Timer::Reservations);
        for i in 0..core.nodes.len() {
            // A node that does not come back is treated like one that fell silent.
            if core.nodes[i].is_some() || !core.on_node[i].is_empty() {
                core.miss(NodeIdx(i as u32));
            }
        }
        core.schedule_purge();
        core
    }

    /// The replayable state.
    pub const fn state(&self) -> &State {
        &self.st
    }

    /// The configuration in use.
    pub const fn config(&self) -> &ClusterConfig {
        &self.cfg
    }

    /// Configuration of a node, if it is still configured.
    pub fn node_config(&self, node: NodeIdx) -> Option<&Arc<NodeConfig>> {
        self.nodes.get(node.idx())?.as_ref()
    }

    /// Configuration of a partition with its current state, if it is still configured.
    pub fn part_config(&self, part: PartIdx) -> Option<&PartitionConfig> {
        self.parts.get(part.idx())?.as_ref()
    }

    /// The link to a node.
    pub fn link(&self, node: NodeIdx) -> Option<&Link> {
        self.links.get(node.idx())
    }

    /// Jobs that hold resources on a node.
    pub fn jobs_on(&self, node: NodeIdx) -> impl Iterator<Item = JobId> + '_ {
        self.on_node.get(node.idx()).into_iter().flatten().copied()
    }

    /// The scheduler, for its counters and plans.
    pub const fn scheduler(&self) -> &Scheduler {
        &self.sched
    }

    /// Why a job waits, for each partition it could run in. Empty if it is not in the queue;
    /// then the reason in its record is all there is to say.
    pub fn explain(&self, id: JobId, now: Time) -> Vec<Explanation> {
        let Some(job) = self.st.jobs.get(id) else {
            return Vec::new();
        };
        let (gres, node) = (
            |n: &str| self.st.gres(n),
            |n: &str| self.node_ids.get(n).copied(),
        );
        let one_client = job.spec.kind == JobKind::Run;
        let lookups: Lookups<'_> = (&gres, &node);
        let now = now.max(self.now);
        (self.sched).explain(id, &job.spec.res, job.limit, one_client, lookups, now)
    }

    /// When this controller started.
    pub const fn started(&self) -> Time {
        self.started
    }

    /// When [`Self::settle`] must be called next even if nothing happens.
    pub fn next_deadline(&self) -> Option<Time> {
        if self.sched.is_stale() {
            return Some(self.now);
        }
        self.timers.first().map(|(t, _)| *t)
    }

    /// Takes the events and effects produced so far.
    pub fn take(&mut self) -> Output {
        std::mem::take(&mut self.out)
    }

    /// Processes one input.
    pub fn handle(&mut self, now: Time, input: Input) {
        self.tick(now);
        match input {
            Input::Request {
                conn,
                caller,
                request,
            } => self.request(conn, &caller, request),
            Input::Entered {
                conn,
                uid,
                path,
                job,
            } => self.enter(conn, uid, path, job),
            Input::Closed(conn) => self.closed(conn),
            Input::Hello { conn, hello } => self.hello(conn, *hello),
            // Messages of a replaced link are ignored: the new link has said it all.
            Input::Node { conn, node, msg } => {
                if self.is_link(conn, node) {
                    self.node_msg(node, msg);
                }
            }
            Input::NodeLost { conn, node } => {
                if self.is_link(conn, node) {
                    self.miss(node);
                }
            }
            Input::Outdated(name) => {
                if let Some(node) = self.node_ids.get(&name).copied()
                    && self.links[node.idx()].conn.is_none()
                {
                    // As if it had just fallen silent. It will knock again before that matters.
                    self.fell_silent(node);
                }
            }
            Input::Configured(cfg) => self.configure(*cfg),
            Input::ResetUsage => self.reset_usage(),
        }
    }

    /// Finishes a batch: runs due timers and the scheduler. With a very long queue on very many
    /// nodes the scheduler may not get to the end of it, so that others are not kept waiting:
    /// then [`Self::next_deadline`] is now, and the next call goes on.
    pub fn settle(&mut self, now: Time) {
        self.tick(now);
        while let Some(&(at, timer)) = self.timers.first() {
            if at > self.now {
                break;
            }
            self.timers.pop_first();
            self.fire(timer);
        }
        let mut waiting = Vec::new();
        self.sched.refill(LOOKED_AT);
        if self.sched.is_stale() {
            self.say_usage();
        }
        while self.sched.is_stale() && !self.sched.is_tired() && self.out.fatal.is_none() {
            let mut starts = Vec::new();
            self.sched
                .run(self.now, START_BATCH, &mut starts, &mut waiting);
            let started: Vec<JobId> = starts.into_iter().filter_map(|s| self.start(s)).collect();
            for id in started {
                self.launch(id);
            }
            for guest in self.sched.take_evicted() {
                if let Some(job) = self.job(guest) {
                    self.end(&job, EndCause::Yield);
                }
            }
            for owner in self.sched.take_late() {
                self.refresh(owner);
            }
        }
        self.watch_usage();
        for w in waiting {
            // There may be less in its way in another partition.
            let reason = self.sched.reason(w.job).unwrap_or(w.reason);
            self.set_reason(w.job, reason);
        }
        for id in std::mem::take(&mut self.announce) {
            if let Some(job) = self.st.jobs.get(id)
                && job.state == JobState::Pending
            {
                let event = JobEvent::Waiting(job.reason);
                self.notify(id, &event);
            }
        }
    }

    // --- helpers --------------------------------------------------------------------

    /// Time never runs backwards in here, whatever the system clock does.
    fn tick(&mut self, now: Time) {
        self.now = self.now.max(now);
    }

    fn emit(&mut self, event: Event) {
        if self.out.fatal.is_some() {
            return;
        }
        if let Err(e) = self.st.apply(&event) {
            debug_assert!(false, "{e}: {event:?}");
            self.out.fatal = Some(e);
            return;
        }
        match &event {
            Event::Submitted { first, tasks, .. } => {
                for id in first.0..first.0 + tasks.len().max(1) as u32 {
                    self.track_scope(JobId(id));
                }
            }
            Event::Started { run, .. }
            | Event::Finished { run, .. }
            | Event::Requeued { run, .. } => self.track_scope(run.job),
            Event::Changed { job, .. } => self.track_scope(*job),
            _ => {}
        }
        // What running jobs add to usage changes with these.
        self.acct.moved |= matches!(
            event,
            Event::Started { .. }
                | Event::Finished { .. }
                | Event::Requeued { .. }
                | Event::Changed { .. }
                | Event::Suspended { .. }
                | Event::Resumed { .. }
                | Event::Accounts(_)
        );
        self.out.events.push(event);
    }

    fn effect(&mut self, effect: Effect) {
        self.out.effects.push(effect);
    }

    fn log(&mut self, text: impl Into<String>) {
        self.effect(Effect::Log(text.into()));
    }

    fn timer(&mut self, at: Time, timer: Timer) {
        if !at.is_far() {
            self.timers.insert((at, timer));
        }
    }

    fn fire(&mut self, timer: Timer) {
        match timer {
            Timer::Eligible(id) => {
                // Jobs that became eligible in the meantime are already queued.
                let waits =
                    |j: &Arc<Job>| matches!(j.reason, Reason::BeginTime | Reason::Dependency);
                if self.st.jobs.get(id).is_some_and(waits) {
                    self.refresh(id);
                }
            }
            Timer::Silent(node) => self.silent(node),
            Timer::Rested(node) => self.update_usable(node),
            Timer::Orphan(id) => {
                // One that has been queued again after it ended is tied to nobody.
                let depends = |j: &Arc<Job>| j.spec.tied || j.spec.kind.is_interactive();
                let left = !self.owners.contains_key(&id) && !self.watchers.contains_key(&id);
                if left && self.st.jobs.get(id).is_some_and(depends) {
                    self.abandon(id);
                }
            }
            Timer::Scopes => self.attend_scopes(),
            Timer::Reservations => self.turn_reservations(),
            Timer::Usage => self.usage_due(),
            Timer::Purge => self.purge(),
            Timer::Priorities => {
                self.reprioritize();
                self.arm_priorities();
            }
        }
    }

    fn notify(&mut self, job: JobId, event: &JobEvent) {
        for conn in self.watchers.get(&job).cloned().unwrap_or_default() {
            self.effect(Effect::Reply(conn, Reply::Event(event.clone())));
        }
    }

    fn watch(&mut self, conn: ConnId, job: JobId) {
        self.abandoned.remove(&job);
        let list = self.watchers.entry(job).or_default();
        if !list.contains(&conn) {
            list.push(conn);
            self.watched.entry(conn).or_default().push(job);
        }
    }

    /// Why a job waits is derived, so it is not an event. Looks before writing, to leave
    /// snapshots shared.
    fn set_reason(&mut self, id: JobId, reason: Reason) {
        if let Some(job) = self.st.jobs.get(id)
            && job.state == JobState::Pending
            && job.reason != reason
            && let Some(job) = self.st.jobs.get_mut(id)
        {
            job.reason = reason;
        }
    }

    fn job(&self, id: JobId) -> Option<Arc<Job>> {
        self.st.jobs.get(id).cloned()
    }

    // --- clients that go away -------------------------------------------------------

    fn closed(&mut self, conn: ConnId) {
        self.leave(conn);
        for id in self.watched.remove(&conn).unwrap_or_default() {
            if let Some(list) = self.watchers.get_mut(&id) {
                list.retain(|c| *c != conn);
                if list.is_empty() {
                    self.watchers.remove(&id);
                    if self.st.jobs.get(id).is_some_and(|j| j.spec.tied) {
                        self.abandon(id);
                    }
                }
            }
            if self.owners.get(&id) == Some(&conn) {
                self.owners.remove(&id);
                self.abandon(id);
            }
        }
    }
}
