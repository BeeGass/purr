//! Threads that answer large questions from snapshots. Users take
//! turns, so that one who asks much waits behind their own
//! questions, and nobody else waits behind them.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering, fence};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use purr_core::ids::JobId;
use purr_core::job::JobState;
use purr_core::machine::Core;
use purr_core::msg::{ApiError, ErrorCode, Reply};
use purr_core::queue_view::{QueueFilter, QueueView};
use purr_core::state::{JobTable, State};
use purr_core::time::Time;
use purr_core::view::accounting::ReportFilter;
use purr_core::view::{Answer, HistoryFilter, JobFilter};
use purr_net::poll::Waker;
use purr_net::{MAX_FRAME, ServerMsg};
use purr_store::{Bundles, History, NodeHistory};

use crate::query::{self, Context};
use crate::queue_query;
use crate::report::{self, Snapshot};
use crate::sight::Viewer;

/// Two, so that a long search of the history does not hold up a listing of the queue.
const THREADS: usize = 2;

/// Maximum distinct in-flight brief lookups tracked for coalescing.
const MAX_INFLIGHT: usize = 64;

/// Monotonic batch identifier so coalescing never relies on heap addresses.
static NEXT_BATCH_ID: AtomicU64 = AtomicU64::new(1);

/// Maximum cached serialized frame size shared directly across connections.
pub(crate) const MAX_CACHED_FRAME: usize = 4 << 20;

/// Why an answer that no frame can hold is not given.
pub(crate) const TOO_MUCH: &str = "too many jobs to answer at once; ask for fewer";

pub(crate) enum Question {
    Jobs(JobFilter, Option<Range<u32>>),
    Queue(QueueFilter, Option<Range<u32>>),
    Cluster(Arc<purr_core::view::ClusterView>),
    Export(
        Arc<purr_conf::ConfigSource>,
        Arc<purr_core::view::ClusterView>,
    ),
    Stats(Box<purr_core::view::StatsView>),
    History(HistoryFilter, History),
    Report(ReportFilter, History, NodeHistory, Box<Snapshot>),
    /// The script and environment of a job that has left memory.
    Bundle(JobId, History, Bundles),
}

impl Question {
    /// Capture only the bounds from the same turn as the job snapshot.
    /// Array indices can be sparse, but their assigned job IDs are consecutive.
    /// Never infer a single job from missing or evicted array metadata.
    pub(crate) fn jobs(state: &State, filter: JobFilter) -> Self {
        let ids = match filter.jobs.as_slice() {
            [sel] => state
                .array_ids(sel.job)
                .filter(|ids| ids.len() <= state.jobs.len().max(64)),
            _ => None,
        };
        Self::Jobs(filter, ids)
    }

    pub(crate) fn queue(state: &State, filter: QueueFilter) -> Self {
        let ids = match filter.jobs.as_slice() {
            [sel] => state
                .array_ids(sel.job)
                .filter(|ids| ids.len() <= state.jobs.len().max(64)),
            _ => None,
        };
        Self::Queue(filter, ids)
    }
}

const fn is_queue_cacheable(viewer: &Viewer, filter: &QueueFilter) -> bool {
    !viewer.guest && viewer.is_unconfined() && !viewer.tenant_only && filter.is_unfiltered()
}

struct CachedQueueListing {
    viewer: Viewer,
    filter: QueueFilter,
    frame: Arc<[u8]>,
    cached_at: Time,
    time_independent: bool,
}

impl CachedQueueListing {
    fn allows(&self, now: Time) -> bool {
        self.cached_at == now || (self.time_independent && self.cached_at.secs() == now.secs())
    }
}

struct CachedListing {
    viewer: Viewer,
    filter: JobFilter,
    frame: Arc<[u8]>,
    cached_at: Time,
    time_independent: bool,
}

impl CachedListing {
    fn allows(&self, now: Time) -> bool {
        self.cached_at == now || (self.time_independent && self.cached_at.secs() == now.secs())
    }
}

/// Share a frame without waiting for another reader. Reuse across turns
/// requires the exact same rows, layout and event position, with no transient
/// reservation, absent-node or planned-start projections. Time-independent
/// brief pending/held listings remain reusable across millisecond clock ticks
/// within the same second.
pub(crate) struct ReadBatch {
    id: u64,
    pub(crate) context: Context,
    pub(crate) jobs: JobTable,
    applied: u64,
    listed: OnceLock<CachedListing>,
    queued: OnceLock<CachedQueueListing>,
}

impl ReadBatch {
    pub(crate) fn new(context: Context, jobs: JobTable, applied: u64) -> Self {
        Self {
            id: NEXT_BATCH_ID.fetch_add(1, Ordering::Relaxed),
            context,
            jobs,
            applied,
            listed: OnceLock::new(),
            queued: OnceLock::new(),
        }
    }

