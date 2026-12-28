//! Random histories of reservations, checked by asking for every single moment.

use std::collections::HashSet;

use proptest::prelude::*;

use super::*;
use crate::msg::ReserveSpec;
use crate::reserve::{Period, Reservation};

/// All times are multiples of this many milliseconds.
const UNIT: i64 = 30_000;

/// How long guests may take to leave, rounded up: `GraceTime` and two seconds.
const PATIENCE: i64 = 2 * UNIT;

const NODES: usize = 3;

#[derive(Clone, Debug)]
struct Plan {
    update: bool,
    /// From now on.
    from: i64,
    lasts: i64,
    every: Option<i64>,
    /// How many, or which.
    count: Option<u32>,
    nodes: [bool; NODES],
    maintenance: bool,
    overlap: bool,
    ignore_jobs: bool,
}

#[derive(Clone, Debug)]
enum Op {
    Reserve(usize, Plan),
    Unreserve(usize),
    /// Whole nodes: how many, for how long, in which reservation, and whether it is a guest.
    Submit(u32, i64, Option<usize>, bool),
    /// Moves the n-th job that waits.
    Move(usize, Option<usize>),
    /// The n-th job that runs is over.
    End(usize),
    Requeue(usize),
    Wait(i64),
    Restart,
}

fn plan() -> impl Strategy<Value = Plan> {
    let every = prop_oneof![
        Just(None),
        prop_oneof![Just(60), Just(90), Just(120)].prop_map(Some)
    ];
    let count = proptest::option::weighted(0.3, 1..4_u32);
    let flags = [0.2, 0.2, 0.2, 0.3].map(proptest::bool::weighted);
    let when = (-10..60_i64, 1..40_i64, every);
    (when, count, any::<[bool; NODES]>(), flags).prop_map(|(when, count, nodes, flags)| {
        let (from, lasts, every) = when;
        let [update, maintenance, overlap, ignore_jobs] = flags;
        Plan {
            update,
            from,
            lasts,
            every,
            count,
            nodes,
            maintenance,
            overlap,
            ignore_jobs,
        }
    })
}

fn op() -> impl Strategy<Value = Op> {
    let n = || any::<usize>();
    let name = || 0..3_usize;
    let into = || proptest::option::weighted(0.4, name());
    prop_oneof![
        4 => (name(), plan()).prop_map(|(name, plan)| Op::Reserve(name, plan)),
        1 => name().prop_map(Op::Unreserve),
        8 => (1..3_u32, 1..80_i64, into(), proptest::bool::weighted(0.25))
            .prop_map(|(nodes, units, into, guest)| Op::Submit(nodes, units, into, guest)),
        1 => (n(), into()).prop_map(|(at, into)| Op::Move(at, into)),
        3 => n().prop_map(Op::End),
        1 => n().prop_map(Op::Requeue),
        8 => (1..30_i64).prop_map(Op::Wait),
        1 => Just(Op::Restart),
    ]
}

fn name(n: usize) -> String {
    format!("r{n}")
}

fn covers(p: &Period, t: i64) -> bool {
    let since = t - p.from.0;
    since >= 0 && since % p.every.map_or(i64::MAX, |e| e.0) < (p.until - p.from).0
}

/// How much has to be left of a reservation for a run to start: a minute, or what it asks for if
/// that is less. One of a minute is used to its end.
fn enough(asked: i64, p: &Period) -> i64 {
    let short = (p.until - p.from).0 <= 60_000;
    asked.min(if short { 1000 } else { 60_000 })
}

/// True if a reservation covers any moment of this time.
fn touches(r: &Reservation, from: i64, until: i64) -> bool {
    (from..until)
        .step_by(UNIT as usize)
        .any(|t| covers(&r.period, t))
}

fn has(r: &Reservation, node: usize) -> bool {
    r.nodes.contains(&format!("n{node}"))
}

fn meet(a: &Reservation, b: &Reservation) -> bool {
    let same = (0..NODES).any(|n| has(a, n) && has(b, n));
    // All of them repeat after six hours at the latest, unless they come only once.
    let first = a.period.from.min(b.period.from).0;
    let last = a.period.until.max(b.period.until).0 + 2 * 360 * 2 * UNIT;
    same && (first..last)
        .step_by(UNIT as usize)
        .any(|t| covers(&a.period, t) && covers(&b.period, t))
}

