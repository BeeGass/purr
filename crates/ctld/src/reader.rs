//! Threads that answer large questions from snapshots. Users take
//! turns, so that one who asks much waits behind their own
//! questions, and nobody else waits behind them.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::ops::Range;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use purr_core::ids::JobId;
use purr_core::machine::Core;
use purr_core::msg::{ApiError, ErrorCode, Reply};
use purr_core::state::{JobTable, State};
use purr_core::time::Time;
use purr_core::view::accounting::ReportFilter;
use purr_core::view::{Answer, HistoryFilter, JobFilter};
use purr_net::poll::Waker;
use purr_net::{MAX_FRAME, ServerMsg};
use purr_store::{Bundles, History};

use crate::query::{self, Context};
use crate::report::{self, Snapshot};
use crate::sight::Viewer;

/// Two, so that a long search of the history does not hold up a listing of the queue.
const THREADS: usize = 2;

/// Why an answer that no frame can hold is not given.
pub(crate) const TOO_MUCH: &str = "too many jobs to answer at once; ask for fewer";

pub(crate) enum Question {
    Jobs(JobFilter, Option<Range<u32>>),
    Cluster(Arc<purr_core::view::ClusterView>),
    Export(
        Arc<purr_conf::ConfigSource>,
        Arc<purr_core::view::ClusterView>,
    ),
    Stats(Box<purr_core::view::StatsView>),
    History(HistoryFilter, History),
    Report(ReportFilter, History, Box<Snapshot>),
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
}

/// Share a frame without waiting for another reader. Reuse across turns
/// requires the exact same rows, layout, event position and clock, with
/// no transient reservation, absent-node or planned-start projections.
pub(crate) struct ReadBatch {
    pub(crate) context: Context,
    pub(crate) jobs: JobTable,
    applied: u64,
    listed: OnceLock<(Viewer, JobFilter, Vec<u8>)>,
}

impl ReadBatch {
    pub(crate) fn new(context: Context, jobs: JobTable, applied: u64) -> Self {
        Self {
            context,
            jobs,
            applied,
            listed: OnceLock::new(),
        }
    }

    pub(crate) fn reusable(&self, core: &Core, layout: &query::Layout, now: Time) -> bool {
        let cx = &self.context;
        let sched = core.scheduler();
        cx.now == now
            && self.applied == core.state().applied
            && self.jobs.same_snapshot(&core.state().jobs)
            && Arc::ptr_eq(&cx.layout.threads, &layout.threads)
            && cx.planned.is_empty()
            && cx.nodes.empty()
            && sched.planned().is_empty()
            && sched.out_of_service().is_empty()
            && sched.reservations().is_empty()
    }

    pub(crate) fn lookup(&self, viewer: &Viewer, filter: &JobFilter) -> Option<&[u8]> {
        let (who, which, frame) = self.listed.get()?;
        (viewer == who && filter == which).then_some(frame)
    }
}

pub(crate) struct Work {
    pub(crate) conn: u64,
    /// Whose turn it takes.
    pub(crate) user: u32,
    /// The commit that must be durable before the answer may be given.
    pub(crate) ticket: u64,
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

type Shared = Arc<(Mutex<Line<Work>>, Condvar)>;

fn locked(line: &Mutex<Line<Work>>) -> MutexGuard<'_, Line<Work>> {
    line.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) struct Readers {
    line: Shared,
    done: Option<Receiver<Answered>>,
    threads: Vec<JoinHandle<()>>,
}

/// What one thread does until the controller ends.
fn read(shared: &Shared, outbox: &SyncSender<Answered>, waker: &Waker) {
    let (line, more) = &**shared;
    loop {
        let (user, work) = {
            let mut line = locked(line);
            loop {
                if let Some(next) = line.pop() {
                    break next;
                }
                if line.closed {
                    return;
                }
                line = more.wait(line).unwrap_or_else(PoisonError::into_inner);
            }
        };
        let answered = answer(work);
        locked(line).done(user);
        if outbox.send(answered).is_err() {
            return;
        }
        waker.wake();
    }
}

impl Readers {
    /// Starts the threads. They wake `waker` when an answer is ready.
    pub(crate) fn start(waker: &Waker) -> io::Result<Self> {
        let line: Shared = Arc::default();
        // Backpressure while a commit is stalled. Do not let completed
        // full-size frames accumulate in an unbounded channel.
        let (outbox, done) = sync_channel(THREADS);
        let mut threads = Vec::with_capacity(THREADS);
        for _ in 0..THREADS {
            let (line, outbox, waker) = (Arc::clone(&line), outbox.clone(), waker.clone());
            let thread = std::thread::Builder::new().name("reader".into());
            threads.push(thread.spawn(move || read(&line, &outbox, &waker))?);
        }
        Ok(Self {
            line,
            done: Some(done),
            threads,
        })
    }