    pub(crate) fn reusable(&self, core: &Core, layout: &query::Layout, now: Time) -> bool {
        let cx = &self.context;
        let sched = core.scheduler();
        let clock_ok = self.listed.get().is_none_or(|cached| cached.allows(now))
            && self.queued.get().is_none_or(|cached| cached.allows(now));
        clock_ok
            && self.applied == core.state().applied
            && self.jobs.same_snapshot(&core.state().jobs)
            && Arc::ptr_eq(&cx.layout.threads, &layout.threads)
            && cx.planned == sched.planned()
            && cx.nodes.empty()
            && sched.out_of_service().is_empty()
            && sched.reservations().is_empty()
    }

    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "kept for byte-slice unit tests alongside lookup_shared"
        )
    )]
    #[must_use]
    pub(crate) fn lookup(&self, viewer: &Viewer, filter: &JobFilter, now: Time) -> Option<&[u8]> {
        self.lookup_entry(viewer, filter, now)
            .map(|entry| entry.frame.as_ref())
    }

    #[must_use]
    pub(crate) fn lookup_shared(
        &self,
        viewer: &Viewer,
        filter: &JobFilter,
        now: Time,
    ) -> Option<Arc<[u8]>> {
        self.lookup_entry(viewer, filter, now)
            .map(|entry| Arc::clone(&entry.frame))
    }

    #[must_use]
    pub(crate) fn lookup_queue_shared(
        &self,
        viewer: &Viewer,
        filter: &QueueFilter,
        now: Time,
    ) -> Option<Arc<[u8]>> {
        self.lookup_queue_entry(viewer, filter, now)
            .map(|entry| Arc::clone(&entry.frame))
    }

    fn lookup_queue_entry(
        &self,
        viewer: &Viewer,
        filter: &QueueFilter,
        now: Time,
    ) -> Option<&CachedQueueListing> {
        if !is_queue_cacheable(viewer, filter) {
            return None;
        }
        let entry = self.queued.get()?;
        (entry.viewer == *viewer && entry.filter == *filter && entry.allows(now)).then_some(entry)
    }

    fn lookup_entry(
        &self,
        viewer: &Viewer,
        filter: &JobFilter,
        now: Time,
    ) -> Option<&CachedListing> {
        let entry = self.listed.get()?;
        (entry.viewer == *viewer && entry.filter == *filter && entry.allows(now)).then_some(entry)
    }
}

pub(crate) struct Work {
    pub(crate) conn: u64,
    /// Whose turn it takes.
    pub(crate) user: u32,
    /// The commit that must be durable before the answer may be given.
    pub(crate) ticket: u64,
    /// Clock instant captured when the question was admitted.
    pub(crate) now: Time,
    pub(crate) snapshot: Arc<ReadBatch>,
    pub(crate) question: Question,
    pub(crate) viewer: Viewer,
}

pub(crate) struct Answered {
    pub(crate) conn: u64,
    pub(crate) ticket: u64,
    /// The answer, encoded as a frame.
    pub(crate) frame: Vec<u8>,
    pub(crate) kind: &'static str,
    pub(crate) took: Duration,
    /// Why the question could not be answered, for the log.
    pub(crate) failure: Option<String>,
}

/// What waits to be done, by user.
struct Line<T> {
    /// Users who wait, the one whose turn is next first.
    waiting: VecDeque<(u32, VecDeque<u64>)>,
    /// A held connection can have only one reader request. Removing its
    /// payload releases the snapshot without scanning other connections.
    queued: HashMap<u64, T>,
    stale: usize,
    /// How much of each user's is being done.
    busy: HashMap<u32, usize>,
    closed: bool,
}

impl<T> Default for Line<T> {
    fn default() -> Self {
        Self {
            waiting: VecDeque::new(),
            queued: HashMap::new(),
            stale: 0,
            busy: HashMap::new(),
            closed: false,
        }
    }
}

impl<T> Line<T> {
    fn push(&mut self, user: u32, conn: u64, work: T) {
        let previous = self.queued.insert(conn, work);
        debug_assert!(previous.is_none());
        match self.waiting.iter_mut().find(|(u, _)| *u == user) {
            Some((_, theirs)) => theirs.push_back(conn),
            None => self.waiting.push_back((user, VecDeque::from([conn]))),
        }
    }

    fn cancel(&mut self, conn: u64) -> Option<T> {
        let work = self.queued.remove(&conn)?;
        // Connection numbers never return after disconnection. Bound the
        // lightweight skipped IDs even if both workers are occupied.
        self.stale += 1;
        if self.stale > self.queued.len().max(64) {
            self.waiting.retain_mut(|(_, ids)| {
                ids.retain(|id| self.queued.contains_key(id));
                !ids.is_empty()
            });
            self.stale = 0;
        }
        Some(work)
    }

    /// The next thing to do, and whose it is: of the first user in line who has nothing being
    /// done, or else of the first in line. That user goes to the end of the line.
    fn pop(&mut self) -> Option<(u32, T)> {
        while !self.closed {
            let idle = self
                .waiting
                .iter()
                .position(|(user, _)| !self.busy.contains_key(user));
            let (user, mut theirs) = self.waiting.remove(idle.unwrap_or(0))?;
            while let Some(conn) = theirs.pop_front() {
                if let Some(work) = self.queued.remove(&conn) {
                    if !theirs.is_empty() {
                        self.waiting.push_back((user, theirs));
                    }
                    *self.busy.entry(user).or_default() += 1;
                    return Some((user, work));
                }
                self.stale -= 1;
            }
        }
        None
    }

    fn done(&mut self, user: u32) {
        if let Some(n) = self.busy.get_mut(&user) {
            *n -= 1;
            if *n == 0 {
                self.busy.remove(&user);
            }
        }
    }
}

struct Waiter {
    conn: u64,
    user: u32,
    ticket: u64,
    now: Time,
}

#[derive(Clone)]
struct CachedOutcome {
    frame: Arc<[u8]>,
    kind: &'static str,
    failure: Option<String>,
    cached_at: Time,
    time_independent: bool,
}

impl CachedOutcome {
    fn allows(&self, now: Time) -> bool {
        self.cached_at == now || (self.time_independent && self.cached_at.secs() == now.secs())
    }
}

struct ReadyAnswer {
    conn: u64,
    ticket: u64,
    outcome: Arc<CachedOutcome>,
}

impl ReadyAnswer {
    fn into_answered(self) -> Answered {
        Answered {
            conn: self.conn,
            ticket: self.ticket,
            frame: self.outcome.frame.to_vec(),
            kind: self.outcome.kind,
            took: Duration::ZERO,
            failure: self.outcome.failure.clone(),
        }
    }
}

