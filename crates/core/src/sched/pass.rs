//! The pass: the queue from its head, what starts, what is planned, and why the rest waits.

use super::guests::Place;
use super::ledger::{Amounts, Broken};
use super::node::{self, Demand, Node};
use super::openings;
use super::queue::Entry;
use super::shape::Shape;
use super::{INSTANT, Pass, Scheduler, Start, Waiting};
use crate::bits::BitSet;
use crate::ids::{JobId, NodeIdx, PartIdx};
use crate::job::{Alloc, NodeAlloc, Reason};
use crate::time::{Span, Time};

/// How many failed shapes later shapes are compared with.
const FAILED_KEPT: usize = 24;

/// What it takes to look at a job of a kind that is known, in nodes looked at.
pub(super) const PER_JOB: usize = 10;

/// From when, until when and where a job is to run.
type Plan = (Time, Time, Vec<(NodeIdx, Demand)>);

impl Scheduler {
    /// Runs a pass. Started jobs are appended to `starts` and are already accounted for;
    /// changed reasons are appended to `waiting`. `max_starts` and [`Self::refill`] bound the
    /// work of one call. If that is reached, or if a start changes what was planned,
    /// [`Self::is_stale`] stays true.
    pub fn run(
        &mut self,
        now: Time,
        max_starts: usize,
        starts: &mut Vec<Start>,
        waiting: &mut Vec<Waiting>,
    ) {
        // A job past its limit still holds its cores although its skyline says otherwise, so
        // nothing may be decided before `begin_pass` has extended it.
        let overdue = self.by_end.first().is_some_and(|(until, _)| *until <= now);
        if !self.pass.valid || overdue {
            self.begin_pass(now);
        } else if self.pass.next < self.queue.slots() {
            self.stats.continued += 1;
        }
        let mut started = self.receive(now, starts);
        self.stats.started += started as u64;
        while self.pass.valid
            && self.pass.next < self.queue.slots()
            && started < max_starts
            && !self.is_tired()
        {
            let slot = self.pass.next;
            self.pass.next += 1;
            if !self.queue.get(slot).is_live() {
                continue;
            }
            self.stats.examined += 1;
            self.spend(PER_JOB);
            match self.consider(slot, now) {
                Ok(start) => {
                    self.stats.started += 1;
                    started += 1;
                    starts.push(start);
                }
                Err(reason) => waiting.extend(self.queue.set_reason(slot, reason)),
            }
        }
        let done = self.pass.valid && self.pass.next >= self.queue.slots();
        if done && started < max_starts && self.guests.is_stale() {
            self.run_guests(now, max_starts - started, starts, waiting);
        }
    }

    /// Allows the next calls of [`Self::run`] to look at about so many nodes. A job costs those
    /// that are searched for it and a few more. What is left of the queue then has to wait for
    /// another call.
    pub fn refill(&mut self, nodes: usize) {
        self.budget = Some(nodes);
    }

    /// True if all that was allowed has been looked at.
    pub fn is_tired(&self) -> bool {
        self.budget == Some(0)
    }

    pub(super) fn spend(&mut self, nodes: usize) {
        if let Some(budget) = &mut self.budget {
            *budget = budget.saturating_sub(nodes);
        }
    }

    pub(super) fn begin_pass(&mut self, now: Time) {
        self.stats.full_passes += 1;
        self.forget_shapes();
        let arriving = self.go_on_waiting(now);
        // Jobs past their limit are being ended, so what they hold is expected back at once.
        // Any later guess would let others slip in ahead of the first waiting job.
        while let Some(&(until, job)) = self.by_end.first() {
            if until > now {
                break;
            }
            self.set_end(job, now, now + INSTANT);
        }
        for n in &mut self.nodes {
            n.reset_plan(now);
        }
        self.tops.note(self.nodes.iter().map(Node::top));
        if !self.all_there() {
            let until = self.nodes.iter().map(|n| n.open_until(now));
            self.openings.note(until);
        }
        self.queue.compact();
        let mut failed = std::mem::take(&mut self.pass.failed);
        let mut starts = std::mem::take(&mut self.pass.starts);
        failed.clear();
        starts.clear();
        starts.extend(arriving);
        self.pass = Pass {
            valid: true,
            number: self.pass.number.wrapping_add(1).max(1),
            failed,
            starts,
            ..Pass::default()
        };
        self.guests.look_again();
    }

