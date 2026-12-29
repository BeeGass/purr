//! Random histories of owners and guests. A book-keeper says who holds what, and the scheduler
//! without guests says when each owner must get its place.

use std::collections::{BTreeMap, BTreeSet};

use proptest::prelude::*;

use super::*;
use crate::job::NodeAlloc;

fn wish() -> impl Strategy<Value = Wish> {
    let part = prop_oneof![2 => Just(MAIN), 2 => Just(LENDING), 3 => Just(SPARE)];
    let gpus = prop_oneof![
        3 => Just(Ok(0)),
        1 => (1..=DEVICES as u32).prop_map(Ok),
        4 => (1..=UNITS).prop_map(Err),
    ];
    let exclusive = proptest::bool::weighted(0.1);
    let mem = prop_oneof![4 => 1..10_u64, 1 => 10..49_u64];
    let what = (
        part,
        1..=NODES,
        1..33_u32,
        mem,
        gpus,
        exclusive,
        1..2000_i64,
    );
    what.prop_map(|(part, nodes, cpus, mem_gb, gpus, exclusive, limit)| Wish {
        part,
        nodes,
        cpus,
        mem_gb,
        gpus,
        exclusive,
        limit,
    })
}

#[derive(Clone, Debug)]
enum Op {
    Submit(Wish),
    /// The n-th running job ends.
    Finish(usize),
    /// The n-th guest that was told to leave is gone.
    Left(usize),
    /// The n-th job that waits is cancelled.
    Cancel(usize),
    /// Time passes, and owners that reach their limit end.
    Wait(i64),
    /// What a node measured on each device: units for guests, and whether they may compute.
    Measured(u32, [(u32, bool); DEVICES]),
}

/// An event, and whether the pass after it begins at the head of the queue in any case.
fn op() -> impl Strategy<Value = (Op, bool)> {
    let offer = || (0..90_u32, proptest::bool::weighted(0.7));
    let op = prop_oneof![
        8 => wish().prop_map(Op::Submit),
        2 => any::<usize>().prop_map(Op::Finish),
        3 => any::<usize>().prop_map(Op::Left),
        1 => any::<usize>().prop_map(Op::Cancel),
        1 => (1..800_i64).prop_map(Op::Wait),
        2 => (0..NODES, [offer(), offer()]).prop_map(|(n, o)| Op::Measured(n, o)),
    ];
    (op, proptest::bool::weighted(0.8))
}

/// Who runs where, as seen from outside.
#[derive(Clone, Debug, Default)]
struct Books {
    /// The wish, when it is over, and what it got.
    owners: BTreeMap<JobId, (Wish, i64, Alloc)>,
    guests: BTreeMap<JobId, (Wish, i64, Alloc)>,
    leaving: BTreeSet<JobId>,
    /// The number of the owner each guest was told to leave for.
    told: BTreeMap<JobId, u64>,
    offers: [[(u32, bool); DEVICES]; NODES as usize],
}

type Running = BTreeMap<JobId, (Wish, i64, Alloc)>;

/// What jobs hold on a node, with the wish of each.
fn held(jobs: &Running, node: NodeIdx) -> impl Iterator<Item = (&Wish, &NodeAlloc)> {
    let each = jobs
        .values()
        .flat_map(|(w, _, a)| a.nodes.iter().map(move |n| (w, n)));
    each.filter(move |(_, a)| a.node == node)
}

/// Units that jobs hold of a device.
fn units(jobs: &Running, node: NodeIdx, device: usize) -> u32 {
    let devices = held(jobs, node).flat_map(|(_, a)| &a.devices);
    let mine = devices.filter(|d| usize::from(d.device) == device);
    mine.map(|d| d.units).sum()
}

impl Wish {
    fn lends(&self) -> bool {
        self.part == LENDING && !self.exclusive
    }
}