struct InFlight {
    batch_id: u64,
    viewer: Viewer,
    filter: JobFilter,
    ids: Option<Range<u32>>,
    snapshot: Arc<ReadBatch>,
    leader: u64,
    waiters: VecDeque<Waiter>,
}

/// Queue state protected by the reader mutex: per-user fair line plus
/// in-flight brief-listing coalescing and completed shared waiter answers.
#[derive(Default)]
struct ReaderState {
    line: Line<Work>,
    inflight: Vec<InFlight>,
    ready: VecDeque<ReadyAnswer>,
}

impl ReaderState {
    /// Queues `work` or attaches it to a matching in-flight brief lookup.
    /// Returns `true` when a worker thread should be notified.
    fn push_work(&mut self, work: Work) -> bool {
        if let Question::Jobs(filter, ids) = &work.question
            && filter.brief
            && !work.viewer.guest
        {
            if let Some(entry) = self.inflight.iter_mut().find(|entry| {
                entry.batch_id == work.snapshot.id
                    && entry.viewer == work.viewer
                    && entry.filter == *filter
            }) {
                entry.waiters.push_back(Waiter {
                    conn: work.conn,
                    user: work.user,
                    ticket: work.ticket,
                    now: work.now,
                });
                return false;
            }
            if self.inflight.len() < MAX_INFLIGHT {
                self.inflight.push(InFlight {
                    batch_id: work.snapshot.id,
                    viewer: work.viewer.clone(),
                    filter: filter.clone(),
                    ids: ids.clone(),
                    snapshot: Arc::clone(&work.snapshot),
                    leader: work.conn,
                    waiters: VecDeque::new(),
                });
            }
        }
        self.line.push(work.user, work.conn, work);
        true
    }

    /// Cancels a queued leader (promoting the first waiter if any), a coalesced
    /// waiter, or an unconsumed ready waiter answer.
    fn cancel(&mut self, conn: u64) -> Option<Work> {
        if let Some(work) = self.line.cancel(conn) {
            if let Some(pos) = self.inflight.iter().position(|entry| entry.leader == conn) {
                if let Some(next) = self.inflight[pos].waiters.pop_front() {
                    self.inflight[pos].leader = next.conn;
                    self.line.push(
                        next.user,
                        next.conn,
                        Work {
                            conn: next.conn,
                            user: next.user,
                            ticket: next.ticket,
                            now: next.now,
                            snapshot: work.snapshot,
                            question: work.question,
                            viewer: work.viewer,
                        },
                    );
                    return None;
                }
                self.inflight.swap_remove(pos);
            }
            return Some(work);
        }
        for entry in &mut self.inflight {
            entry.waiters.retain(|waiter| waiter.conn != conn);
        }
        self.ready.retain(|answer| answer.conn != conn);
        None
    }

    /// Resolves any waiters coalesced onto `leader`. Returns `true` when
    /// incompatible waiters had to be re-queued for a fresh worker pass.
    fn finish_inflight(&mut self, leader: u64, cached: Option<&CachedOutcome>) -> bool {
        let Some(pos) = self
            .inflight
            .iter()
            .position(|entry| entry.leader == leader)
        else {
            return false;
        };
        let entry = self.inflight.swap_remove(pos);
        let shared = cached.map(|outcome| Arc::new(outcome.clone()));
        let mut requeued = false;
        for waiter in entry.waiters {
            if let Some(outcome) = shared.as_ref().filter(|o| o.allows(waiter.now)) {
                self.ready.push_back(ReadyAnswer {
                    conn: waiter.conn,
                    ticket: waiter.ticket,
                    outcome: Arc::clone(outcome),
                });
            } else {
                self.line.push(
                    waiter.user,
                    waiter.conn,
                    Work {
                        conn: waiter.conn,
                        user: waiter.user,
                        ticket: waiter.ticket,
                        now: waiter.now,
                        snapshot: Arc::clone(&entry.snapshot),
                        question: Question::Jobs(entry.filter.clone(), entry.ids.clone()),
                        viewer: entry.viewer.clone(),
                    },
                );
                requeued = true;
            }
        }
        requeued
    }
}

/// Coalesces cross-thread `waker.wake()` calls so multiple reader completions
/// ring the controller's `eventfd` only once until drained.
struct WakeGate {
    waker: Waker,
    notified: AtomicBool,
}

impl WakeGate {
    fn new(waker: Waker) -> Self {
        Self {
            waker,
            notified: AtomicBool::new(false),
        }
    }

    /// Pairs with [`Self::clear`] using Dekker `SeqCst` fences so a worker
    /// completing concurrently with the controller draining cannot lose a wake.
    fn wake(&self) {
        fence(Ordering::SeqCst);
        if !self.notified.swap(true, Ordering::SeqCst) {
            self.waker.wake();
        }
    }

    fn clear(&self) {
        self.notified.store(false, Ordering::SeqCst);
        fence(Ordering::SeqCst);
    }
}

type Shared = Arc<(Mutex<ReaderState>, Condvar)>;

fn locked(state: &Mutex<ReaderState>) -> MutexGuard<'_, ReaderState> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) struct Readers {
    state: Shared,
    wake_gate: Arc<WakeGate>,
    outbox: Mutex<Option<SyncSender<Answered>>>,
    done: Option<Receiver<Answered>>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

/// What one thread does until the controller ends.
fn read(shared: &Shared, outbox: &SyncSender<Answered>, wake_gate: &WakeGate) {
    let (state, more) = &**shared;
    loop {
        let (user, work) = {
            let mut guard = locked(state);
            loop {
                if let Some(next) = guard.line.pop() {
                    break next;
                }
                if guard.line.closed {
                    return;
                }
                guard = more.wait(guard).unwrap_or_else(PoisonError::into_inner);
            }
        };
        let (answered, cached) = answer(work);
        let requeued = {
            let mut guard = locked(state);
            guard.line.done(user);
            guard.finish_inflight(answered.conn, cached.as_ref())
        };
        if requeued {
            more.notify_one();
        }
        if outbox.send(answered).is_err() {
            return;
        }
        wake_gate.wake();
    }
}

