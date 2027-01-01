//! The controller's state machine: inputs in, events and effects out.
//!
//! The caller feeds inputs to [`Core::handle`], calls [`Core::settle`] once per batch,
//! stores the events and only then carries out the effects. Nothing here waits, reads a
//! clock or talks to anyone.

mod accounting;
mod accrual;
mod artifact;
pub mod burst_buffer;
mod compact;
mod configure;
mod content;
mod credits;
mod deadline;
mod delays;
mod depend;
pub mod ecosystem;
mod federation;
mod group;
mod historical;
mod mail;
mod nodes;
mod pairing;
mod power;
pub mod power_save;
mod preempt;
mod priority;
mod reboot;
mod requests;
mod reserve;
mod resize;
mod runs;
mod scopes;
mod scron;
mod service;
mod soak;
mod submit;
mod sweep;
#[cfg(test)]
mod tests;
pub mod top;
mod trigger;
mod undo;
mod usage;
mod work;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use crate::cluster::{ClusterConfig, NodeConfig, PartitionConfig};
use crate::event::Event;
use crate::ids::{ConnId, JobId, NodeIdx, PartIdx, Run};
use crate::job::{EndCause, Job, JobState, Reason};
use crate::msg::{CtlMsg, GpuReport, JobEvent, NodeHello, NodeMsg, Reply, Request, RunInfo};
use crate::news::{News, What};
use crate::sched::{Explanation, Lookups, SHORTEST, Scheduler, Start};
use crate::spec::{Cred, JobKind};
use crate::state::{Inconsistent, State};
use crate::time::{Span, Time};
use accounting::Accounting;
pub use historical::Historical;
use scopes::{Presence, Yardstick};

/// How long an interactive job may be without its client after the controller restarted.
const ORPHAN_GRACE: Span = Span::from_secs(60);

/// Jobs started in one go before events are handed out.
const START_BATCH: usize = 4096;

type PassObserver<'a> = dyn FnMut(&Core, &[Start], &[JobId], &[Start]) + 'a;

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
    /// This scope was imposed by a token. Its holder cannot share keyed jobs across scopes.
    pub scoped_token: bool,
    /// This submission opts into the bounded search for alternative resources.
    /// Ephemeral, with no effect on identity, authority or job configuration.
    pub detailed: bool,
    /// This one submission was delegated by an unconfined local root.
    /// Used only for partition admission. The job owner pays and runs it.
    pub root_submitter: bool,
    /// Opening time of the scope selected by authenticated confinement.
    /// A retained job from an earlier use of the same name is outside it.
    pub scope_opened: Option<Time>,
    /// The name of the user, if the host knows one. Accounts are by name.
    pub name: Option<Arc<str>>,
}