    /// Starts or plans the job at a queue position, or says why it waits.
    pub(super) fn consider(&mut self, slot: usize, now: Time) -> Result<Start, Reason> {
        let entry = *self.queue.get(slot);
        let id = entry.shape as usize;
        if let Some(reason) = self.shapes[id].blocked {
            return Err(reason);
        }
        if let Some((running, max)) = entry.throttle.and_then(|a| self.throttles.get(&a))
            && running >= max
        {
            return Err(Reason::JobArrayTaskLimit);
        }
        // A job that a limit holds is not planned, and holds nobody else up.
        if let Some(reason) = self.over_limit(entry.profile, entry.shape, now) {
            return Err(reason);
        }

        let may_plan = self.pass.plans < self.reserve_depth
            && self.ledger.plans(entry.profile, entry.rank.priority());
        let hopeless = !self.plain && self.known_to_fail(id);
        if hopeless && !may_plan {
            self.stats.remembered += 1;
            return Err(self.waiting_reason(id, now));
        }

        // `self.shapes` is not touched while nodes are examined, but the borrow checker
        // cannot see that, so the shape is moved out for the duration.
        let shape = std::mem::replace(&mut self.shapes[id], Shape::vacant());
        let found = if hopeless || !self.plain && self.beyond_room(&shape, now) {
            None
        } else {
            self.place_owner(&shape, now)
        };
        let result = match found {
            Some(Place::Free(places)) => {
                let started = self.start(&entry, &shape, places, now, false);
                if let Ok(start) = &started {
                    let held = self.held.get(&start.job);
                    for (n, cores, amount) in held.iter().flat_map(|h| &h.nodes) {
                        self.nodes[n.idx()].moves_in(cores, amount, shape.lends);
                    }
                }
                started.map_err(Some)
            }
            Some(Place::Occupied(places)) => {
                // For everybody behind it, it has started.
                match self.start(&entry, &shape, places, now, true) {
                    Ok(start) => {
                        self.arrive(start, &shape);
                        self.pass.starts.push((entry.job, now + INSTANT));
                        Err(Some(Reason::Resources))
                    }
                    Err(reason) => Err(Some(reason)),
                }
            }
            None => {
                if !hopeless {
                    self.remember_failure(id, &shape);
                }
                // Nothing becomes free during a pass, so one search is enough for each kind of job.
                let timeless = !self.plain && self.timeless_in[id] == self.pass.number;
                let soonest = (may_plan && !timeless).then(|| self.earliest(&shape, now));
                if let Some(None) = soonest {
                    self.timeless_in[id] = self.pass.number;
                }
                if let Some(soonest) = soonest.flatten()
                    && let Some((at, until, places)) = self.with_patience(&shape, now, soonest)
                {
                    for (n, d) in &places {
                        self.nodes[n.idx()].reserve(at, until, &d.amount);
                    }
                    self.pass.plans += 1;
                    self.pass.starts.push((entry.job, at));
                    self.stats.planned += 1;
                }
                Err(None)
            }
        };
        self.shapes[id] = shape;
        result.map_err(|reason| reason.unwrap_or_else(|| self.waiting_reason(id, now)))
    }

    /// From when, until when and where a job that cannot start now is to run.
    pub(super) fn plan(&mut self, shape: &Shape, now: Time) -> Option<Plan> {
        let soonest = self.earliest(shape, now)?;
        self.with_patience(shape, now, soonest)
    }