impl Readers {
    /// Prepares the reader pool. Worker threads spawn lazily on the first [`Self::ask`] so an
    /// idle daemon holds zero reader stacks or per-thread arenas.
    #[expect(
        clippy::unnecessary_wraps,
        reason = "preserves fallible startup signature for callers"
    )]
    pub(crate) fn start(waker: &Waker) -> io::Result<Self> {
        let state: Shared = Arc::default();
        let wake_gate = Arc::new(WakeGate::new(waker.clone()));
        // Backpressure while a commit is stalled. Do not let completed
        // full-size frames accumulate in an unbounded channel.
        let (outbox, done) = sync_channel(THREADS);
        Ok(Self {
            state,
            wake_gate,
            outbox: Mutex::new(Some(outbox)),
            done: Some(done),
            threads: Mutex::new(Vec::new()),
        })
    }

    fn ensure_workers(&self) {
        let mut threads = self.threads.lock().unwrap_or_else(PoisonError::into_inner);
        if !threads.is_empty() {
            return;
        }
        let Some(outbox) = self
            .outbox
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
        else {
            return;
        };
        for _ in 0..THREADS {
            let (state, outbox, wake_gate) = (
                Arc::clone(&self.state),
                outbox.clone(),
                Arc::clone(&self.wake_gate),
            );
            let builder = std::thread::Builder::new()
                .name("reader".into())
                .stack_size(512 << 10);
            if let Ok(handle) = builder.spawn(move || read(&state, &outbox, &wake_gate)) {
                threads.push(handle);
            }
        }
    }

    pub(crate) fn ask(&self, work: Work) {
        self.ensure_workers();
        let (state, more) = &*self.state;
        if locked(state).push_work(work) {
            more.notify_one();
        }
    }

    pub(crate) fn disconnected(&self, conn: u64) {
        let abandoned = locked(&self.state.0).cancel(conn);
        drop(abandoned);
    }

    fn take_one(state: &Mutex<ReaderState>, done: &Receiver<Answered>) -> Option<Answered> {
        if let Ok(answer) = done.try_recv() {
            return Some(answer);
        }
        locked(state)
            .ready
            .pop_front()
            .map(ReadyAnswer::into_answered)
    }

    pub(crate) fn next(&self) -> Option<Answered> {
        let done = self.done.as_ref()?;
        if let Some(answer) = Self::take_one(&self.state.0, done) {
            return Some(answer);
        }
        // Clear only after observing empty queues, then recheck so a worker
        // completing in the race window cannot leave `notified` stuck true.
        self.wake_gate.clear();
        if let Some(answer) = Self::take_one(&self.state.0, done) {
            self.wake_gate.wake();
            return Some(answer);
        }
        None
    }
}

impl Drop for Readers {
    fn drop(&mut self) {
        let (state, more) = &*self.state;
        let (outstanding, inflight, ready) = {
            let mut guard = locked(state);
            guard.line.closed = true;
            (
                std::mem::take(&mut guard.line.queued),
                std::mem::take(&mut guard.inflight),
                std::mem::take(&mut guard.ready),
            )
        };
        more.notify_all();
        let _ = self
            .outbox
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        // Release workers blocked on a full result queue before joining.
        self.done.take();
        drop(outstanding);
        drop(inflight);
        drop(ready);
        let mut threads = self.threads.lock().unwrap_or_else(PoisonError::into_inner);
        for thread in threads.drain(..) {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort reader thread join during Readers drop
            let _ = thread.join();
        }
    }
}

fn is_time_independent(cx: &Context, view: &purr_core::view::JobsView) -> bool {
    cx.planned.is_empty()
        && cx.nodes.empty()
        && view.planned.is_empty()
        && view.jobs.iter().all(|job| {
            job.state == purr_core::job::JobState::Pending
                && job.start.is_none()
                && job.end.is_none()
                && job.spec.begin.is_none()
                && job.accrue_time().is_none()
                && job
                    .accrual
                    .as_ref()
                    .is_none_or(|clock| clock.since.is_none())
        })
}

fn is_queue_time_independent(cx: &Context, view: &QueueView) -> bool {
    cx.planned.is_empty()
        && cx.nodes.empty()
        && !view.has_planned
        && view.rows.iter().all(|row| {
            row.state == JobState::Pending
                && row.start.is_none()
                && row.end.is_none()
                && row.begin.is_none()
        })
}

