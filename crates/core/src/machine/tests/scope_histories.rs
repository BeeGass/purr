//! Random histories of scopes, checked against books that share no code with the controller.

use std::collections::BTreeMap;

use proptest::prelude::*;

use super::*;
use crate::scope::{Limits, is_within};
use crate::view::ScopeFilter;

const COMMANDS: [&str; 2] = ["build", "test"];

#[derive(Clone, Debug)]
enum Op {
    /// Opens a scope in the n-th one, or at the top.
    Open(usize, Limits),
    /// Submits a job to the n-th scope: CPUs, minutes, command.
    Submit(usize, u32, i64, usize),
    /// The n-th job that runs ends with this exit code.
    End(usize, u8),
    Cancel(usize),
    /// A connection goes into the n-th scope.
    Enter(u64, usize),
    Close(u64),
    Stop(usize),
    Resume(usize),
    Wait(i64),
    Restart,
}

fn limits() -> impl Strategy<Value = Limits> {
    let some = |range: std::ops::Range<u32>| proptest::option::weighted(0.3, range);
    let lease = proptest::option::weighted(0.4, 5..300_i64);
    let first_wins = proptest::bool::weighted(0.15);
    let what = (
        some(20..2000),
        some(1..6),
        some(1..5),
        some(1..4),
        lease,
        first_wins,
    );
    what.prop_map(|(cpu, jobs, rate, failures, lease, first_wins)| Limits {
        cpu: cpu.map(|mins| Span::from_mins(mins.into())),
        jobs,
        rate,
        failures,
        lease: lease.map(Span::from_secs),
        race: first_wins.into(),
        ..Limits::default()
    })
}

fn op() -> impl Strategy<Value = Op> {
    let n = || any::<usize>();
    prop_oneof![
        3 => (n(), limits()).prop_map(|(at, limits)| Op::Open(at, limits)),
        9 => (n(), 1..20_u32, 1..90_i64, 0..COMMANDS.len())
            .prop_map(|(at, cpus, mins, what)| Op::Submit(at, cpus, mins, what)),
        8 => (n(), 0..3_u8).prop_map(|(at, code)| Op::End(at, code)),
        1 => n().prop_map(Op::Cancel),
        2 => (0..3_u64, n()).prop_map(|(conn, at)| Op::Enter(conn, at)),
        1 => (0..3_u64).prop_map(Op::Close),
        1 => n().prop_map(Op::Stop),
        1 => n().prop_map(Op::Resume),
        5 => (1..100_i64).prop_map(Op::Wait),
        1 => Just(Op::Restart),
    ]
}

/// What the books say about a scope.
#[derive(Clone, Debug, Default)]
struct Page {
    limits: Limits,
    /// Milliseconds: when somebody was there last, and since when it is over.
    seen: i64,
    over: Option<i64>,
    /// When jobs were submitted.
    recent: Vec<i64>,
    /// The same failure so many times in a row: command and exit code.
    failure: Option<(usize, u8)>,
    in_a_row: u32,
    /// Until somebody resumes it.
    stopped: bool,
    /// CPU milliseconds.
    spent: i64,
}

/// A job as the books know it: scope, CPUs asked for, milliseconds, command, and whether it was
/// cancelled.
#[derive(Clone, Debug)]
struct Entry {
    path: String,
    cpus: u32,
    limit: i64,
    command: usize,
    over: bool,
}

#[derive(Default)]
struct Books {
    scopes: BTreeMap<String, Page>,
    jobs: BTreeMap<JobId, Entry>,
    here: BTreeMap<u64, String>,
}

impl Books {
    fn path(&self, n: usize) -> Option<String> {
        let count = self.scopes.len();
        (count > 0).then(|| self.scopes.keys().nth(n % count).unwrap().clone())
    }