impl From<Cred> for Caller {
    fn from(cred: Cred) -> Self {
        Self {
            cred,
            guest: false,
            scope: None,
            scoped_token: false,
            detailed: false,
            root_submitter: false,
            scope_opened: None,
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
    /// The controller could not run the gate for this exact attempt.
    PrologFailed(Run),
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
    /// Execute a fired trigger program.
    Trigger(Box<crate::trigger::FiredTrigger>),
    /// Append a closed node or reservation availability span to history.
    NodeHistory(Box<crate::node_history::HistoryEntry>),
}

/// What a batch of inputs led to.
#[derive(Clone, Debug, Default)]
pub struct Output {
    /// Events to store, in order.
    pub events: Vec<Event>,
    /// The public projection captured at each transition by [`Core::with_news`].
    /// Release these changes only after their events are durable.
    pub news: Vec<Arc<News>>,
    /// Effects to carry out afterwards, in order.
    pub effects: Vec<Effect>,
    /// Set if the state machine contradicted itself. The caller must stop without storing
    /// anything from this batch and recover from the log.
    pub fatal: Option<Inconsistent>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Timer {
    /// An opted-in active time threshold.
    Mail(Run),
    /// Wake the controller at a restart or health deadline.
    Reboot,
    /// Retry a clearance probe whose response may have been lost.
    MemoryRelease(NodeIdx, Run),
    /// The last GPU pressure sample may have gone stale.
    Mps(NodeIdx),
    /// The job may no longer be able to finish before its deadline.
    Deadline(JobId),
    /// A pending job may have become eligible.
    Eligible(JobId),
    /// The short exclusion on a migration's old node expires.
    Relocation(Run),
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
    /// A job has waited long enough for few switches.
    Switches,
    /// A cooperative job has not reported progress recently.
    Stall(Run),
    /// A protected attempt is old enough to be considered for preemption.
    Preemption,
    /// A cohort may have missed a stage deadline.
    Soak,
    /// A connected daemon may have stopped reporting health.
    Health(NodeIdx),
    /// Unrefreshed card activity no longer influences placement.
    GpuPressure(NodeIdx),
    /// The node has stopped renewing its placement readings.
    Placement(NodeIdx),
    /// Evaluate due `scrontab` schedule slots.
    Scron,
    /// Fire an armed event trigger.
    Trigger,
    /// Rotate gang-scheduled jobs at the end of a time slice.
    GangSlice,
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
    /// A single outstanding timeout per physical member.
    memory_retry: Option<(Time, Run)>,
    /// Until when it gets nothing new although it is there.
    pub resting_until: Time,
    /// Free memory in MB.
    pub free_mem_mb: u64,
    /// Load average times 100.
    pub load: u32,
    /// What its GPUs are doing, once it has said so.
    pub gpus: Option<Box<GpuReport>>,
    /// Receipt of the current report on this connection.
    gpu_observed: Time,
    /// Latest health sample from this connection.
    pub health: Option<crate::soak::Health>,
    /// Maximum time to wait for a fresh health sample.
    pub health_due: Option<Time>,
    measurements: Option<Box<pairing::Measurements>>,
    placement: Option<(Time, Box<crate::pressure::Sample>)>,
    power_peak: Option<power::Peak>,
    low_clocks: BTreeMap<(Run, u16), (Time, u8)>,
    /// Runs it still has that the controller has given up. It is ending them, and gets no
    /// new work until it has reported them: their processes still hold what they held.
    pub strays: Vec<Run>,
    /// Signals for its runs that could not be passed on while it was away.
    pub owed: Vec<CtlMsg>,
}

/// The controller's state machine.
#[derive(Clone, Debug)]
pub struct Core {
    cfg: ClusterConfig,
    /// Configuration of each node by index; `None` if no longer configured.
    nodes: Vec<Option<Arc<NodeConfig>>>,
    /// Configuration and current state of each partition by index.
    parts: Vec<Option<PartitionConfig>>,
    node_ids: HashMap<String, NodeIdx>,
    /// The switches or block of each node, for the environment of its jobs.
    addresses: BTreeMap<String, (String, String)>,
    st: State,
    /// Unpublished removals must not authorize a physical reconfiguration.
    last_memory_release: u64,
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
    /// At most one client submission can await its first readiness pass.
    unseen: Option<(JobId, u32)>,
    /// Jobs may run somewhere that the log says nothing of. None is started until every node
    /// has said what it runs and has ended what it should not.
    doubt: bool,
    /// In-flight rounds only. On recovery the durable SOAK state starts over.
    soaks: BTreeMap<u64, soak::Cohort>,
    /// Avoid a fleet scan in the ordinary scheduler pass.
    soaking: BTreeSet<NodeIdx>,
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
    /// Derived from retained agent jobs. No entries for ordinary idempotency keys.
    content: content::Index,
    /// What each user cancelled last, for `purr undo` without ids. It is no part of the
    /// state: a controller that starts knows of none.
    cancelled: BTreeMap<u32, Vec<JobId>>,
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
    publish_news: bool,
    out: Output,
}

impl Core {
    /// Starts from a recovered state, or from [`State::default`] for a new cluster.
    pub fn new(cfg: ClusterConfig, st: State, now: Time) -> Self {
        Self::from_state(cfg, st, now, false)
    }

    /// Run an isolated dispatch pass on an already admitted historical queue.
    /// A node's presence is inferred from its last registration and current
    /// administrative state. A recovered owner keeps its actual grant.
    /// No outbound effects or speculative events leave this function.
    ///
    /// # Errors
    /// Reject an inconsistent snapshot or a nonconverging scheduling pass.
    pub fn historical_starts(
        cfg: ClusterConfig,
        st: State,
        now: Time,
    ) -> Result<Vec<Start>, Inconsistent> {
        let mut core = Self::new(cfg, st, now);
        for (i, node) in core.st.nodes.iter().enumerate() {
            if node.hardware.is_some() {
                core.links[i].conn = Some(ConnId(1 + i as u64));
            }
        }
        core.rebuild();
        core.reprioritize();
        if let Some(error) = core.out.fatal {
            return Err(error);
        }
        let mut starts = Vec::new();
        core.sched.refill(usize::MAX);
        for _ in 0..=core.st.jobs.len() + 1 {
            if !core.sched.is_stale() {
                return Ok(starts);
            }
            core.sched
                .run(now, usize::MAX, &mut starts, &mut Vec::new());
        }
        Err(Inconsistent(
            "historical scheduling pass did not converge".into(),
        ))
    }

    /// Like [`Self::new`], also recording the public event stream. A simulator
    /// that does not consume the stream can skip the mapping and allocations.
    pub fn with_news(cfg: ClusterConfig, st: State, now: Time) -> Self {
        Self::from_state(cfg, st, now, true)
    }

    fn from_state(cfg: ClusterConfig, mut st: State, now: Time, publish_news: bool) -> Self {
        st.next_job = st.next_job.max(cfg.params.first_job).max(1);
        let mut core = Self {
            cfg: ClusterConfig::default(),
            nodes: Vec::new(),
            parts: Vec::new(),
            node_ids: HashMap::new(),
            addresses: BTreeMap::new(),
            st,
            sched: Scheduler::default(),
            now,
            started: now,
            timers: BTreeSet::new(),
            links: Vec::new(),
            on_node: Vec::new(),
            unsettled: BTreeMap::new(),
            unseen: None,
            doubt: false,
            soaks: BTreeMap::new(),
            soaking: BTreeSet::new(),
            dependents: HashMap::new(),
            singletons: BTreeSet::new(),
            changed_jobs: Vec::new(),
            watchers: HashMap::new(),
            abandoned: BTreeSet::new(),
            watched: HashMap::new(),
            owners: BTreeMap::new(),
            content: content::Index::default(),
            cancelled: BTreeMap::new(),
            presence: Presence::default(),
            yardstick: Yardstick::default(),
            acct: Accounting::default(),
            announce: Vec::new(),
            prepared: BTreeSet::new(),
            finished: BTreeSet::new(),
            purge_set: false,
            publish_news,
            out: Output::default(),
            last_memory_release: 0,
        };
        core.configure(cfg);
        for job in core.st.jobs.clone().iter() {
            core.content.submit(job.id, &job.spec);
            if let Some(end) = job.end {
                core.finished.insert((end, job.id));
                continue;
            }
            core.track_scope(job.id);
            core.watch_progress(job);
            core.watch_mail(job);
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
        core.arm_scron();
        core.arm_triggers();
        core
    }

    /// The replayable state.
    pub const fn state(&self) -> &State {
        &self.st
    }

    /// Whether every physical release made since recovery is visible at
    /// this durable journal position.
    pub const fn memory_published(&self, position: u64) -> bool {
        self.last_memory_release <= position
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
        if self.has_unseen() || self.sched.is_stale() {
            return Some(self.now);
        }
        self.timers.first().map(|(t, _)| *t)
    }

    /// A decided race and all withdrawals are already in the output. The
    /// controller can start persisting them before computing later starts.
    pub fn decided_race(&self) -> bool {
        self.out.events.iter().any(|event| {
            matches!(
                event,
                Event::ScopeEnded {
                    why: crate::scope::End::Won(_),
                    ..
                }
            )
        })
    }

    /// Takes the events and effects produced so far.
    pub fn take(&mut self) -> Output {
        self.sync_accrual();
        std::mem::take(&mut self.out)
    }

    /// Processes one input.
    pub fn handle(&mut self, now: Time, input: Input) {
        self.look_at_new();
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
            Input::Configured(cfg) => {
                if crate::equipment::compatible(&cfg, &self.st) {
                    self.configure(*cfg);
                } else {
                    self.log("configuration conflicts with outstanding memory grants");
                }
            }
            Input::PrologFailed(run) => self.prolog_failed(run),
            Input::ResetUsage => self.reset_usage(),
        }
    }

    /// Finishes a batch: runs due timers and the scheduler. With a very long queue on very many
    /// nodes the scheduler may not get to the end of it, so that others are not kept waiting:
    /// then [`Self::next_deadline`] is now, and the next call goes on.
    pub fn settle(&mut self, now: Time) {
        self.settle_inner(now, None, None);
    }

    /// Capture winning scheduling passes with a monotonic microsecond clock
    /// supplied by the controller. The clock never influences scheduling.
    pub fn settle_measured(&mut self, now: Time, mut clock: impl FnMut() -> u64) {
        self.settle_inner(now, None, Some(&mut clock));
    }

    /// Persist a controller observation only on its original live attempt.
    pub fn measure(&mut self, run: Run, kind: crate::trace::Kind, at: Time, us: u64, ok: bool) {
        if self.cfg.params.node.trace_phases
            && kind.controller()
            && self
                .st
                .jobs
                .get(run.job)
                .is_some_and(|j| j.run() == run && j.end.is_none())
        {
            let interval = crate::trace::Interval {
                kind,
                rank: None,
                step: None,
                at,
                us,
                ok,
            };
            self.emit(Event::Phase { run, interval });
        }
    }

    /// As `settle`, observing each pass before its starts are recorded. The
    /// arguments are the core, prior reservations for owners waiting for
    /// guests, new grants in order of admission, and jobs ready to launch.
    #[doc(hidden)]
    pub fn settle_observed(
        &mut self,
        now: Time,
        mut observe: impl FnMut(&Self, &[Start], &[JobId], &[Start]),
    ) {
        self.settle_inner(now, Some(&mut observe), None);
    }

    fn settle_inner(
        &mut self,
        now: Time,
        mut observe: Option<&mut PassObserver<'_>>,
        mut clock: Option<&mut dyn FnMut() -> u64>,
    ) {
        self.look_at_new();
        self.tick(now);
        while let Some(&(at, timer)) = self.timers.first() {
            if at > self.now {
                break;
            }
            self.timers.pop_first();
            self.fire(timer);
            self.look_at_new();
        }
        self.clear_up();
        self.advance_reboots();
        self.feed_soaks();
        self.sync_accrual();
        self.advance_gang_and_resume();
        let mut waiting = Vec::new();
        self.sched.refill(LOOKED_AT);
        let scheduled = self.sched.is_stale();
        if scheduled {
            self.say_usage();
        }
        while self.sched.is_stale() && !self.sched.is_tired() && self.out.fatal.is_none() {
            let mut starts = Vec::new();
            let earlier = observe.as_ref().map(|_| {
                self.sched.grant_order = Some(Vec::new());
                self.sched.arrivals()
            });
            let begin = clock.as_mut().map(|read| read());
            self.sched
                .run(self.now, START_BATCH, &mut starts, &mut waiting);
            let elapsed = begin.zip(clock.as_mut()).map(|(from, read)| {
                (
                    now + Span((from / 1000) as i64),
                    read().saturating_sub(from),
                )
            });
            if let (Some(observer), Some(earlier)) = (&mut observe, earlier) {
                let order = self.sched.grant_order.take().unwrap_or_default();
                observer(self, &earlier, &order, &starts);
            }
            let started: Vec<JobId> = starts.into_iter().filter_map(|s| self.start(s)).collect();
            for id in started {
                if let Some((at, us)) = elapsed
                    && let Some(job) = self.job(id)
                {
                    self.measure(job.run(), crate::trace::Kind::Schedule, at, us, true);
                }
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
        if scheduled && !self.sched.is_stale() && self.out.fatal.is_none() && !self.compact() {
            self.consider_preemption();
        }
        self.watch_usage();
        for w in waiting {
            // There may be less in its way in another partition.
            let reason = self.sched.reason(w.job).unwrap_or(w.reason);
            self.set_reason(w.job, reason);
        }
        self.sync_accrual();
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
        if now > self.now && self.acct.age_dirty {
            self.sync_accrual();
        }
        self.now = self.now.max(now);
    }

    fn emit(&mut self, event: Event) {
        if self.out.fatal.is_some() {
            return;
        }
        self.before_mail(&event);
        let dropped = self.st.mail.dropped;
        if let Event::Purged(ids) = &event {
            for id in ids {
                if let Some(job) = self.st.jobs.get(*id) {
                    self.content.forget(*id, &job.spec);
                }
            }
        }
        if let Err(e) = self.st.apply(&event) {
            debug_assert!(false, "{e}: {event:?}");
            self.out.fatal = Some(e);
            return;
        }
        self.after_mail(&event);
        if self.st.mail.dropped != dropped {
            self.log(format!(
                "job mail queue full, {} messages dropped",
                self.st.mail.dropped
            ));
        }
        // A later transition in this very batch may rename, requeue or purge
        // the job. Its identity and timestamp belong to this event alone.
        if self.publish_news
            && let Some((what, at)) = What::of(&event, &self.st)
        {
            self.out.news.push(Arc::new(News {
                position: self.st.applied,
                at: at.unwrap_or(self.now),
                what,
            }));
        }
        match &event {
            Event::Submitted {
                first, tasks, spec, ..
            } => {
                self.content.submit(*first, spec);
                if spec.scope.is_some() {
                    for id in first.0..first.0 + tasks.len().max(1) as u32 {
                        self.track_scope(JobId(id));
                    }
                }
            }
            Event::Started { run, .. }
            | Event::Finished { run, .. }
            | Event::Requeued { run, .. }
            | Event::Undone { run, .. } => self.track_scope(run.job),
            Event::Changed { job, .. } | Event::JobResized { job, .. } => self.track_scope(*job),
            Event::NodeSet { node, status, .. } => {
                if status.admin == crate::cluster::NodeAdmin::Soak {
                    self.soaking.insert(*node);
                } else {
                    self.soaking.remove(node);
                }
            }
            _ => {}
        }
        if self.acct.age_tracking
            && matches!(
                event,
                Event::Submitted { .. }
                    | Event::Started { .. }
                    | Event::Finished { .. }
                    | Event::Changed { .. }
                    | Event::Held { .. }
                    | Event::Requeued { .. }
                    | Event::Undone { .. }
                    | Event::Accounts(_)
            )
        {
            self.acct.age_dirty = true;
        }
        // What running jobs add to usage changes with these.
        self.acct.moved |= matches!(
            event,
            Event::Started { .. }
                | Event::Finished { .. }
                | Event::Requeued { .. }
                | Event::Changed { .. }
                | Event::JobResized { .. }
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
            Timer::Relocation(run) => {
                if self.st.jobs.get(run.job).is_some_and(|j| j.run() == run) {
                    self.refresh(run.job);
                }
            }
            Timer::Deadline(id) => self.expire_deadline(id),
            Timer::Mail(run) => self.check_mail(run),
            Timer::GpuPressure(node) => self.sched.set_pressure(node, Vec::new()),
            Timer::Placement(node) => self.set_placement(node, None),
            Timer::Eligible(id) => {
                // Jobs that became eligible in the meantime are already queued.
                let waits =
                    |j: &Arc<Job>| matches!(j.reason, Reason::BeginTime | Reason::Dependency);
                if self.st.jobs.get(id).is_some_and(waits) {
                    self.refresh(id);
                }
            }
            Timer::Silent(node) => self.silent(node),
            Timer::MemoryRelease(node, run) => {
                let link = &mut self.links[node.idx()];
                if link
                    .memory_retry
                    .is_some_and(|(due, r)| r == run && due <= self.now)
                {
                    link.memory_retry = None;
                    self.check_memory_release(node);
                }
            }
            Timer::Rested(node) => self.update_usable(node),
            Timer::Mps(node) => {
                if let Some(next) = self.sched.expire_mps(node, self.now) {
                    self.timer(next, Timer::Mps(node));
                }
            }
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
            Timer::Switches | Timer::Preemption => self.sched.reconsider(),
            Timer::Soak | Timer::Reboot => {} // Examined before scheduling.
            Timer::Scron => self.fire_scron(),
            Timer::Trigger => self.fire_triggers(),
            Timer::GangSlice => self.advance_gang_and_resume(),
            Timer::Health(node) => self.health_due(node),
            Timer::Stall(run) => self.check_stall(run),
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
            let was_eligible = self.acct.age_tracking && job.age_eligible();
            job.reason = reason;
            if self.acct.age_tracking && was_eligible != job.age_eligible() {
                self.acct.age_dirty = true;
            }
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
