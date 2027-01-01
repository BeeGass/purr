//! What is known from outside about scopes, keys and tied jobs, and the promises made about
//! them. The books are written from the log and from who is connected, and the arithmetic in
//! here is its own. A controller that recovers must leave them true, so a second copy is
//! written from the records that are durable, and taken up after a crash.

mod checks;

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use purr_core::event::Event;
use purr_core::ids::{BlobId, ConnId, JobId};
use purr_core::job::{EndCause, Exit, Job, JobState};
use purr_core::machine::Core;
use purr_core::msg::{JobChange, JobEvent, Reply, Request};
use purr_core::outcome::{self, Condition};
use purr_core::scope::{Cost, End, Limits, Race, is_within, outwards};
use purr_core::spec::Per;
use purr_core::state::State;
use purr_core::time::{Span, Time};

use super::setup::SHARDS;

/// How long after a controller start somebody may take to come back for a tied job.
const GRACE: Span = Span::from_secs(60);

/// What the rate of a scope is counted over.
const MINUTE: i64 = 60_000;

/// One GPU.
const WHOLE: i128 = 1_000_000;

/// A user and the path of one of their scopes.
type Name = (u32, String);

/// What two failures of the same kind have in common.
type Failure = (Option<BlobId>, Vec<String>, JobState, Exit);

#[derive(Clone, Debug)]
struct Book {
    limits: Limits,
    opened: Time,
    ended: Option<(End, Time)>,
    spent: Cost,
    in_a_row: u32,
    last: Option<Failure>,
    stopped: bool,
    /// Submissions within the last minute, as the controller that runs now has seen them.
    recent: VecDeque<Time>,
    /// When it was opened or somebody was last there.
    seen: Time,
    /// The first job of its own that succeeded while it was open and waited for one.
    winner: Option<JobId>,
    /// Jobs that were over when the scope was won, although not every node had said so.
    finishing: BTreeSet<JobId>,
}

/// Who holds a key.
#[derive(Clone, Debug)]
struct Holder {
    jobs: Vec<JobId>,
    /// Those of them that have ended without a result.
    void: BTreeSet<JobId>,
    /// When the history of the job may be thrown away, if it ever may.
    until: Option<Time>,
}