    /// The plan for a job for which there is room from `at` on, but that cannot start now.
    fn with_patience(
        &mut self,
        shape: &Shape,
        now: Time,
        (at, places): (Time, Vec<(NodeIdx, Demand)>),
    ) -> Option<Plan> {
        if at > now {
            return Some((at, shape.stay.until(at), places));
        }
        // There would be room, but guests are in the way and may not leave soon enough for it
        // to be over in time. It has to go where it can wait for them.
        let mut patient = shape.clone();
        patient.stay.limit = patient.stay.limit + self.patience;
        let (at, places) = self.earliest(&patient, now)?;
        Some((at, patient.stay.until(at), places))
    }

    /// The first blocked job of a partition waits for resources, the others for their turn,
    /// unless there is something else in the way.
    fn waiting_reason(&mut self, shape: usize, now: Time) -> Reason {
        if let Some(reason) = self.obstacle(shape, now) {
            return reason;
        }
        if self.pass.blocked_parts.insert(self.shapes[shape].part) {
            Reason::Resources
        } else {
            Reason::Priority
        }
    }

    /// What keeps a job of this shape from starting now even if nothing runs anywhere: one with
    /// a reservation waits for that, and others for nodes.
    pub(super) fn obstacle(&mut self, shape: usize, now: Time) -> Option<Reason> {
        let stay = self.shapes[shape].stay;
        if stay.opening([].iter(), now) != Some(now) {
            // It is not on, or not for long enough.
            return Some(Reason::Reservation);
        }
        self.absence(shape, now)
    }

    /// Why a job of this shape could not start now even if nothing ran on any node: too many of
    /// its nodes are out of service, or are kept for others while it would run.
    pub(super) fn absence(&mut self, id: usize, now: Time) -> Option<Reason> {
        if self.all_there() {
            return None;
        }
        let (state, at, known) = self.absent_in[id];
        // Reservations come closer all the time.
        if state == self.nodes_state && (at == now || self.holders.is_empty()) {
            return known;
        }
        let shape = &self.shapes[id];
        let mut stay = shape.stay;
        if self.is_spare(shape.part) {
            // Guests leave when somebody else needs the place.
            stay.limit = node::GUEST_STAY;
        }
        let list = if shape.is_single_node() {
            shape.single_candidates()
        } else {
            &shape.candidates
        };
        let open = |i: &NodeIdx| {
            let n = &self.nodes[i.idx()];
            !n.is_away() && n.is_open(shape.holder, stay, now)
        };
        // Nearly always those will do that did the last time, or when the request was made.
        let known = shape.example.0.map(|at| &self.examples[at as usize]);
        let known = known.filter(|nodes| !nodes.is_empty());
        let mut looked = known.map_or(0, Vec::len);
        if known.is_some_and(|nodes| nodes.iter().all(open)) {
            self.spend(looked);
            self.absent_in[id] = (self.nodes_state, now, None);
            return None;
        }
        let mut table = |until| {
            let open = self.openings.open(list, until, &mut looked);
            self.within_reach(shape, open)
        };
        let mut example = table(stay.until(now));
        let found = if example.is_some() {
            None
        } else if table(Time(openings::NEVER.0 + 1)).is_none() {
            Some(Reason::ReqNodeNotAvail)
        } else if shape.holder.is_none() {
            Some(Reason::NodesReserved)
        } else {
            // For the table the nodes of its own reservation are kept for others too.
            looked += list.len();
            example = self.within_reach(shape, list.iter().copied().filter(open));
            example.is_none().then_some(Reason::NodesReserved)
        };
        if let Some((at, nodes)) = shape.example.0.zip(example) {
            self.examples[at as usize] = nodes;
        }
        self.spend(looked);
        self.absent_in[id] = (self.nodes_state, now, found);
        found
    }

