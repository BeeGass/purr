//! Threads that answer the large questions from snapshots, so that they never delay
//! scheduling. Users take turns, so that one who asks much waits behind their own
//! questions, and nobody else waits behind them.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use purr_core::msg::{ApiError, ErrorCode, Reply};
use purr_core::state::JobTable;
use purr_core::view::accounting::ReportFilter;
use purr_core::view::{Answer, HistoryFilter, JobFilter};
use purr_net::poll::Waker;
use purr_net::{MAX_FRAME, ServerMsg};
use purr_store::History;

use crate::query::{self, Context};
use crate::report::{self, Snapshot};
use crate::sight::Viewer;

/// Two, so that a long search of the history does not hold up a listing of the queue.
const THREADS: usize = 2;

/// Why an answer that no frame can hold is not given.
pub(crate) const TOO_MUCH: &str = "too many jobs to answer at once; ask for fewer";

pub(crate) enum Question {
    Jobs(JobFilter),
    History(HistoryFilter, History),
    Report(ReportFilter, History, Box<Snapshot>),
}

pub(crate) struct Work {
    pub(crate) conn: u64,
    /// Whose turn it takes.
    pub(crate) user: u32,
    /// The commit that must be durable before the answer may be given.
    pub(crate) ticket: u64,
    pub(crate) context: Context,
    pub(crate) jobs: JobTable,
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
    waiting: VecDeque<(u32, VecDeque<T>)>,
    /// How much of each user's is being done.
    busy: HashMap<u32, usize>,
    closed: bool,
}

impl<T> Default for Line<T> {
    fn default() -> Self {
        Self {
            waiting: VecDeque::new(),
            busy: HashMap::new(),
            closed: false,
        }
    }
}

impl<T> Line<T> {
    fn push(&mut self, user: u32, work: T) {
        match self.waiting.iter_mut().find(|(u, _)| *u == user) {
            Some((_, theirs)) => theirs.push_back(work),
            None => self.waiting.push_back((user, VecDeque::from([work]))),
        }
    }

    /// The next thing to do, and whose it is: of the first user in line who has nothing being
    /// done, or else of the first in line. That user goes to the end of the line.
    fn pop(&mut self) -> Option<(u32, T)> {
        let idle = self
            .waiting
            .iter()
            .position(|(user, _)| !self.busy.contains_key(user));
        let (user, mut theirs) = self.waiting.remove(idle.unwrap_or(0))?;
        let work = theirs.pop_front()?;
        if !theirs.is_empty() {
            self.waiting.push_back((user, theirs));
        }
        *self.busy.entry(user).or_default() += 1;
        Some((user, work))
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
    done: Receiver<Answered>,
    threads: Vec<JoinHandle<()>>,
}

/// What one thread does until the controller ends.
fn read(shared: &Shared, outbox: &Sender<Answered>, waker: &Waker) {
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
        let (outbox, done) = channel();
        let mut threads = Vec::with_capacity(THREADS);
        for _ in 0..THREADS {
            let (line, outbox, waker) = (Arc::clone(&line), outbox.clone(), waker.clone());
            let thread = std::thread::Builder::new().name("reader".into());
            threads.push(thread.spawn(move || read(&line, &outbox, &waker))?);
        }
        Ok(Self {
            line,
            done,
            threads,
        })
    }

    pub(crate) fn ask(&self, work: Work) {
        let (line, more) = &*self.line;
        locked(line).push(work.user, work);
        more.notify_one();
    }

    pub(crate) fn answers(&self) -> impl Iterator<Item = Answered> + '_ {
        self.done.try_iter()
    }
}

impl Drop for Readers {
    fn drop(&mut self) {
        let (line, more) = &*self.line;
        locked(line).closed = true;
        more.notify_all();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

fn answer(work: Work) -> Answered {
    let started = Instant::now();
    let brief = matches!(&work.question, Question::Jobs(filter) if filter.brief);
    let viewer = work.viewer;
    let (answer, kind, mut failure) = match work.question {
        Question::Jobs(filter) => {
            let view = query::jobs(work.context, work.jobs.iter(), &filter, &viewer);
            (ServerMsg::Answer(Answer::Jobs(view)), "query jobs", None)
        }
        Question::History(filter, history) => {
            // The ends of the outputs come only with jobs that are asked for by id, and
            // no more is read than a frame could hold.
            let tails = !filter.jobs.is_empty();
            let names = &work.context.layout.names;
            match history.query_within(&filter, names, MAX_FRAME, tails) {
                Ok(Some(records)) => {
                    let view = query::history(work.context, &work.jobs, records, &filter, &viewer);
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
        Question::Report(filter, history, snapshot) => {
            match report::report(&snapshot, &work.jobs, &history, &filter, &viewer) {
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
    let mut encode = || purr_net::encode_within(&answer, &mut frame, MAX_FRAME);
    let fits = if brief {
        purr_core::spec::brief(encode)
    } else {
        encode()
    };
    if !fits {
        purr_net::encode(&refused(TOO_MUCH.into()), &mut frame);
        failure = Some(TOO_MUCH.into());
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
    fn users_take_turns_and_nobody_takes_both_threads_from_another() {
        let mut line = Line::default();
        line.push(1, "a1");
        line.push(1, "a2");
        assert_eq!(line.pop(), Some((1, "a1")));
        // A thread is free while the first user's question is being answered: it takes the
        // other's, though the first was in line before them.
        line.push(2, "b1");
        line.push(2, "b2");
        assert_eq!(line.pop(), Some((2, "b1")));
        line.done(1);
        line.done(2);
        // Both idle: in turns.
        assert_eq!(line.pop(), Some((1, "a2")));
        assert_eq!(line.pop(), Some((2, "b2")));
        assert_eq!(line.pop(), None);
    }
}