impl Books {
    /// Why an owner could not be at its place if the guests in `gone` were gone and `claimed`
    /// had moved in. `lends` says whether it shares its devices with guests.
    fn in_the_way(
        &self,
        start: &Start,
        wish: Wish,
        claimed: &[&Start],
        gone: &BTreeSet<JobId>,
        lends: bool,
    ) -> Option<&'static str> {
        for a in &start.alloc.nodes {
            let guests = || {
                let there = self.guests.iter().filter(|(id, _)| !gone.contains(*id));
                let each = there.flat_map(|(_, (_, _, g))| &g.nodes);
                each.filter(|g| g.node == a.node)
            };
            let claims = || {
                let all = claimed.iter().flat_map(|s| &s.alloc.nodes);
                all.filter(|c| c.node == a.node)
            };
            let owners = held(&self.owners, a.node).map(|(_, o)| o);
            let mem = guests().chain(owners).chain(claims());
            if mem.map(|a| a.mem_mb).sum::<u64>() + a.mem_mb > MEM_MB {
                return Some("memory");
            }
            if !wish.lends() && guests().any(|g| g.cores.intersects(&a.cores)) {
                return Some("cores");
            }
            for d in &a.devices {
                let i = usize::from(d.device);
                let on = |all: &mut dyn Iterator<Item = &NodeAlloc>| -> u32 {
                    let devices = all.flat_map(|a| &a.devices);
                    let mine = devices.filter(|w| usize::from(w.device) == i);
                    mine.map(|w| w.units).sum()
                };
                let (waiting, visiting) = (on(&mut claims()), on(&mut guests()));
                let taken = units(&self.owners, a.node, i) + waiting;
                let shared =
                    lends && waiting + visiting + d.units <= self.offers[a.node.idx()][i].0;
                if taken + d.units > UNITS || taken + visiting + d.units > UNITS && !shared {
                    return Some("a device");
                }
            }
        }
        None
    }

    /// Checks a start against what others hold at that moment, and notes it.
    fn started(&mut self, start: Start, wish: Wish, now: i64) -> Result<(), TestCaseError> {
        prop_assert_eq!(start.alloc.guest, wish.part == SPARE);
        if !start.alloc.guest {
            let none = BTreeSet::new();
            prop_assert_eq!(
                self.in_the_way(&start, wish, &[], &none, wish.lends()),
                None
            );
        }
        for a in &start.alloc.nodes {
            for d in &a.devices {
                let i = usize::from(d.device);
                let owned = units(&self.owners, a.node, i);
                let occupied = units(&self.guests, a.node, i);
                let (offer, quiet) = &mut self.offers[a.node.idx()][i];
                if start.alloc.guest {
                    let lent = occupied + d.units <= *offer;
                    let room = owned + occupied + d.units <= UNITS || lent;
                    prop_assert!(room, "more than there is");
                    prop_assert!(owned == 0 || *quiet, "in the way of an owner");
                    continue;
                }
                prop_assert!(owned + d.units <= UNITS, "another owner has it");
                let left = offer.saturating_sub(d.units);
                *offer = if wish.lends() { left } else { 0 };
            }
        }
        let list = if start.alloc.guest {
            &mut self.guests
        } else {
            &mut self.owners
        };
        let what = (wish, now + wish.limit, start.alloc);
        prop_assert!(list.insert(start.job, what).is_none(), "started twice");
        Ok(())
    }

    /// Checks that nobody holds what is somebody else's.
    fn balance(&self) -> Result<(), TestCaseError> {
        for node in (0..NODES).map(NodeIdx) {
            let mut mem = 0;
            let (mut owned, mut private) = (BitSet::new(), BitSet::new());
            for (wish, a) in held(&self.owners, node) {
                prop_assert!(!owned.intersects(&a.cores), "two owners on a core");
                owned.union_with(&a.cores);
                if wish.part != LENDING || wish.exclusive {
                    private.union_with(&a.cores);
                }
                mem += a.mem_mb;
            }
            let mut visited = BitSet::new();
            for (_, a) in held(&self.guests, node) {
                prop_assert!(!visited.intersects(&a.cores), "two guests on a core");
                prop_assert!(!private.intersects(&a.cores), "that core is not lent");
                visited.union_with(&a.cores);
                mem += a.mem_mb;
            }
            prop_assert!(mem <= MEM_MB, "{node:?}: {mem} MB in use");
        }
        Ok(())
    }

    fn gone(&mut self, s: &mut Scheduler, job: JobId, now: i64) {
        self.owners.remove(&job);
        self.guests.remove(&job);
        self.leaving.remove(&job);
        for n in 0..NODES {
            s.free_node(job, NodeIdx(n), Time(now));
        }
    }
}