impl Holder {
    /// A key is good for as long as the history is kept, counted from the submission, or as
    /// long as a task of the job is in memory.
    fn is_over(&self, st: &State, now: Time) -> bool {
        let gone = self.jobs.iter().all(|j| st.jobs.get(*j).is_none());
        gone && self.until.is_some_and(|until| until <= now)
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct Books {
    scopes: BTreeMap<Name, Book>,
    keys: BTreeMap<(u32, String), Holder>,
    /// Which scopes each connection keeps alive.
    here: BTreeMap<ConnId, (u32, Vec<String>)>,
    /// Who waits for which job.
    waiting: BTreeMap<JobId, BTreeSet<ConnId>>,
    /// Tied jobs that nobody waits for, and by when they must be on their way out.
    alone: BTreeMap<JobId, Time>,
    /// When the controller that runs now was started.
    started: Time,
    /// The time limit each job asked for: at first, and in every change since.
    asked: BTreeMap<JobId, Span>,
    /// Successful attempts replaced by a requeue, with the first job ID yet to be submitted.
    outcomes: BTreeMap<JobId, Vec<(u32, outcome::Entries)>>,
}

/// Whether a job that ends like this ran to an end of its own.
fn has_result(state: JobState) -> bool {
    use JobState::{Completed, Deadline, Failed, OutOfMemory, Timeout};
    matches!(state, Completed | Failed | Timeout | OutOfMemory | Deadline)
}

/// No result can come of it any more.
fn is_void(st: &State, id: JobId) -> bool {
    let Some(job) = st.jobs.get(id) else {
        return st.outcome(id).is_some_and(|o| !has_result(o.state));
    };
    let cancelling = job.ending.as_ref().is_some_and(|e| {
        matches!(
            e.cause,
            EndCause::Cancelled(_) | EndCause::ClientGone | EndCause::ScopeEnded
        )
    });
    cancelling || job.end.is_some() && !has_result(job.state)
}

fn in_scope(job: &Job, uid: u32, path: &str) -> bool {
    let scope = job.spec.scope.as_deref();
    job.spec.cred.uid == uid && scope.is_some_and(|s| is_within(s, path))
}

/// Hardware threads and millionths of a GPU that a job holds, or asks for at least.
fn rate(core: &Core, job: &Job) -> (i128, i128) {
    if let Some(alloc) = job.alloc.as_ref().filter(|_| job.start.is_some()) {
        let cpus = alloc.nodes.iter().map(|n| i128::from(n.cpus)).sum();
        let held = alloc.nodes.iter().flat_map(|n| {
            n.devices.iter().map(move |d| {
                let config = core.node_config(n.node);
                let device = config.and_then(|c| c.devices.get(usize::from(d.device)));
                let gpu = device.filter(|d| d.kind == "gpu");
                let units = gpu.map_or(0, |d| i128::from(d.units.max(1)));
                (i128::from(d.units) * WHOLE)
                    .checked_div(units)
                    .unwrap_or(0)
            })
        });
        return (cpus, held.sum());
    }
    let r = &job.spec.res;
    let nodes = i128::from(r.min_nodes.max(1));
    let tasks = r.ntasks.map_or(nodes, |n| i128::from(n.max(1))).max(nodes);
    let cpus = tasks * i128::from(r.cpus_per_task.unwrap_or(1).max(1));
    let gpus = r.gres.iter().map(|g| {
        let part = match &*g.kind {
            "gpu" => WHOLE,
            "shard" => WHOLE / i128::from(SHARDS),
            _ => 0, // exhaustive-ok: matches resource kind string slice
        };
        let times = match g.per {
            Per::Node => nodes,
            Per::Task => tasks,
            Per::Job => 1,
        };
        part * i128::from(g.count) * times
    });
    (cpus, gpus.sum())
}

/// What a job takes within `time`: GPU and CPU time in milliseconds.
fn cost(core: &Core, job: &Job, time: Span) -> (i128, i128) {
    let (cpus, gpu) = rate(core, job);
    let ms = i128::from(time.0.max(0));
    (ms * gpu / WHOLE, ms * cpus)
}

/// Is the scope, or one around it, over.
fn over(scopes: &BTreeMap<Name, Book>, uid: u32, path: &str) -> bool {
    let ended = |p: &str| {
        let book = scopes.get(&(uid, p.to_owned()));
        book.is_some_and(|b| b.ended.is_some())
    };
    outwards(path).any(ended)
}

impl Books {
    fn around<'a>(&'a self, uid: u32, path: &'a str) -> impl Iterator<Item = (&'a str, &'a Book)> {
        outwards(path).filter_map(move |p| Some((p, self.scopes.get(&(uid, p.to_owned()))?)))
    }

    fn attended(&self, uid: u32, path: &str) -> bool {
        let here = self.here.values();
        here.into_iter()
            .any(|(u, paths)| *u == uid && paths.iter().any(|p| p == path))
    }

    /// True if a scope is there, and neither it nor one around it is over.
    pub(super) fn is_open(&self, uid: u32, path: &str) -> bool {
        self.scopes.contains_key(&(uid, path.to_owned())) && !over(&self.scopes, uid, path)
    }

    /// Scopes that are open, by user, for the clients to pick from.
    pub(super) fn open_scopes(&self) -> impl Iterator<Item = (u32, &str)> {
        let all = self.scopes.iter();
        all.filter(|((uid, path), _)| !over(&self.scopes, *uid, path))
            .map(|((uid, path), _)| (*uid, path.as_str()))
    }

    /// Open scopes in which nothing starts.
    pub(super) fn stopped_scopes(&self) -> impl Iterator<Item = (u32, &str)> {
        self.open_scopes().filter(|(uid, path)| {
            let book = self.scopes.get(&(*uid, (*path).to_owned()));
            book.is_some_and(|b| b.stopped)
        })
    }

    // --- what the log says ------------------------------------------------------------

    /// Requeue clears the producer's labels. A consumer already queued on a successful
    /// outcome can still start after the next attempt has ended and been purged.
    pub(super) fn before_requeue(&mut self, st: &State, event: &Event) {
        if let Event::Requeued { run, .. } = event
            && let Some(job) = st.jobs.get(run.job)
            && job.state == JobState::Completed
            && job.end.is_some()
            && outcome::of(&job.spec.labels).next().is_some()
        {
            self.outcomes
                .entry(run.job)
                .or_default()
                .push((st.next_job, job.spec.labels.clone()));
        }
    }

    pub(super) fn previously_met(
        &self,
        producer: JobId,
        consumer: JobId,
        conditions: &[Condition],
    ) -> bool {
        self.outcomes.get(&producer).is_some_and(|attempts| {
            attempts.iter().any(|(next, labels)| {
                consumer.0 < *next && conditions.iter().all(|c| c.holds(labels))
            })
        })
    }

    /// Writes an event down. `is_over` says whether all of a job has ended by itself, which its
    /// nodes may not have been able to tell yet.
    pub(super) fn record(
        &mut self,
        st: &State,
        event: &Event,
        kept: Option<Span>,
        is_over: impl Fn(&Job) -> bool,
    ) {
        match event {
            Event::ScopeOpened {
                uid,
                path,
                limits,
                at,
            } => {
                let book = Book {
                    limits: (**limits).clone(),
                    opened: *at,
                    ended: None,
                    spent: Cost::default(),
                    in_a_row: 0,
                    last: None,
                    stopped: false,
                    recent: VecDeque::new(),
                    seen: *at,
                    winner: None,
                    finishing: BTreeSet::new(),
                };
                self.scopes.insert((*uid, path.clone()), book);
            }
            Event::ScopeEnded { uid, path, why, at } => {
                let finishing = (st.jobs.iter())
                    .filter(|j| j.end.is_none() && in_scope(j, *uid, path))
                    // Its script is over, or its `salloc` has given it back.
                    .filter(|j| {
                        let cause = j.ending.as_ref().map(|e| e.cause);
                        matches!(cause, Some(EndCause::Done | EndCause::Released(_))) || is_over(j)
                    })
                    .map(|j| j.id)
                    .collect();
                if let Some(book) = self.scopes.get_mut(&(*uid, path.clone())) {
                    book.ended = Some((*why, *at));
                    book.finishing = finishing;
                }
            }
            Event::ScopeResumed { uid, path } => {
                if let Some(book) = self.scopes.get_mut(&(*uid, path.clone())) {
                    (book.stopped, book.in_a_row, book.last) = (false, 0, None);
                }
            }
            Event::ScopesForgotten { uid, paths } => {
                for path in paths {
                    self.scopes.remove(&(*uid, path.clone()));
                }
            }
            Event::ScopeSpent { job, cost } => {
                let Some(job) = st.jobs.get(*job) else {
                    return;
                };
                let Some(path) = &job.spec.scope else {
                    return;
                };
                for path in outwards(path) {
                    if let Some(book) = self.scopes.get_mut(&(job.spec.cred.uid, path.into())) {
                        book.spent = book.spent.plus(*cost);
                    }
                }
            }
            Event::Changed {
                job,
                change: JobChange::Limit(limit),
                ..
            } => {
                self.asked.insert(*job, *limit);
            }
            Event::Submitted {
                first,
                spec,
                tasks,
                limit,
                at,
                ..
            } => {
                let count = tasks.len().max(1) as u32;
                let ids = (first.0..first.0 + count).map(JobId);
                self.asked.extend(ids.map(|id| (id, *limit)));
                let uid = spec.cred.uid;
                if let Some(key) = &spec.key {
                    let count = tasks.len().max(1) as u32;
                    let holder = Holder {
                        jobs: (first.0..first.0 + count).map(JobId).collect(),
                        void: BTreeSet::new(),
                        until: kept.map(|kept| *at + kept),
                    };
                    self.keys.insert((uid, key.clone()), holder);
                }
                for path in spec.scope.iter().flat_map(|p| outwards(p)) {
                    if let Some(book) = self.scopes.get_mut(&(uid, path.into()))
                        && book.limits.rate.is_some()
                    {
                        while book.recent.pop_front_if(|t| t.0 <= at.0 - MINUTE).is_some() {}
                        book.recent.push_back(*at);
                    }
                }
            }
            Event::Finished {
                run, state, exit, ..
            } => self.noted(st, run.job, *state, *exit),
            Event::Undone { run, at } => self.taken_back(st, run.job, kept.map(|kept| *at + kept)),
            _ => {}
        }
    }

    /// A cancellation was taken back: the job has its key again, unless somebody submitted
    /// with it meanwhile. `until` is how long a key that was given up lasts from now.
    fn taken_back(&mut self, st: &State, id: JobId, until: Option<Time>) {
        let Some(job) = st.jobs.get(id) else {
            return;
        };
        let Some(key) = &job.spec.key else {
            return;
        };
        let name = (job.spec.cred.uid, key.clone());
        if let Some(holder) = self.keys.get_mut(&name) {
            let given_up = holder.jobs.iter().all(|j| holder.void.contains(j));
            if holder.jobs.contains(&id) {
                holder.void.remove(&id);
                if given_up {
                    holder.until = until;
                }
                return;
            }
            if !given_up {
                return;
            }
        }
        let first = job.array.map_or(job.id, |a| a.base);
        let jobs: Vec<JobId> = st
            .array_ids(first)
            .unwrap_or(first.0..first.0 + 1)
            .map(JobId)
            .collect();
        let others = jobs.iter().copied().filter(|j| *j != id);
        let void = others.filter(|j| is_void(st, *j)).collect();
        self.keys.insert(name, Holder { jobs, void, until });
    }

    /// A job is over: its key, and what its scopes make of it.
    fn noted(&mut self, st: &State, id: JobId, state: JobState, exit: Exit) {
        let Some(job) = st.jobs.get(id) else {
            return;
        };
        let uid = job.spec.cred.uid;
        if let Some(key) = &job.spec.key
            && !has_result(state)
            && let Some(holder) = self.keys.get_mut(&(uid, key.clone()))
            && holder.jobs.contains(&id)
        {
            holder.void.insert(id);
        }
        let Some(path) = &job.spec.scope else {
            return;
        };
        let failure = matches!(
            state,
            JobState::Failed | JobState::Timeout | JobState::OutOfMemory
        )
        .then(|| (job.spec.script, job.spec.argv.clone(), state, exit));
        for path in outwards(path) {
            let Some(book) = self.scopes.get_mut(&(uid, path.into())) else {
                continue;
            };
            if state == JobState::Completed {
                (book.in_a_row, book.last) = (0, None);
            } else if let Some(failure) = &failure {
                let again = book.last.as_ref() == Some(failure);
                book.in_a_row = if again { book.in_a_row + 1 } else { 1 };
                book.last = Some(failure.clone());
                book.stopped |= book.limits.failures.is_some_and(|n| book.in_a_row >= n);
            }
        }
        let own = (uid, path.clone());
        let open = !over(&self.scopes, uid, path);
        if let Some(book) = self.scopes.get_mut(&own)
            && state == JobState::Completed
            && open
        {
            // Simulated measurements are small integers or absent. Check them
            // here independently of the controller's decision to close a race.
            let wins = match &book.limits.race {
                Race::None => false,
                Race::FirstSuccess => true,
                Race::FirstMatch(tests) => tests.iter().all(|c| c.holds(&job.spec.labels)),
            };
            if wins {
                book.winner = book.winner.or(Some(id));
            }
        }
    }

    // --- what happens around it -------------------------------------------------------

    /// A new controller knows nobody, and counts submissions anew.
    pub(super) fn restart(&mut self, st: &State, now: Time) {
        self.started = now;
        self.here.clear();
        self.waiting.clear();
        self.alone = (st.jobs.iter())
            .filter(|j| j.end.is_none() && j.spec.tied)
            .map(|j| (j.id, now + GRACE))
            .collect();
        for book in self.scopes.values_mut() {
            book.recent.clear();
        }
    }

    /// A connection went into a scope. `job` is the job that whoever it is runs in.
    pub(super) fn entered(
        &mut self,
        st: &State,
        conn: ConnId,
        uid: u32,
        path: &str,
        job: Option<JobId>,
    ) {
        let own = job
            .and_then(|id| st.jobs.get(id))
            .filter(|j| j.spec.cred.uid == uid)
            .and_then(|j| j.spec.scope.as_deref());
        let others = outwards(path).filter(|p| own.is_none_or(|own| !is_within(own, p)));
        let others = others.map(str::to_owned).collect();
        self.here.insert(conn, (uid, others));
    }

    pub(super) fn closed(&mut self, st: &State, conn: ConnId, now: Time) {
        let (uid, paths) = self.here.remove(&conn).unwrap_or_default();
        for path in paths {
            if let Some(book) = self.scopes.get_mut(&(uid, path)) {
                book.seen = book.seen.max(now);
            }
        }
        for (job, conns) in &mut self.waiting {
            if conns.remove(&conn)
                && conns.is_empty()
                && st.jobs.get(*job).is_some_and(|j| j.spec.tied)
            {
                self.alone.insert(*job, now);
            }
        }
    }

    /// What the controller answered to a request of this connection.
    pub(super) fn answered(
        &mut self,
        st: &State,
        conn: ConnId,
        uid: u32,
        request: &Request,
        reply: &Reply,
        now: Time,
    ) -> Result<(), String> {
        let waits = match (request, reply) {
            (Request::Submit(spec), Reply::Submitted { job, known, .. }) => {
                if *known {
                    let key = spec.key.clone().unwrap_or_default();
                    let holder = self.keys.get(&(uid, key.clone()));
                    if holder.is_some_and(|h| h.jobs.first() != Some(job) || h.is_over(st, now)) {
                        return Err(format!(
                            "key {key:?} is answered with job {job}: {holder:?}"
                        ));
                    }
                }
                let open = st.jobs.get(*job).is_some_and(|j| j.end.is_none());
                (spec.tied && open).then_some(*job)
            }
            (Request::Watch(job) | Request::Reattach(job), Reply::Event(news)) => {
                (!matches!(news, JobEvent::Finished(_))).then_some(*job)
            }
            _ => None,
        };
        if let Some(job) = waits {
            self.waiting.entry(job).or_default().insert(conn);
            self.alone.remove(&job);
        }
        Ok(())
    }
}