struct Play {
    w: World,
    /// Runs that were looked at when they started.
    seen: HashSet<Run>,
    /// Runs that an administrator has put up with in a reservation.
    exempt: HashSet<(Run, String)>,
}

fn nodes_of(job: &Job) -> Vec<usize> {
    let all = job.alloc.iter().flat_map(|a| &a.nodes);
    all.map(|n| n.node.idx()).collect()
}

fn is_guest(job: &Job) -> bool {
    job.alloc.as_ref().is_some_and(|a| a.guest)
}

impl Play {
    fn new() -> Self {
        let mut cfg = config(NODES as u32);
        let mut spare = PartitionConfig::simple("spare", cfg.partitions[0].nodes.clone());
        (spare.sharing.spare, spare.default) = (true, false);
        cfg.partitions.push(spare);
        Self {
            w: World::with(cfg),
            seen: HashSet::new(),
            exempt: HashSet::new(),
        }
    }

    fn jobs(&self, wanted: impl Fn(&Job) -> bool) -> Vec<Job> {
        let jobs = self.w.core.state().jobs.iter();
        jobs.filter(|j| wanted(j)).map(|j| Job::clone(j)).collect()
    }

    fn running(&self) -> Vec<Job> {
        self.jobs(Job::holds_resources)
    }

    fn over(&mut self, job: &Job, end: NodeEnd) {
        for node in nodes_of(job) {
            self.w.report(node as u32, job.id, end, 0, 0);
        }
    }

    /// The nodes do at once what they are told, and end jobs at their limits.
    fn settle(&mut self) {
        loop {
            let now = self.w.now;
            let is_due = |j: &Job| j.start.is_some_and(|at| at.0 + j.limit.0 <= now);
            let due = self
                .running()
                .into_iter()
                .find(|j| j.ending.is_some() || is_due(j));
            let Some(job) = due else { return };
            let end = match job.ending.as_ref().map(|e| e.cause) {
                Some(EndCause::Yield) => {
                    assert!(is_guest(&job), "{} had to leave", job.id);
                    NodeEnd::Yielded
                }
                Some(_) => NodeEnd::Ended,
                None => NodeEnd::TimeLimit,
            };
            self.over(&job, end);
        }
    }

    /// What is in the way of a reservation, by looking at every moment.
    fn objections(&self, new: &Reservation, plan: &Plan, node: usize) -> bool {
        let others = self.w.core.state().reservations.values();
        let only_here = Reservation {
            nodes: vec![format!("n{node}")],
            ..new.clone()
        };
        let clash = |r: &Reservation| r.name != new.name && !r.maintenance && meet(r, &only_here);
        let stays = |j: &Job| {
            let own = j.spec.res.reservation.as_ref() == Some(&new.name);
            let end = j.start.unwrap().0 + j.limit.0;
            nodes_of(j).contains(&node) && !is_guest(j) && !own && end > new.period.from.0
        };
        !(plan.overlap || new.maintenance) && others.clone().any(clash)
            || !plan.ignore_jobs && self.running().iter().any(stays)
    }

    fn reserve(&mut self, n: usize, plan: &Plan) -> Result<(), TestCaseError> {
        let from = self.w.now + plan.from * UNIT;
        let nodes = || (0..NODES).filter(|n| plan.nodes[*n]);
        let spec = ReserveSpec {
            name: Some(name(n)),
            update: plan.update,
            start: Some(Time(from)),
            duration: Some(Span(plan.lasts * UNIT)),
            every: Some(plan.every.map(|e| Span(e * UNIT))),
            count: plan.count,
            nodes: plan
                .count
                .is_none()
                .then(|| nodes().map(|n| format!("n{n}")).collect()),
            uids: Some(vec![USER]),
            maintenance: Some(plan.maintenance),
            overlap: plan.overlap,
            ignore_jobs: plan.ignore_jobs,
            ..ReserveSpec::default()
        };
        let known = self.w.core.state().reservations.contains_key(&name(n));
        let new = Reservation {
            name: name(n),
            period: Period {
                from: Time(from),
                until: Time(from + plan.lasts * UNIT),
                every: plan.every.map(|e| Span(e * UNIT)),
            },
            nodes: Vec::new(),
            uids: vec![USER],
            gids: Vec::new(),
            maintenance: plan.maintenance,
            licenses: Vec::new(),
            ..Reservation::default()
        };
        let free: Vec<usize> = (0..NODES)
            .filter(|n| !self.objections(&new, plan, *n))
            .collect();
        let suits = match plan.count {
            Some(count) => free.len() >= count as usize,
            None => nodes().next().is_some() && nodes().all(|n| free.contains(&n)),
        };
        let running = self.running();
        let reply = self.w.ask(ROOT, Request::Reserve(Box::new(spec)));
        let fine = known == plan.update && new.period.until.0 > self.w.now && suits;
        prop_assert_eq!(reply == Reply::Reserved(name(n)), fine, "{:?}", reply);
        if fine {
            let r = &self.w.core.state().reservations[&name(n)];
            prop_assert!((0..NODES).filter(|n| has(r, *n)).all(|n| free.contains(&n)));
            self.exempt.retain(|(_, of)| *of != name(n));
            if plan.ignore_jobs {
                let owners = running.iter().filter(|j| !is_guest(j));
                self.exempt.extend(owners.map(|j| (j.run(), name(n))));
            }
        }
        Ok(())
    }