/// Every owner that waits has a reason to: there is no room for it now, or it would keep one
/// that got its place before it from moving in when those are gone that leave for that one.
fn waits(s: &Scheduler, books: &Books, asked: &BTreeMap<JobId, Wish>) -> Result<(), TestCaseError> {
    let arrivals = s.arrivals();
    let numbers = s.arrival_numbers();
    for (at, start) in arrivals.iter().enumerate() {
        let wish = asked[&start.job];
        let now = books.in_the_way(start, wish, &[], &BTreeSet::new(), wish.lends());
        let holds_up = arrivals[..at].iter().enumerate().any(|(before, first)| {
            let here = |a: &NodeAlloc| start.alloc.nodes.iter().any(|b| b.node == a.node);
            let told = books.told.iter().filter(|(_, n)| **n <= numbers[before]);
            let gone = told.map(|(id, _)| *id).collect();
            let mut claimed: Vec<&Start> = arrivals[..before].iter().collect();
            claimed.push(start);
            let theirs = asked[&first.job];
            let lends = theirs.lends() && wish.lends();
            let without = books.in_the_way(first, theirs, &claimed, &gone, lends);
            first.alloc.nodes.iter().any(here) && without.is_some()
        });
        prop_assert!(
            now.is_some() || holds_up,
            "{} could have started",
            start.job
        );
    }
    Ok(())
}

/// An owner that waits moves in as soon as those guests are gone that were told to leave for
/// it or for one that got its place before it did, whoever has come since.
fn nobody_behind_delays(s: &Scheduler, books: &Books, now: i64) -> Result<(), TestCaseError> {
    for (start, number) in s.arrivals().iter().zip(s.arrival_numbers()) {
        let mut later = s.clone();
        for (guest, _) in books.told.iter().filter(|(_, n)| **n <= number) {
            for n in 0..NODES {
                later.free_node(*guest, NodeIdx(n), Time(now));
            }
        }
        run(&mut later, now);
        let waits = later.is_arriving(start.job);
        prop_assert!(!waits, "{} waits for owners behind it", start.job);
    }
    Ok(())
}

/// Once all have gone that were told to leave, and all that are told after them, every owner
/// that waits has moved in.
fn all_move_in(s: &Scheduler, now: i64) -> Result<(), TestCaseError> {
    let mut later = s.clone();
    while !later.arrivals().is_empty() {
        let told: BTreeSet<JobId> = (later.nodes.iter().flat_map(Node::told))
            .map(|(job, _)| job)
            .collect();
        if told.is_empty() {
            break;
        }
        for job in told {
            for n in 0..NODES {
                later.free_node(job, NodeIdx(n), Time(now));
            }
        }
        run(&mut later, now);
    }
    let stuck: Vec<JobId> = later.arrivals().iter().map(|s| s.job).collect();
    prop_assert!(stuck.is_empty(), "{stuck:?} wait for ever");
    Ok(())
}

/// The scheduler as it would be if all guests were gone and all owners that wait for that had
/// started just now.
fn without_guests(s: &Scheduler, now: i64) -> Scheduler {
    let mut alone = s.clone();
    alone.go_on_waiting(Time(now));
    for job in s.guest_ids() {
        for n in 0..NODES {
            alone.free_node(job, NodeIdx(n), Time(now));
        }
    }
    alone.guests = Guests::default();
    alone.pass.valid = false;
    alone
}