    /// Those of these candidates of a shape on which a job of it could run if they were empty.
    fn within_reach(
        &self,
        shape: &Shape,
        mut open: impl Iterator<Item = NodeIdx>,
    ) -> Option<Vec<NodeIdx>> {
        if shape.is_single_node() {
            return open.next().map(|n| vec![n]);
        }
        let limit = shape.node_tasks.min(shape.tasks);
        let (mut room, mut tasks, mut missing) = (Vec::new(), 0_u32, shape.required.len());
        let mut enough = false;
        for idx in open {
            let n = &self.nodes[idx.idx()];
            let most = n.max_tasks(shape, limit, &n.capacity);
            room.push((idx, most));
            tasks = tasks.saturating_add(most);
            missing -= usize::from(shape.required.binary_search(&idx).is_ok());
            // Often the first nodes will do.
            let count = room.len() as u32;
            let suits = (shape.min_nodes..=shape.max_nodes).contains(&count);
            enough = suits && tasks >= shape.tasks && missing == 0;
            if enough {
                break;
            }
        }
        let chosen = if enough {
            room
        } else {
            self.choose(shape, &room)?
        };
        Some(chosen.into_iter().map(|(n, _)| n).collect())
    }

    /// True if an owner of this shape asks more of each node than any node has free, or for
    /// longer than any is there.
    fn beyond_room(&self, shape: &Shape, now: Time) -> bool {
        let gone = |until| !self.all_there() && !self.openings.is_any_open(until);
        !self.tops.may_any(&shape.least(self.threads_most), now)
            || shape.holder.is_none() && gone(shape.stay.until(now))
    }

    fn known_to_fail(&mut self, id: usize) -> bool {
        if self.failed_in[id] == self.pass.number {
            return true;
        }
        let shape = &self.shapes[id];
        if shape.candidates.len() <= self.compare_above {
            return false;
        }
        let known = self
            .pass
            .failed
            .iter()
            .any(|f| shape.at_least_as_hard_as(&self.shapes[*f as usize]));
        if known {
            self.failed_in[id] = self.pass.number;
        }
        known
    }

    fn remember_failure(&mut self, id: usize, shape: &Shape) {
        self.failed_in[id] = self.pass.number;
        if self.pass.failed.len() < FAILED_KEPT && shape.is_single_node() {
            self.pass.failed.push(id as u32);
        }
    }

    /// Gives a job its place from now on, unless what it would get there breaks a limit.
    /// `waits` says that guests have to leave it first.
    fn start(
        &mut self,
        entry: &Entry,
        shape: &Shape,
        places: Vec<(NodeIdx, Demand)>,
        now: Time,
        waits: bool,
    ) -> Result<Start, Reason> {
        let wait = if waits { self.patience } else { Span(0) };
        let until = shape.stay.until_late(now, wait);
        let (alloc, held) = self.allocate(places, shape.part, waits);
        let taken = self.within_limits(entry.profile, &alloc, shape, now)?;
        // A plan made for it under another of its partitions would go on holding that place.
        if self.pass.starts.iter().any(|(job, _)| *job == entry.job) {
            self.pass.valid = false;
        }
        for (idx, cores, amount) in &held {
            let node = &mut self.nodes[idx.idx()];
            node.start(cores, now, until, amount);
            self.tops.lower(*idx, node.top());
        }
        let throttle = entry
            .throttle
            .and_then(|a| self.throttles.get(&a).map(|t| (a, t.1)));
        self.track(entry.job, held, until, throttle);
        self.book_start(entry.job, taken, entry.profile, shape, now);
        self.guests.dequeue(entry.job);
        for rank in self.ranks.remove(&entry.job).unwrap_or_default() {
            self.queue.remove(rank);
        }
        Ok(Start {
            job: entry.job,
            part: shape.part,
            alloc,
        })
    }