fn answer(work: Work) -> (Answered, Option<CachedOutcome>) {
    let started = Instant::now();
    let brief = matches!(&work.question, Question::Jobs(filter, _) if filter.brief);
    let viewer = work.viewer;
    let snapshot = work.snapshot;
    let work_now = work.now;
    let adjusted;
    let cx = if snapshot.context.now == work_now || !snapshot.context.nodes.empty() {
        &snapshot.context
    } else {
        adjusted = Context {
            now: work_now,
            layout: snapshot.context.layout.clone(),
            nodes: crate::absent::Nodes::default(),
            planned: snapshot.context.planned.clone(),
            throttles: snapshot.context.throttles.clone(),
        };
        &adjusted
    };
    let mut share = None;
    let mut share_queue = None;
    let mut time_independent = false;
    let (answer, kind, mut failure) = match work.question {
        Question::Queue(filter, ids) => {
            if is_queue_cacheable(&viewer, &filter)
                && let Some(entry) = snapshot.lookup_queue_entry(&viewer, &filter, work_now)
            {
                return (
                    Answered {
                        conn: work.conn,
                        ticket: work.ticket,
                        frame: entry.frame.to_vec(),
                        kind: "query queue",
                        took: started.elapsed(),
                        failure: None,
                    },
                    None,
                );
            }
            let view = if let Some(ids) = ids {
                let rows = ids.filter_map(|id| snapshot.jobs.get(JobId(id)));
                queue_query::queue(cx, rows, &filter, &viewer)
            } else {
                queue_query::queue(cx, snapshot.jobs.iter(), &filter, &viewer)
            };
            if is_queue_cacheable(&viewer, &filter) {
                time_independent = is_queue_time_independent(cx, &view);
                share_queue = Some(filter);
            }
            (
                ServerMsg::Answer(Answer::Queue(Box::new(view))),
                "query queue",
                None,
            )
        }
        Question::Jobs(filter, ids) => {
            if brief
                && !viewer.guest
                && let Some(entry) = snapshot.lookup_entry(&viewer, &filter, work_now)
            {
                let cached = CachedOutcome {
                    frame: Arc::clone(&entry.frame),
                    kind: "query jobs",
                    failure: None,
                    cached_at: entry.cached_at,
                    time_independent: entry.time_independent,
                };
                return (
                    Answered {
                        conn: work.conn,
                        ticket: work.ticket,
                        frame: entry.frame.to_vec(),
                        kind: "query jobs",
                        took: started.elapsed(),
                        failure: None,
                    },
                    Some(cached),
                );
            }
            let view = if let Some(ids) = ids {
                let rows = ids.filter_map(|id| snapshot.jobs.get(JobId(id)));
                query::jobs(cx, rows, &filter, &viewer)
            } else {
                query::jobs(cx, snapshot.jobs.iter(), &filter, &viewer)
            };
            if brief && !viewer.guest {
                time_independent = is_time_independent(cx, &view);
                share = Some(filter);
            }
            (ServerMsg::Answer(Answer::Jobs(view)), "query jobs", None)
        }
        Question::Stats(mut stats) => {
            use purr_core::job::JobState;
            for job in snapshot.jobs.iter() {
                stats.pending += u64::from(job.state == JobState::Pending);
                stats.running += u64::from(job.state == JobState::Running);
            }
            (ServerMsg::Answer(Answer::Stats(stats)), "query stats", None)
        }
        Question::Export(source, inventory) => {
            let result = match source.render(&inventory) {
                Ok((name, unified, text)) => {
                    ServerMsg::Answer(Answer::ConfigFile(name, unified, text))
                }
                Err(why) => refused(why),
            };
            (result, "export config", None)
        }
        Question::Cluster(inventory) => {
            let mut view = Arc::unwrap_or_clone(inventory);
            query::cluster(&mut view, &snapshot.jobs, &viewer);
            (
                ServerMsg::Answer(Answer::Cluster(view)),
                "query cluster",
                None,
            )
        }
        Question::Bundle(job, history, bundles) => {
            let names = &snapshot.context.layout.names;
            let answer = query::bundle(job, &history, &bundles, names, &viewer);
            (answer, "query bundle", None)
        }
        Question::History(filter, history) => {
            // The ends of the outputs come only with jobs that are asked for by id, and
            // no more is read than a frame could hold.
            let tails = !filter.jobs.is_empty();
            let names = &cx.layout.names;
            match history.query_within(&filter, names, MAX_FRAME, tails) {
                Ok(Some(records)) => {
                    let view = query::history(cx, &snapshot.jobs, records, &filter, &viewer);
                    let view = ServerMsg::Answer(Answer::History(view));
                    (view, "query history", None)
                }
                Ok(None) => (refused(TOO_MUCH.into()), "query history", None),
                Err(e) => {
                    let why = format!("the history cannot be read: {e}");
                    (refused(why.clone()), "query history", Some(why))
                }
            }
        }
        Question::Report(filter, history, node_history, accounts) => {
            match report::report(
                &accounts,
                &snapshot.jobs,
                &history,
                &node_history,
                &filter,
                &viewer,
            ) {
                Ok(view) => {
                    let view = ServerMsg::Answer(Answer::Report(Box::new(view)));
                    (view, "query report", None)
                }
                Err(e) => {
                    let why = format!("the history cannot be read: {e}");
                    (refused(why.clone()), "query report", Some(why))
                }
            }
        }
    };
    let mut frame = Vec::new();
    // Never built beyond what can be sent: the tasks of an array all repeat what it was
    // submitted with.
    let mut encode = || crate::previous::encode(viewer.protocol, &answer, &mut frame);
    let fits = if brief {
        purr_core::spec::brief(encode)
    } else {
        encode()
    };
    let mut cached = None;
    if !fits {
        crate::previous::encode(viewer.protocol, &refused(TOO_MUCH.into()), &mut frame);
        failure = Some(TOO_MUCH.into());
        if share.is_some() {
            cached = Some(CachedOutcome {
                frame: Arc::from(frame.as_slice()),
                kind,
                failure: failure.clone(),
                cached_at: work_now,
                time_independent: true,
            });
        }
    } else if let Some(filter) = share_queue {
        let shared_frame: Arc<[u8]> = Arc::from(frame.as_slice());
        if shared_frame.len() <= MAX_CACHED_FRAME
            && snapshot.queued.get().is_none()
            && Arc::strong_count(&snapshot) > 1
        {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=OnceLock::set race is benign; first reader thread wins cached frame
            let _ = snapshot.queued.set(CachedQueueListing {
                viewer,
                filter,
                frame: shared_frame,
                cached_at: work_now,
                time_independent,
            });
        }
    } else if let Some(filter) = share {
        let shared_frame: Arc<[u8]> = Arc::from(frame.as_slice());
        cached = Some(CachedOutcome {
            frame: Arc::clone(&shared_frame),
            kind,
            failure: None,
            cached_at: work_now,
            time_independent,
        });
        if shared_frame.len() <= 1 << 20
            && snapshot.listed.get().is_none()
            && Arc::strong_count(&snapshot) > 1
        {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=OnceLock::set race is benign; first reader thread wins cached frame
            let _ = snapshot.listed.set(CachedListing {
                viewer,
                filter,
                frame: shared_frame,
                cached_at: work_now,
                time_independent,
            });
        }
    }
    (
        Answered {
            conn: work.conn,
            ticket: work.ticket,
            frame,
            kind,
            took: started.elapsed(),
            failure,
        },
        cached,
    )
}