    fn check(&mut self) -> Result<(), TestCaseError> {
        let now = self.w.now;
        let table: Vec<Reservation> = self.w.core.state().reservations.values().cloned().collect();
        for r in &table {
            prop_assert!(
                r.period.every.is_some() || r.period.until.0 > now,
                "over: {r:?}"
            );
        }
        let running = self.running();
        for job in &running {
            let run = job.run();
            let is_new = self.seen.insert(run);
            let own = job.spec.res.reservation.as_ref();
            let nodes = nodes_of(job);
            let start = job.start.unwrap().0;
            let end = start + if is_guest(job) { 2 * UNIT } else { job.limit.0 };
            for r in table.iter().filter(|r| Some(&r.name) != own) {
                let here = nodes.iter().any(|n| has(r, *n));
                if !here || self.exempt.contains(&(run, r.name.clone())) {
                    continue;
                }
                prop_assert!(!covers(&r.period, now), "{run} is in the way of {r:?}");
                let met = is_new && touches(r, start, end);
                prop_assert!(!met, "{run} has started in the way of {r:?}");
            }
            if let Some(name) = own.filter(|_| is_new) {
                let r = table.iter().find(|r| r.name == *name);
                prop_assert!(r.is_some(), "{run} has started without {name}");
                let r = r.unwrap();
                let left = (start..)
                    .step_by(UNIT as usize)
                    .take_while(|t| covers(&r.period, *t));
                let left = left.count() as i64 * UNIT;
                let asked = job.uncut.unwrap_or(job.limit).0;
                let enough = enough(asked, &r.period);
                prop_assert!(nodes.iter().all(|n| has(r, *n)), "{run} is not on {r:?}");
                prop_assert!(left >= enough, "{run} has only {left} of {r:?}");
                prop_assert_eq!(job.limit.0, asked.min(left), "{} in {:?}", run, r);
            }
        }
        let waiting = self.jobs(|j| j.end.is_none() && !j.holds_resources());
        for job in &waiting {
            let own = job.spec.res.reservation.as_ref();
            let gone = own.is_some_and(|name| table.iter().all(|r| r.name != *name));
            let says = job.reason == Reason::ReservationDeleted;
            prop_assert_eq!(gone, says, "{}: {:?}", job.id, job.reason);
        }
        // With several, one may have to wait for the plans of another.
        if let [job] = &waiting[..] {
            let runs = self.could_run(job, &table, &running);
            prop_assert!(!runs, "{} could run: {:?}", job.id, job.reason);
        }
        Ok(())
    }