    /// The scope and all around it.
    fn around<'a>(&'a self, path: &'a str) -> impl Iterator<Item = (&'a String, &'a Page)> {
        self.scopes.iter().filter(move |(p, _)| is_within(path, p))
    }

    /// What unfinished jobs in a scope may take, and how many there are.
    fn load(&self, w: &World, path: &str) -> (u32, i64) {
        let inside = |e: &&Entry| !e.over && is_within(&e.path, path);
        let mut sum = (0, 0);
        for (id, e) in self.jobs.iter().filter(|(_, e)| inside(e)) {
            // Whole cores, once it has some.
            let held = w
                .job(*id)
                .alloc
                .as_ref()
                .map_or(e.cpus, |_| e.cpus.next_multiple_of(2));
            sum = (sum.0 + 1, sum.1 + i64::from(held) * e.limit);
        }
        sum
    }

    /// Why a job may not be submitted; empty if it may.
    fn objections(&self, w: &World, path: &str, cpus: u32, limit: i64) -> Vec<ErrorCode> {
        let mut out = Vec::new();
        for (path, page) in self.around(path) {
            let most = &page.limits;
            let (jobs, promised) = self.load(w, path);
            let minute = page
                .recent
                .iter()
                .filter(|at| **at + 60_000 > w.now)
                .count();
            let cost = i64::from(cpus) * limit;
            let checks = [
                (page.over.is_some(), ErrorCode::ScopeEnded),
                (page.stopped, ErrorCode::ScopeStopped),
                (
                    most.rate.is_some_and(|m| minute >= m as usize),
                    ErrorCode::Rate,
                ),
                (most.jobs.is_some_and(|m| jobs >= m), ErrorCode::ScopeJobs),
                (
                    most.cpu.is_some_and(|m| page.spent + promised + cost > m.0),
                    ErrorCode::Budget,
                ),
            ];
            out.extend(checks.into_iter().filter(|c| c.0).map(|c| c.1));
        }
        out
    }

    fn end(&mut self, path: &str, now: i64) {
        for (inner, page) in &mut self.scopes {
            if is_within(inner, path) && page.over.is_none() {
                page.over = Some(now);
            }
        }
    }

    /// Notes which leases have run out, one after the other.
    fn leases(&mut self, now: i64) {
        let mut due: Vec<(i64, String)> = Vec::new();
        for (path, page) in &self.scopes {
            let there = self.here.values().any(|p| is_within(p, path));
            if let Some(lease) = page.limits.lease.filter(|_| !there) {
                due.push((page.seen + lease.0, path.clone()));
            }
        }
        due.sort();
        for (at, path) in due.into_iter().filter(|(at, _)| *at <= now) {
            self.end(&path, at);
        }
    }

    fn leave(&mut self, conn: u64, now: i64) {
        if let Some(gone) = self.here.remove(&conn) {
            for (path, page) in &mut self.scopes {
                if is_within(&gone, path) {
                    page.seen = now;
                }
            }
        }
    }

    /// Notes that a job is over: by itself with this code, or because somebody ended it.
    fn job_over(&mut self, w: &World, id: JobId, code: Option<u8>) {
        let entry = self.jobs.get_mut(&id).unwrap();
        entry.over = true;
        let (path, command) = (entry.path.clone(), entry.command);
        let job = w.job(id);
        let held = job.alloc.as_ref().map_or(0, |a| i64::from(a.cpus()));
        let took = job.start.map_or(0, |at| w.now - at.0) * held;
        for (outer, page) in &mut self.scopes {
            if !is_within(&path, outer) {
                continue;
            }
            page.spent += took;
            match code {
                Some(0) => (page.failure, page.in_a_row) = (None, 0),
                Some(code) if page.failure == Some((command, code)) => page.in_a_row += 1,
                Some(code) => (page.failure, page.in_a_row) = (Some((command, code)), 1),
                None => {}
            }
            page.stopped |= page.limits.failures == Some(page.in_a_row);
        }
        if code == Some(0) && self.scopes[&path].limits.race == crate::scope::Race::FirstSuccess {
            self.end(&path, w.now);
        }
    }

    /// Notes jobs that were cancelled before they had anything.
    fn swept(&mut self, w: &World) {
        for (id, e) in self.jobs.iter_mut().filter(|(_, e)| !e.over) {
            let job = w.job(*id);
            e.over = job.end.is_some();
            assert!(!e.over || job.state == JobState::Cancelled, "{job:?}");
        }
    }

    /// Compares the books with what the controller says.
    fn compare(&self, w: &World) -> Result<(), TestCaseError> {
        let views = w.core.scopes(&ScopeFilter::default());
        for (path, page) in &self.scopes {
            let (jobs, promised) = self.load(w, path);
            let Some(view) = views.iter().find(|v| v.path == *path) else {
                let old = page.over.is_some_and(|at| at + 300_000 <= w.now);
                prop_assert!(old && jobs == 0, "{path} is forgotten: {page:?}");
                continue;
            };
            let over = view.scope.ended.map(|(_, at)| at.0);
            prop_assert_eq!(over, page.over, "{}: {:?}", path, view);
            prop_assert_eq!(view.pending + view.running, jobs, "{}", path);
            prop_assert_eq!(view.promised.cpu.0, promised, "{}", path);
            prop_assert_eq!(view.scope.spent.cpu.0, page.spent, "{}", path);
            prop_assert_eq!(view.scope.in_a_row, page.in_a_row, "{}", path);
        }
        for (id, e) in self.jobs.iter().filter(|(_, e)| !e.over) {
            let job = w.job(*id);
            let around: Vec<&Page> = self.around(&e.path).map(|(_, page)| page).collect();
            let ended = around.iter().any(|p| p.over.is_some());
            let stopped = around.iter().any(|p| p.stopped);
            if job.holds_resources() {
                prop_assert!(!ended || job.ending.is_some(), "{id} goes on");
            } else {
                prop_assert!(!ended, "{id} waits in a scope that is over");
                let waits = job.reason == Reason::ScopeStopped;
                prop_assert_eq!(waits, stopped, "{}: {:?}", id, job.reason);
            }
        }
        Ok(())
    }
}