    /// Why a limit keeps the least that a job of a shape could be from starting now.
    pub(super) fn over_limit(&mut self, profile: u32, shape: u32, now: Time) -> Option<Reason> {
        if profile == 0 {
            return None;
        }
        let s = &self.shapes[shape as usize];
        let part = self.parts.get(s.part.idx()).and_then(Option::as_ref);
        let weights = part.map_or(&[][..], |p| &p.cfg.billing_weights);
        let least = self.ledger.least(shape, s, weights);
        let limit = Span(s.stay.limit.0 - self.grace.0);
        self.ledger.check(profile, &least, limit, now)
    }

    /// What the limit that [`Self::over_limit`] names counts.
    pub(super) fn limit_broken(&mut self, profile: u32, shape: u32, now: Time) -> Option<Broken> {
        if profile == 0 {
            return None;
        }
        let s = &self.shapes[shape as usize];
        let part = self.parts.get(s.part.idx()).and_then(Option::as_ref);
        let weights = part.map_or(&[][..], |p| &p.cfg.billing_weights);
        let least = self.ledger.least(shape, s, weights);
        let limit = Span(s.stay.limit.0 - self.grace.0);
        self.ledger.broken(profile, &least, limit, now)
    }

    /// What an allocation comes to against the limits of a profile, if they let it be.
    pub(super) fn within_limits(
        &mut self,
        profile: u32,
        alloc: &Alloc,
        shape: &Shape,
        now: Time,
    ) -> Result<Option<Amounts>, Reason> {
        if profile == 0 {
            return Ok(None);
        }
        let taken = self.ledger.amounts(alloc);
        let limit = Span(shape.stay.limit.0 - self.grace.0);
        match self.ledger.check(profile, &taken, limit, now) {
            Some(reason) => Err(reason),
            None => Ok(Some(taken)),
        }
    }

    /// Counts a job that has just taken its place.
    pub(super) fn book_start(
        &mut self,
        job: JobId,
        taken: Option<Amounts>,
        profile: u32,
        shape: &Shape,
        now: Time,
    ) {
        if let Some(taken) = taken {
            let end = now + Span(shape.stay.limit.0 - self.grace.0);
            self.ledger.book(job, profile, taken, end);
        }
    }

    /// Chooses the cores for demands of a job in a partition. Returns the record of the
    /// allocation, and what is taken of each node.
    #[allow(clippy::type_complexity)]
    pub(super) fn allocate(
        &self,
        places: Vec<(NodeIdx, Demand)>,
        part: PartIdx,
        waits: bool,
    ) -> (Alloc, Vec<(NodeIdx, BitSet, Vec<u32>)>) {
        let sharing = self.parts[part.idx()].as_ref().map(|p| p.cfg.sharing);
        let spare = sharing.filter(|s| s.spare);
        let guest = spare.is_some();
        let mut alloc = Alloc {
            guest,
            grace: spare.map_or(Span(0), |s| s.grace),
            ..Alloc::default()
        };
        let mut held = Vec::with_capacity(places.len());
        for (idx, d) in places {
            let n = &self.nodes[idx.idx()];
            let count = d.amount[node::CORES];
            let cores = if guest {
                n.pick_guest_cores(count, d.borrowed, &d.devices)
            } else {
                n.pick_cores(count, &d.devices, waits)
            };
            debug_assert_eq!(cores.len() as u32, count);
            alloc.nodes.push(NodeAlloc {
                node: idx,
                cpus: d.amount[node::CORES] * n.threads,
                cores: cores.clone(),
                mem_mb: u64::from(d.amount[node::MEM]),
                tasks: d.tasks,
                devices: d.devices,
                counts: d.counts,
            });
            held.push((idx, cores, d.amount));
        }
        let config = self.parts.get(part.idx()).and_then(Option::as_ref);
        let weights = config.map_or(&[][..], |p| &p.cfg.billing_weights);
        alloc.billing = self.ledger.billing(&alloc, weights);
        (alloc, held)
    }
}