    /// Whether the only job that waits could start.
    fn could_run(&self, job: &Job, table: &[Reservation], running: &[Job]) -> bool {
        let now = self.w.now;
        let guest = job.spec.partitions == ["spare"];
        let own = job.spec.res.reservation.as_ref();
        let own = own.map(|name| table.iter().find(|r| r.name == *name));
        let left = match own {
            None => i64::MAX,
            Some(None) => return false,
            Some(Some(r)) => {
                let left = (now..)
                    .step_by(UNIT as usize)
                    .take_while(|t| covers(&r.period, *t));
                let left = left.count() as i64 * UNIT;
                if left < enough(job.limit.0, &r.period) {
                    return false;
                }
                left
            }
        };
        let stays = if guest { 2 * UNIT } else { job.limit.0 };
        let good = |node: usize, more: i64| {
            let there = |j: &&Job| nodes_of(j).contains(&node);
            let taken = running
                .iter()
                .filter(there)
                .any(|j| guest || more == 0 || !is_guest(j));
            let end = now + (stays + more).min(left);
            let kept = |r: &Reservation| {
                let is_own = own.flatten().is_some_and(|o| o.name == r.name);
                !is_own && has(r, node) && touches(r, now, end)
            };
            !taken && own.flatten().is_none_or(|r| has(r, node)) && !table.iter().any(kept)
        };
        let count = |more| (0..NODES).filter(|n| good(*n, more)).count() as u32;
        let wanted = job.spec.res.min_nodes;
        count(0) >= wanted || !guest && count(PATIENCE) >= wanted
    }

    fn step(&mut self, op: Op) -> Result<(), TestCaseError> {
        let pick = |all: Vec<Job>, n: usize| {
            let count = all.len().max(1);
            all.into_iter().nth(n % count)
        };
        match op {
            Op::Reserve(n, plan) => self.reserve(n, &plan)?,
            Op::Unreserve(n) => {
                let known = self.w.core.state().reservations.contains_key(&name(n));
                let own = |j: &Job| j.spec.res.reservation == Some(name(n));
                let used = self.running().iter().any(own);
                let reply = self.w.ask(ROOT, Request::Unreserve(name(n)));
                prop_assert_eq!(reply == OK, known && !used);
            }
            Op::Submit(nodes, units, into, guest) => {
                let mut spec = JobSpec {
                    limit: Some(Span(units * UNIT)),
                    ..batch(32)
                };
                spec.partitions = vec![if guest { "spare" } else { "main" }.into()];
                (spec.res.min_nodes, spec.res.max_nodes) = (nodes, Some(nodes));
                (spec.res.ntasks, spec.res.reservation) = (Some(nodes), into.map(name));
                let table = &self.w.core.state().reservations;
                let room = into.map(|n| table.get(&name(n)).map_or(0, |r| r.nodes.len()));
                let fine = room.is_none_or(|room| room >= nodes as usize);
                let reply = self.w.ask(USER, Request::Submit(Box::new(spec)));
                let accepted = matches!(reply, Reply::Submitted { .. });
                prop_assert_eq!(accepted, fine, "{:?}", reply);
            }
            Op::Move(n, into) => {
                let waiting = self.jobs(|j| j.end.is_none() && !j.holds_resources());
                let Some(job) = pick(waiting, n) else {
                    return Ok(());
                };
                let changes = vec![JobChange::Reservation(into.map(name))];
                let jobs = JobSel::job(job.id);
                self.w.ask(USER, Request::Update { jobs, changes });
            }
            Op::End(n) => {
                if let Some(job) = pick(self.running(), n) {
                    self.over(&job, NodeEnd::Ended);
                }
            }
            Op::Requeue(n) => {
                let Some(job) = pick(self.running(), n) else {
                    return Ok(());
                };
                let jobs = sel(job.id);
                let (hold, incomplete) = (false, false);
                self.w.ask(
                    USER,
                    Request::Requeue {
                        jobs,
                        hold,
                        incomplete,
                    },
                );
            }
            Op::Wait(units) => {
                for _ in 1..units {
                    self.w.wait(UNIT / 1000);
                    self.settle();
                    self.check()?;
                }
                self.w.wait(UNIT / 1000);
            }
            Op::Restart => {
                let state = self.w.core.state().clone();
                let cfg = self.w.core.config().clone();
                self.w.core = Core::new(cfg, state.clone(), Time(self.w.now));
                (self.w.initial, self.w.log) = (state, Vec::new());
                let running = self.running();
                for node in 0..NODES {
                    let here = running.iter().filter(|j| nodes_of(j).contains(&node));
                    let runs: Vec<Run> = here.map(Job::run).collect();
                    self.w.hello(node as u32, &runs, Vec::new());
                }
            }
        }
        self.settle();
        self.check()
    }
}

proptest! {
    #[test]
    fn reservations_are_kept(ops in proptest::collection::vec(op(), 1..40)) {
        let mut play = Play::new();
        for op in ops {
            play.step(op)?;
        }
    }
}