/// Compares the places given in a complete pass with those without guests.
fn compare(
    s: &Scheduler,
    chosen: &[Start],
    alone: &Scheduler,
    wanted: &[Start],
) -> Result<(), TestCaseError> {
    if let Some(first) = wanted.first() {
        let Some(it) = chosen.iter().find(|s| s.job == first.job) else {
            let why = format!("{} waits because of guests", first.job);
            return Err(TestCaseError::fail(why));
        };
        let weight =
            |a: &Alloc| -> u32 { a.nodes.iter().map(|a| s.nodes[a.node.idx()].weight).sum() };
        let fine = weight(&it.alloc) <= weight(&first.alloc);
        prop_assert!(fine, "{} went to a node that is to be used last", first.job);
    }
    // An owner that finds a guest in its way may go elsewhere, and then the next ones may too.
    // Otherwise all is as it would have been.
    let same = |(a, b): (&Node, &Node)| a.base.current() == b.base.current();
    if s.nodes.iter().zip(&alone.nodes).all(same) {
        let ids = |starts: &[Start]| -> BTreeSet<JobId> { starts.iter().map(|s| s.job).collect() };
        prop_assert_eq!(ids(chosen), ids(wanted), "guests changed who starts");
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(3000))]

    #[test]
    fn guests_never_keep_an_owner_waiting(
        heavy in 1..3_u32,
        patience in prop_oneof![3 => Just(0), 1 => 1..500_i64],
        ops in proptest::collection::vec(op(), 1..70),
    ) {
        let mut s = cluster(heavy);
        s.set_patience(Span(patience));
        s.compare_above = 0;
        let mut books = Books::default();
        let mut asked = BTreeMap::new();
        let mut now = 0;
        for (id, (op, fresh)) in (1..).map(JobId).zip(ops) {
            let mut over: Vec<JobId> = Vec::new();
            match op {
                Op::Submit(w) => {
                    let (res, limit) = (w.resources(), Span(w.limit));
                    s.enqueue(id, 1, &[w.part], &res, limit, false, None, Time(0), &gres, &node_name);
                    asked.insert(id, w);
                }
                Op::Finish(n) => {
                    let all: Vec<_> = books.owners.keys().chain(books.guests.keys()).collect();
                    over.extend(all.get(n % all.len().max(1)).copied());
                }
                Op::Left(n) => over.extend(books.leaving.iter().nth(n % books.leaving.len().max(1))),
                Op::Cancel(n) => {
                    let mut waiting: Vec<JobId> = asked.keys().copied().collect();
                    waiting.retain(|id| s.is_queued(*id));
                    if let Some(id) = waiting.get(n % waiting.len().max(1)) {
                        prop_assert!(s.dequeue(*id) && !s.is_queued(*id));
                    }
                }
                Op::Wait(d) => {
                    now += d;
                    over.extend(books.owners.iter().filter(|(_, o)| o.1 <= now).map(|(id, _)| *id));
                }
                Op::Measured(node, offers) => {
                    books.offers[node as usize] = offers;
                    s.set_offers(NodeIdx(node), &offers);
                }
            }
            for id in over {
                books.gone(&mut s, id, now);
            }

            s.pass.valid &= !fresh;
            // An owner that has to be over in time for others needs more room if it may have to
            // wait for guests, so only without that must it find a place exactly as if alone.
            let complete = !s.pass.valid && patience == 0;
            let mut alone = without_guests(&s, now);
            let before: BTreeSet<JobId> = s.arrivals().iter().map(|s| s.job).collect();
            let mut plain = s.clone();
            plain.set_plain(true);
            let starts = run(&mut s, now);
            prop_assert_eq!(&starts, &run(&mut plain, now), "a shortcut decides");
            prop_assert_eq!(s.arrivals(), plain.arrivals(), "a shortcut decides");
            prop_assert_eq!(s.planned(), plain.planned(), "a shortcut decides");
            for id in s.take_evicted() {
                prop_assert!(books.guests.contains_key(&id), "{id} is no running guest");
                prop_assert!(books.leaving.insert(id), "{id} was told twice");
            }
            if complete {
                let wanted = run(&mut alone, now);
                let chosen = starts.iter().filter(|s| !s.alloc.guest).cloned();
                let chosen = chosen.chain(s.arrivals()).filter(|s| !before.contains(&s.job));
                compare(&s, &chosen.collect::<Vec<_>>(), &alone, &wanted)?;
            }
            books.told = s.nodes.iter().flat_map(Node::told).collect();
            for start in starts {
                let wish = asked[&start.job];
                books.started(start, wish, now)?;
            }
            books.balance()?;
            waits(&s, &books, &asked)?;
            nobody_behind_delays(&s, &books, now)?;
            all_move_in(&s, now)?;
        }

        // Nothing is lost on the way.
        for id in asked.keys() {
            s.dequeue(*id);
            books.gone(&mut s, *id, now);
        }
        for n in &mut s.nodes {
            n.reset_plan(Time(now));
            prop_assert_eq!(n.base.current(), &n.capacity);
            prop_assert_eq!(n.free_cores.len(), CORES);
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    /// The first waiting job gets its place no later than it was promised, whatever starts
    /// ahead of its turn, as long as owners end and guests leave in time.
    #[test]
    fn guests_do_not_put_off_the_first_job(
        patience in 0..300_i64,
        first in wish().prop_filter("an owner", |w| w.part != SPARE),
        // Job, milliseconds until the next is submitted, and when it ends or leaves, in percent
        // of the time it may take.
        jobs in proptest::collection::vec((wish(), 0..200_i64, 0..=100_i64), 2..60),
        offers in proptest::collection::vec((0..90_u32, any::<bool>()), 8),
    ) {
        const FIRST: JobId = JobId(1000);
        let mut s = cluster(1);
        s.set_patience(Span(patience));
        for (n, o) in (0..NODES).zip(offers.chunks(DEVICES)) {
            s.set_offers(NodeIdx(n), o);
        }
        // When each running job ends, and when it has to. That is late only for guests that
        // were told to leave.
        let mut ends: BTreeMap<JobId, (i64, i64)> = BTreeMap::new();
        let mut now = 0;
        let mut next = 0;
        let mut promised = None;
        let mut submissions = (1..).map(JobId).zip(jobs.iter().copied()).enumerate();
        loop {
            let ending = ends.iter().map(|(id, (end, _))| (*end, *id)).min();
            if let Some((at, id)) = ending.filter(|(at, _)| *at <= next) {
                now = now.max(at);
                ends.remove(&id);
                for n in 0..NODES {
                    s.free_node(id, NodeIdx(n), Time(now));
                }
            } else if let Some((i, (id, (wish, wait, _)))) = submissions.next() {
                now = now.max(next);
                next = now + wait;
                let mut submit = |id, priority, w: Wish| {
                    let (res, limit) = (w.resources(), Span(w.limit));
                    let array = None;
                    s.enqueue(id, priority, &[w.part], &res, limit, false, array, Time(0), &gres, &node_name);
                };
                submit(id, 1, wish);
                if i == jobs.len() / 3 {
                    submit(FIRST, 2, first);
                }
            } else {
                next = i64::MAX;
                if ends.is_empty() {
                    break;
                }
                continue;
            }
            let starts = run(&mut s, now);
            let share = |id: JobId| jobs.get(id.0 as usize - 1).map_or(100, |j| j.2);
            for start in starts.iter().filter(|s| s.job != FIRST) {
                let wish = jobs[start.job.0 as usize - 1].0;
                let end = now + wish.limit * share(start.job) / 100;
                ends.insert(start.job, (end, now + wish.limit));
            }
            for id in s.take_evicted() {
                let leaves = (now + patience * share(id) / 100, now + patience);
                let end = ends.get_mut(&id).unwrap();
                *end = (end.0.min(leaves.0), leaves.1);
            }
            let placed = starts.iter().any(|s| s.job == FIRST) || s.is_arriving(FIRST);
            if placed {
                break;
            }
            let Some((_, planned)) = s.planned().iter().find(|p| p.0 == FIRST) else {
                continue;
            };
            let late = ends.values().any(|(_, limit)| *limit <= now);
            prop_assert!(
                late || promised.is_none_or(|p| *planned <= p),
                "promised {promised:?}, now {planned:?}"
            );
            promised = Some(*planned);
        }
        prop_assert!(!s.is_queued(FIRST) || s.is_arriving(FIRST), "never placed");
    }
}