    pub(crate) fn ask(&self, work: Work) {
        let (line, more) = &*self.line;
        locked(line).push(work.user, work.conn, work);
        more.notify_one();
    }

    pub(crate) fn disconnected(&self, conn: u64) {
        let abandoned = locked(&self.line.0).cancel(conn);
        drop(abandoned);
    }

    pub(crate) fn next(&self) -> Option<Answered> {
        self.done.as_ref()?.try_recv().ok()
    }
}

impl Drop for Readers {
    fn drop(&mut self) {
        let (line, more) = &*self.line;
        let outstanding = {
            let mut guard = locked(line);
            guard.closed = true;
            std::mem::take(&mut guard.queued)
        };
        more.notify_all();
        // Release workers blocked on a full result queue before joining.
        self.done.take();
        drop(outstanding);
        for thread in self.threads.drain(..) {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort reader thread join during Readers drop
            let _ = thread.join();
        }
    }
}

fn answer(work: Work) -> Answered {
    let started = Instant::now();
    let brief = matches!(&work.question, Question::Jobs(filter, _) if filter.brief);
    let viewer = work.viewer;
    let snapshot = work.snapshot;
    let mut share = None;
    let (answer, kind, mut failure) = match work.question {
        Question::Jobs(filter, ids) => {
            if brief
                && !viewer.guest
                && let Some(frame) = snapshot.lookup(&viewer, &filter)
            {
                return Answered {
                    conn: work.conn,
                    ticket: work.ticket,
                    frame: frame.to_vec(),
                    kind: "query jobs",
                    took: started.elapsed(),
                    failure: None,
                };
            }
            let view = if let Some(ids) = ids {
                let rows = ids.filter_map(|id| snapshot.jobs.get(JobId(id)));
                query::jobs(&snapshot.context, rows, &filter, &viewer)
            } else {
                query::jobs(&snapshot.context, snapshot.jobs.iter(), &filter, &viewer)
            };
            if brief && !viewer.guest && Arc::strong_count(&snapshot) > 1 {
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
            let names = &snapshot.context.layout.names;
            match history.query_within(&filter, names, MAX_FRAME, tails) {
                Ok(Some(records)) => {
                    let view = query::history(
                        &snapshot.context,
                        &snapshot.jobs,
                        records,
                        &filter,
                        &viewer,
                    );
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
        Question::Report(filter, history, accounts) => {
            match report::report(&accounts, &snapshot.jobs, &history, &filter, &viewer) {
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
    if !fits {
        crate::previous::encode(viewer.protocol, &refused(TOO_MUCH.into()), &mut frame);
        failure = Some(TOO_MUCH.into());
    } else if let Some(filter) = share
        && frame.len() <= 1 << 20
        && snapshot.listed.get().is_none()
    {
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=OnceLock::set race is benign; first reader thread wins cached frame
        let _ = snapshot.listed.set((viewer, filter, frame.clone()));
    }
    Answered {
        conn: work.conn,
        ticket: work.ticket,
        frame,
        kind,
        took: started.elapsed(),
        failure,
    }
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
                snapshot: Arc::new(snapshot),
                question,
                viewer,
            })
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
    fn reuse_requires_the_same_clock_rows_layout_ticket_and_no_dynamic_plan() {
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
        let works = |s: &ReadBatch| s.reusable(&core, &layout, Time(10));
        assert!(works(&snapshot));
        assert!(!snapshot.reusable(&core, &layout, Time(11)));
        assert!(!snapshot.reusable(&core, &crate::query::Layout::of(&core), Time(10)));
        snapshot.context.planned.push((JobId(1), Time(20)));
        assert!(!works(&snapshot));
        snapshot.context.planned.clear();
        snapshot.applied += 1;
        assert!(!works(&snapshot));
        snapshot.applied -= 1;
        snapshot.jobs = JobTable::default();
        assert!(!works(&snapshot));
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
        snapshot
            .listed
            .set((scoped.clone(), filter.clone(), vec![41]))
            .unwrap();
        assert_eq!(snapshot.lookup(&scoped, &filter), Some([41].as_slice()));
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
            assert_eq!(snapshot.lookup(&Viewer::new(&other, false), &filter), None);
        }
        assert_eq!(snapshot.lookup(&Viewer::new(&owner, true), &filter), None);
        let mut tenant = scoped.clone();
        tenant.tenant_only = true;
        assert_eq!(snapshot.lookup(&tenant, &filter), None);
        for protocol in 1..purr_core::msg::PROTOCOL {
            let mut older = scoped.clone();
            older.protocol = protocol;
            assert_eq!(snapshot.lookup(&older, &filter), None);
        }
        assert_eq!(snapshot.lookup(&scoped, &JobFilter::default()), None);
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
}