fn refused(why: String) -> ServerMsg {
    ServerMsg::Reply(Reply::Refused(ApiError::new(ErrorCode::Internal, why)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_array_queries_match_full_scans_even_after_a_partial_purge() {
        use purr_core::event::Event;
        use purr_core::machine::Caller;
        use purr_core::msg::JobSel;
        use purr_core::spec::{Cred, JobSpec, TaskRange};
        use purr_core::time::{Span, Time};

        let mut state = State::default();
        let base = JobId(1001);
        for (first, count) in [(JobId(1), 1000), (base, 64), (JobId(1065), 200)] {
            state
                .apply(&Event::Submitted {
                    first,
                    spec: Arc::new(JobSpec::default()),
                    tasks: (0..count).map(|i| 3 * i + 1).collect(),
                    parts: vec![],
                    limit: Span(1000),
                    priority: 1,
                    at: Time(1),
                })
                .unwrap();
        }
        state.jobs.remove(base);
        state.jobs.remove(JobId(1010));
        let encode = |question, viewer| {
            let snapshot = ReadBatch::new(
                Context {
                    now: Time(10),
                    layout: crate::query::Layout::default(),
                    nodes: crate::absent::Nodes::default(),
                    planned: vec![(JobId(1002), Time(12))],
                    throttles: vec![(base, 4)],
                },
                state.jobs.clone(),
                state.applied,
            );
            answer(Work {
                conn: 1,
                user: 1,
                ticket: 3,
                now: Time(10),
                snapshot: Arc::new(snapshot),
                question,
                viewer,
            })
            .0
            .frame
        };
        let all = JobSel::job(base);
        for tasks in [None, Some((4, 55)), Some((28, 28))] {
            let mut sel = all.clone();
            sel.tasks = tasks.map(|(first, last)| {
                vec![TaskRange {
                    first,
                    last,
                    step: 3,
                }]
            });
            for brief in [true, false] {
                let filter = JobFilter {
                    jobs: vec![sel.clone()],
                    brief,
                    ..JobFilter::default()
                };
                for scope in [None, Some("different".to_owned())] {
                    let caller = Caller {
                        scope,
                        ..Caller::from(Cred::default())
                    };
                    let viewer = Viewer::new(&caller, false);
                    let indexed = Question::jobs(&state, filter.clone());
                    assert!(matches!(&indexed, Question::Jobs(_, Some(r)) if *r == (1001..1065)));
                    let full = Question::Jobs(filter.clone(), None);
                    assert_eq!(encode(indexed, viewer.clone()), encode(full, viewer));
                }
            }
        }
        let unindexed = |state: &State, jobs| {
            let filter = JobFilter {
                jobs,
                ..JobFilter::default()
            };
            matches!(Question::jobs(state, filter), Question::Jobs(_, None))
        };
        assert!(unindexed(&state, vec![all.clone(), all.clone()]));
        assert!(unindexed(&state, vec![]));
        state.arrays.remove(&base);
        assert!(unindexed(&state, vec![all]));
    }

    #[test]
    fn reuse_keeps_snapshot_layout_and_plan_guards_while_allowing_time_independent_ticks() {
        use purr_core::machine::Caller;
        use purr_core::spec::Cred;

        let core = Core::new(
            purr_core::cluster::ClusterConfig::default(),
            State::default(),
            Time(10),
        );
        let layout = crate::query::Layout::of(&core);
        let mut snapshot = ReadBatch::new(
            Context {
                now: Time(10),
                layout: layout.clone(),
                nodes: crate::absent::Nodes::default(),
                planned: vec![],
                throttles: vec![],
            },
            core.state().jobs.clone(),
            core.state().applied,
        );
        let works = |s: &ReadBatch, at: Time| s.reusable(&core, &layout, at);
        assert!(works(&snapshot, Time(10)));
        // With no cached listing yet, Work carries `now` separately.
        assert!(works(&snapshot, Time(11)));
        assert!(!snapshot.reusable(&core, &crate::query::Layout::of(&core), Time(10)));
        snapshot.context.planned.push((JobId(1), Time(20)));
        assert!(!works(&snapshot, Time(10)));
        snapshot.context.planned.clear();
        snapshot.applied += 1;
        assert!(!works(&snapshot, Time(10)));
        snapshot.applied -= 1;
        snapshot.jobs = JobTable::default();
        assert!(!works(&snapshot, Time(10)));

        let viewer = Viewer::new(&Caller::from(Cred::default()), false);
        let filter = JobFilter {
            brief: true,
            ..JobFilter::default()
        };
        let independent = ReadBatch::new(
            Context {
                now: Time(10),
                layout: layout.clone(),
                nodes: crate::absent::Nodes::default(),
                planned: vec![],
                throttles: vec![],
            },
            core.state().jobs.clone(),
            core.state().applied,
        );
        assert!(
            independent
                .listed
                .set(CachedListing {
                    viewer: viewer.clone(),
                    filter: filter.clone(),
                    frame: Arc::from([1_u8].as_slice()),
                    cached_at: Time(10),
                    time_independent: true,
                })
                .is_ok()
        );
        assert!(works(&independent, Time(11)));
        assert_eq!(
            independent.lookup(&viewer, &filter, Time(11)),
            Some([1_u8].as_slice())
        );
        assert!(!works(&independent, Time(1_000)));
        assert_eq!(independent.lookup(&viewer, &filter, Time(1_000)), None);

        let dependent = ReadBatch::new(
            Context {
                now: Time(10),
                layout: layout.clone(),
                nodes: crate::absent::Nodes::default(),
                planned: vec![],
                throttles: vec![],
            },
            core.state().jobs.clone(),
            core.state().applied,
        );
        assert!(
            dependent
                .listed
                .set(CachedListing {
                    viewer: viewer.clone(),
                    filter: filter.clone(),
                    frame: Arc::from([2_u8].as_slice()),
                    cached_at: Time(10),
                    time_independent: false,
                })
                .is_ok()
        );
        assert!(works(&dependent, Time(10)));
        assert!(!works(&dependent, Time(11)));
        assert_eq!(dependent.lookup(&viewer, &filter, Time(11)), None);
    }

    #[test]
    fn a_cached_listing_does_not_cross_viewer_scope_generation_or_filter() {
        use purr_core::machine::Caller;
        use purr_core::spec::Cred;
        use purr_core::time::Time;
        let snapshot = ReadBatch::new(
            Context {
                now: Time(10),
                layout: crate::query::Layout::default(),
                nodes: crate::absent::Nodes::default(),
                planned: vec![],
                throttles: vec![],
            },
            JobTable::default(),
            0,
        );
        let owner = Caller {
            scope: Some("root/build".into()),
            scope_opened: Some(Time(1)),
            scoped_token: true,
            ..Caller::from(Cred::default())
        };
        let scoped = Viewer::new(&owner, false);
        let filter = JobFilter {
            brief: true,
            ..JobFilter::default()
        };
        assert!(
            snapshot
                .listed
                .set(CachedListing {
                    viewer: scoped.clone(),
                    filter: filter.clone(),
                    frame: Arc::from([41_u8].as_slice()),
                    cached_at: Time(10),
                    time_independent: true,
                })
                .is_ok()
        );
        assert_eq!(
            snapshot.lookup(&scoped, &filter, Time(10)),
            Some([41].as_slice())
        );
        for other in [
            Caller {
                scope: Some("root/other".into()),
                ..owner.clone()
            },
            Caller {
                scope_opened: Some(Time(2)),
                ..owner.clone()
            },
            Caller {
                scoped_token: false,
                ..owner.clone()
            },
            Caller {
                guest: true,
                ..owner.clone()
            },
        ] {
            assert_eq!(
                snapshot.lookup(&Viewer::new(&other, false), &filter, Time(10)),
                None
            );
        }
        assert_eq!(
            snapshot.lookup(&Viewer::new(&owner, true), &filter, Time(10)),
            None
        );
        let mut tenant = scoped.clone();
        tenant.tenant_only = true;
        assert_eq!(snapshot.lookup(&tenant, &filter, Time(10)), None);
        for protocol in 1..purr_core::msg::PROTOCOL {
            let mut older = scoped.clone();
            older.protocol = protocol;
            assert_eq!(snapshot.lookup(&older, &filter, Time(10)), None);
        }
        assert_eq!(
            snapshot.lookup(&scoped, &JobFilter::default(), Time(10)),
            None
        );
    }

    #[test]
    fn coalesces_inflight_brief_lookups_and_handles_disconnects_and_clock_mismatch() {
        use purr_core::machine::Caller;
        use purr_core::spec::Cred;

        let mut state = ReaderState::default();
        let snapshot = Arc::new(ReadBatch::new(
            Context {
                now: Time(10),
                layout: crate::query::Layout::default(),
                nodes: crate::absent::Nodes::default(),
                planned: vec![],
                throttles: vec![],
            },
            JobTable::default(),
            0,
        ));
        let viewer = Viewer::new(&Caller::from(Cred::default()), false);
        let filter = JobFilter {
            brief: true,
            ..JobFilter::default()
        };
        let make = |conn, user, ticket, now| Work {
            conn,
            user,
            ticket,
            now,
            snapshot: Arc::clone(&snapshot),
            question: Question::Jobs(filter.clone(), None),
            viewer: viewer.clone(),
        };

        assert!(state.push_work(make(1, 10, 100, Time(10))));
        assert!(!state.push_work(make(2, 11, 101, Time(11))));
        assert!(!state.push_work(make(3, 12, 102, Time(12))));
        assert!(!state.push_work(make(4, 13, 103, Time(13))));
        assert_eq!(state.inflight.len(), 1);
        assert_eq!(state.inflight[0].waiters.len(), 3);

        // Cancelling the queued leader promotes waiter 2 without losing waiter 3 or 4.
        assert!(state.cancel(1).is_none());
        assert_eq!(state.inflight[0].leader, 2);
        // Cancelling waiter 3 drops only waiter 3.
        assert!(state.cancel(3).is_none());
        let (user, popped) = state.line.pop().unwrap();
        assert_eq!((user, popped.conn), (11, 2));
        // No duplicate work is handed to the second reader thread.
        assert!(state.line.pop().is_none());

        // Time-independent completion delivers waiter 4 with its own ticket and conn.
        let cached = CachedOutcome {
            frame: Arc::from([7_u8, 8].as_slice()),
            kind: "query jobs",
            failure: None,
            cached_at: Time(11),
            time_independent: true,
        };
        assert!(!state.finish_inflight(2, Some(&cached)));
        state.line.done(11);
        assert!(state.inflight.is_empty());
        let ready = state.ready.pop_front().unwrap().into_answered();
        assert_eq!(
            (ready.conn, ready.ticket, ready.frame),
            (4, 103, vec![7, 8])
        );

        // Time-dependent completion re-queues waiters whose `now` differs.
        assert!(state.push_work(make(5, 20, 200, Time(20))));
        assert!(!state.push_work(make(6, 21, 201, Time(21))));
        assert!(!state.push_work(make(7, 22, 202, Time(20))));
        let (_, leader) = state.line.pop().unwrap();
        assert_eq!(leader.conn, 5);
        let dependent = CachedOutcome {
            cached_at: Time(20),
            time_independent: false,
            ..cached
        };
        assert!(state.finish_inflight(5, Some(&dependent)));
        state.line.done(20);
        let ready = state.ready.pop_front().unwrap().into_answered();
        assert_eq!((ready.conn, ready.ticket), (7, 202));
        let (_, requeued) = state.line.pop().unwrap();
        assert_eq!(
            (requeued.conn, requeued.ticket, requeued.now),
            (6, 201, Time(21))
        );
    }

    #[test]
    fn wake_gate_coalesces_repeated_notifications_until_cleared() {
        let waker = Waker::new().unwrap();
        let gate = WakeGate::new(waker.clone());
        for _ in 0..10 {
            gate.wake();
        }
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsFd;
            let mut buf = [0_u8; 8];
            let n = rustix::io::read(waker.as_fd(), &mut buf).unwrap();
            assert_eq!(n, 8);
            assert_eq!(u64::from_ne_bytes(buf), 1);
        }
        gate.clear();
        for _ in 0..5 {
            gate.wake();
        }
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsFd;
            let mut buf = [0_u8; 8];
            let n = rustix::io::read(waker.as_fd(), &mut buf).unwrap();
            assert_eq!(n, 8);
            assert_eq!(u64::from_ne_bytes(buf), 1);
        }
        waker.clear();
    }

    #[test]
    fn users_take_turns_and_nobody_takes_both_threads_from_another() {
        let mut line = Line::default();
        line.push(1, 1, "a1");
        line.push(1, 2, "a2");
        assert_eq!(line.pop(), Some((1, "a1")));
        // A thread is free while the first user's question is being answered: it takes the
        // other's, though the first was in line before them.
        line.push(2, 3, "b1");
        line.push(2, 4, "b2");
        assert_eq!(line.pop(), Some((2, "b1")));
        line.done(1);
        line.done(2);
        // Both idle: in turns.
        assert_eq!(line.pop(), Some((1, "a2")));
        assert_eq!(line.pop(), Some((2, "b2")));
        assert_eq!(line.pop(), None);
    }

    #[test]
    fn disconnect_releases_queued_snapshots_and_shutdown_starts_no_more_work() {
        let mut line = Line::default();
        let snapshot = Arc::new(());
        line.push(1, 0, snapshot.clone());
        let running = line.pop().unwrap();
        assert!(line.cancel(0).is_none());
        for conn in 1..=1_000 {
            line.push(2, conn, snapshot.clone());
            assert!(line.cancel(conn).is_some());
        }
        assert_eq!(Arc::strong_count(&snapshot), 2);
        assert!(line.stale <= 64);
        line.push(2, 1001, snapshot.clone());
        line.push(1, 1002, snapshot.clone());
        assert_eq!(line.pop().unwrap().0, 2);
        assert_eq!(line.stale, 0);
        line.done(2);
        line.done(running.0);
        line.closed = true;
        assert!(line.pop().is_none());
        assert!(line.busy.is_empty());
    }

    #[test]
    fn queue_cache_enforces_viewer_scope_tenant_filter_and_clock_isolation() {
        use purr_core::machine::Caller;
        use purr_core::spec::Cred;

        let core = Core::new(
            purr_core::cluster::ClusterConfig::default(),
            State::default(),
            Time(10),
        );
        let layout = crate::query::Layout::of(&core);
        let snapshot = ReadBatch::new(
            Context {
                now: Time(10),
                layout: layout.clone(),
                nodes: crate::absent::Nodes::default(),
                planned: vec![],
                throttles: vec![],
            },
            core.state().jobs.clone(),
            core.state().applied,
        );
        let viewer = Viewer::new(&Caller::from(Cred::default()), false);
        let unfiltered = QueueFilter::default();
        assert!(
            snapshot
                .queued
                .set(CachedQueueListing {
                    viewer: viewer.clone(),
                    filter: unfiltered.clone(),
                    frame: Arc::from([9_u8, 8].as_slice()),
                    cached_at: Time(10),
                    time_independent: true,
                })
                .is_ok()
        );
        assert!(snapshot.reusable(&core, &layout, Time(15)));
        assert!(!snapshot.reusable(&core, &layout, Time(1_000)));
        assert_eq!(
            snapshot
                .lookup_queue_shared(&viewer, &unfiltered, Time(15))
                .as_deref(),
            Some([9_u8, 8].as_slice())
        );
        assert!(
            snapshot
                .lookup_queue_shared(&viewer, &unfiltered, Time(1_000))
                .is_none()
        );
        let filtered = QueueFilter {
            names: vec!["job".into()],
            ..QueueFilter::default()
        };
        assert!(
            snapshot
                .lookup_queue_shared(&viewer, &filtered, Time(10))
                .is_none()
        );
        let guest = Viewer::new(
            &Caller {
                guest: true,
                ..Caller::from(Cred::default())
            },
            false,
        );
        assert!(
            snapshot
                .lookup_queue_shared(&guest, &unfiltered, Time(10))
                .is_none()
        );
        let scoped = Viewer::new(
            &Caller {
                scope: Some("root/a".into()),
                ..Caller::from(Cred::default())
            },
            false,
        );
        assert!(
            snapshot
                .lookup_queue_shared(&scoped, &unfiltered, Time(10))
                .is_none()
        );
        let mut tenant = viewer.clone();
        tenant.tenant_only = true;
        assert!(
            snapshot
                .lookup_queue_shared(&tenant, &unfiltered, Time(10))
                .is_none()
        );
    }
}