impl World {
    fn unfinished(&self, runs: bool) -> Vec<JobId> {
        let jobs = self.core.state().jobs.iter();
        let wanted = jobs.filter(|j| j.end.is_none() && (!runs || j.holds_resources()));
        wanted.map(|j| j.id).collect()
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1500))]

    #[test]
    fn scopes_are_what_the_books_say(ops in proptest::collection::vec(op(), 1..80)) {
        let mut w = World::new();
        let mut books = Books::default();
        for (n, op) in ops.into_iter().enumerate() {
            match op {
                Op::Open(at, limits) => {
                    // At the top now and then.
                    let outer = books.path(at).filter(|p| !at.is_multiple_of(3) && p.len() < 20);
                    let path = outer.as_ref().map_or(format!("s{n}"), |o| format!("{o}/s{n}"));
                    let request = Request::OpenScope {
                        path: path.clone(),
                        limits: Box::new(limits.clone()),
                    };
                    let reply = w.ask(USER, request);
                    let over = outer.is_some_and(|o| books.scopes[&o].over.is_some());
                    prop_assert_eq!(reply == OK, !over);
                    if !over {
                        let page = Page { limits, seen: w.now, ..Page::default() };
                        books.scopes.insert(path, page);
                    }
                }
                Op::Submit(at, cpus, mins, command) => {
                    let Some(path) = books.path(at) else { continue };
                    let limit = mins * 60_000;
                    let objections = books.objections(&w, &path, cpus, limit);
                    let spec = JobSpec {
                        scope: Some(path.clone()),
                        argv: vec![COMMANDS[command].into()],
                        limit: Some(Span(limit)),
                        ..batch(cpus)
                    };
                    match w.ask(USER, Request::Submit(Box::new(spec))) {
                        Reply::Submitted { job, .. } => {
                            prop_assert!(objections.is_empty(), "accepted: {objections:?}");
                            let entry = Entry { path: path.clone(), cpus, limit, command, over: false };
                            books.jobs.insert(job, entry);
                            for (outer, page) in &mut books.scopes {
                                if is_within(&path, outer) {
                                    page.recent.push(w.now);
                                }
                            }
                        }
                        Reply::Refused(e) => {
                            let forgotten = e.code == ErrorCode::ScopeUnknown
                                && objections.contains(&ErrorCode::ScopeEnded);
                            prop_assert!(forgotten || objections.contains(&e.code), "{e:?}");
                        }
                        other => prop_assert!(false, "{other:?}"),
                    }
                }
                Op::End(n, code) => {
                    let running = w.unfinished(true);
                    let Some(id) = running.get(n % running.len().max(1)).copied() else { continue };
                    let ended = w.job(id).ending.is_some();
                    // The books need its start, which is gone from nowhere until it is purged.
                    books.job_over(&w, id, (!ended).then_some(code));
                    w.report(0, id, NodeEnd::Ended, code, 0);
                }
                Op::Cancel(n) => {
                    let all = w.unfinished(false);
                    let Some(id) = all.get(n % all.len().max(1)) else { continue };
                    w.ask(USER, cancel(*id));
                }
                Op::Enter(conn, at) => {
                    let Some(path) = books.path(at).filter(|p| books.scopes[p].over.is_none())
                    else { continue };
                    books.leave(conn, w.now);
                    books.here.insert(conn, path.clone());
                    w.input(Input::Entered { conn: ConnId(conn), uid: USER, path, job: None });
                }
                Op::Close(conn) => {
                    books.leave(conn, w.now);
                    w.input(Input::Closed(ConnId(conn)));
                }
                Op::Stop(at) => {
                    let Some(path) = books.path(at) else { continue };
                    let open = books.scopes[&path].over.is_none();
                    prop_assert_eq!(w.ask(USER, Request::EndScope(path.clone())) == OK, open);
                    books.end(&path, w.now);
                }
                Op::Resume(at) => {
                    let Some(path) = books.path(at) else { continue };
                    let page = books.scopes.get_mut(&path).unwrap();
                    let reply = w.ask(USER, Request::ResumeScope(path));
                    prop_assert_eq!(reply == OK, page.over.is_none());
                    if page.over.is_none() {
                        (page.stopped, page.in_a_row, page.failure) = (false, 0, None);
                    }
                }
                Op::Wait(secs) => w.wait(secs),
                Op::Restart => {
                    let state = w.core.state().clone();
                    let cfg = w.core.config().clone();
                    w.core = Core::new(cfg, state.clone(), Time(w.now));
                    (w.initial, w.log) = (state, Vec::new());
                    let runs: Vec<Run> =
                        w.unfinished(true).iter().map(|id| w.job(*id).run()).collect();
                    w.hello(0, &runs, Vec::new());
                    books.here.clear();
                    for page in books.scopes.values_mut() {
                        page.seen = w.now;
                        page.recent.clear();
                    }
                }
            }
            books.leases(w.now);
            books.swept(&w);
            books.compare(&w)?;
        }
    }
}
