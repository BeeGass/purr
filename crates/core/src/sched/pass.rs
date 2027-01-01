//! The pass: the queue from its head, what starts, what is planned, and why the rest waits.

use super::guests::Place;
use super::ledger::{Amounts, Broken};
use super::license::Found;
use super::node::{self, Demand, Node};
use super::openings;
use super::queue::Entry;
use super::shape::ANY_SWITCHES;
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

/// From when, until when, where and with which alternative of its licences a job is to run.
type Plan = (Time, Time, Vec<(NodeIdx, Demand)>, usize);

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
        let overdue = self.by_end.first().is_some_and(|(until, _)| *until <= now)
            || self.pool.overdue(now).is_some();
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
            if !self.groups.is_empty()
                && let Some(&group) = self.groups.get(&self.queue.get(slot).job)
            {
                let count = self.consider_group(group, slot, now, starts, waiting);
                self.stats.started += count as u64;
                started += count;
                continue;
            }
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
    #[must_use]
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
        // At or past `Time::FAR`, `now + INSTANT` saturates to `Time::FAR` and cannot advance.
        if !now.is_far() {
            while let Some(&(until, job)) = self.by_end.first() {
                if until > now {
                    break;
                }
                self.set_end(job, now, now + INSTANT);
            }
        }
        // Guests hold licences too, and may be past their limit.
        self.pool.stretch_overdue(now);
        self.pool.reset_plan(now);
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
        // Licences are the whole cluster's, so a plan for the job under another of its
        // partitions is set aside while this one is looked at.
        if !self.pool.has_plans() {
            return self.consider_entry(slot, now);
        }
        let job = self.queue.get(slot).job;
        let own = self.pool.set_aside(job);
        let result = self.consider_entry(slot, now);
        self.pool.put_back(job, own);
        result
    }

    fn consider_entry(&mut self, slot: usize, now: Time) -> Result<Start, Reason> {
        let entry = *self.queue.get(slot);
        if now > entry.latest {
            return Err(Reason::Deadline);
        }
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

        let in_depth = self.pass.plans < self.reserve_depth;
        #[cfg(feature = "reservation-experiment")]
        let in_depth = in_depth
            || (self.pass.plans
                < self
                    .reserve_depth
                    .saturating_add(self.extra_reservations.len() as u32)
                && self.extra_reservations.contains(&entry.job));
        let may_plan = in_depth
            && (entry.profile == 0 || self.ledger.plans(entry.profile, entry.rank.priority()));
        // Failure of a longer request says nothing about a shorter one.
        let (flexible, has_memory) = match self.shapes[id].extras.as_deref() {
            None => (false, false),
            Some(extras) => (extras.minimum.is_some(), extras.memory.is_some()),
        };
        let has_licenses = !self.shapes[id].licenses.is_empty();
        let hopeless = !flexible && !self.plain && self.known_to_fail(id);
        if hopeless && !may_plan {
            self.stats.remembered += 1;
            let lacking = (has_memory || has_licenses)
                && self.licenses_now(&self.shapes[id], now, Span(0)).is_none();
            return Err(self.waiting_reason_with(id, now, lacking, has_memory));
        }

        // `self.shapes` is not touched while nodes are examined, but the borrow checker
        // cannot see that, so the shape is moved out for the duration.
        let kept = std::mem::replace(&mut self.shapes[id], Shape::vacant());
        let mut shape = kept.at(now);
        // Only a placement that actually needs guests to leave holds licences
        // during their grace. A guest elsewhere must not shorten the grant.
        let grace = self.grace;
        let mut lacking = false;
        let mut probe = |s: &Shape| {
            let licensed = self.licenses_now(s, now, Span(0));
            lacking = licensed.is_none();
            let licensed =
                licensed.filter(|_| !hopeless && (self.plain || !self.beyond_room(s, now)))?;
            let width = self.bounded_width(s, now, s.stay.until(now))?;
            let s = width.as_ref();
            let preferred = self.place_preferred(s, entry.profile, now).map(Place::Free);
            let place = preferred
                .or_else(|| self.place_owner(s, now))
                .or_else(|| self.place_owner(s.preferred.as_deref()?, now))?;
            let licensed = if matches!(place, Place::Occupied(_)) {
                let extended = self.licenses_now(s, now, self.patience);
                lacking = extended.is_none();
                extended?
            } else {
                licensed
            };
            Some((licensed, place))
        };
        let found = if flexible {
            shape.to_mut().fit_time(now, entry.latest, grace, probe)
        } else {
            probe(&shape)
        };
        let result = match found {
            Some((licensed, Place::Free(places))) => {
                let started = self.start(&entry, &shape, places, licensed, now, false);
                if let Ok(start) = &started {
                    let held = self.held.get(&start.job);
                    for (n, cores, amount) in held.iter().flat_map(|h| &h.nodes) {
                        self.nodes[n.idx()].moves_in(cores, amount, shape.lends);
                    }
                }
                started.map_err(Some)
            }
            Some((_, Place::Occupied(_))) if now + INSTANT > entry.latest => {
                // Even a guest that left immediately could not make room in time.
                Err(Some(Reason::Resources))
            }
            Some((licensed, Place::Occupied(places))) => {
                // For everybody behind it, it has started.
                match self.start(&entry, &shape, places, licensed, now, true) {
                    Ok(start) => {
                        self.arrive(start, &shape, entry.latest);
                        self.pass.starts.push((entry.job, now + INSTANT));
                        Err(Some(Reason::Resources))
                    }
                    Err(reason) => Err(Some(reason)),
                }
            }
            None => {
                if !flexible && !hopeless {
                    self.remember_failure(id, &shape);
                }
                // Nothing becomes free during a pass, so one search is enough for each kind of job.
                let timeless = !self.plain && self.timeless_in[id] == self.pass.number;
                let soonest = (may_plan && !timeless).then(|| self.earliest_switched(&shape, now));
                if let Some(None) = soonest {
                    self.timeless_in[id] = self.pass.number;
                }
                if let Some(soonest) = soonest.flatten()
                    && let Some((at, until, places, licensed)) =
                        self.with_patience(&shape, now, soonest)
                    && at <= entry.latest
                    && let Some(licenses) = shape.charges(licensed, places.len())
                {
                    for (n, d) in &places {
                        let node = &mut self.nodes[n.idx()];
                        if d.placed.is_some() {
                            // The skyline records free core counts, not package
                            // identities. Protect a future socket plan from
                            // fragmentation while retaining ordinary backfill.
                            let mut protected = d.amount.clone();
                            protected[node::CORES] = node.capacity[node::CORES];
                            node.reserve(at, until, &protected);
                        } else {
                            node.reserve(at, until, &d.amount);
                        }
                        if let Some(h) = shape.holder() {
                            node.add_holder_plan(h, d.amount[node::CORES], at, until);
                        }
                    }
                    self.pool.reserve(entry.job, &licenses, at, until);
                    self.pass.plans += 1;
                    self.pass.starts.push((entry.job, at));
                    self.stats.planned += 1;
                }
                Err(None)
            }
        };
        self.shapes[id] = kept;
        // Asked before anything was kept for this job itself.
        result.map_err(|reason| reason.unwrap_or_else(|| self.waiting_reason(id, now, lacking)))
    }

    /// The earliest start of a job that may still wait for few switches: with that limit if it
    /// is met before the wait is over, and else from then on without it.
    pub(super) fn earliest_switched(&mut self, shape: &Shape, now: Time) -> Option<Found> {
        let limited = shape.layout.switches;
        let Some(limit) = limited.filter(|l| l.until > now && l.most != ANY_SWITCHES) else {
            return self.earliest_licensed(shape, now);
        };
        let limited = self.earliest_licensed(shape, now);
        if limited.as_ref().is_some_and(|s| s.0 < limit.until) {
            return limited;
        }
        self.earliest_licensed(&shape.relaxed(), limit.until)
    }

    /// From when, until when, where and with which licences a job that cannot start now is to
    /// run.
    pub(super) fn plan(&mut self, shape: &Shape, now: Time) -> Option<Plan> {
        let soonest = self.earliest_switched(shape, now)?;
        self.with_patience(shape, now, soonest)
    }

    /// The plan for a job for which there is room from `at` on, but that cannot start now.
    fn with_patience(
        &mut self,
        shape: &Shape,
        now: Time,
        (at, places, licensed): (Time, Vec<(NodeIdx, Demand)>, usize),
    ) -> Option<Plan> {
        if at > now {
            return Some((at, shape.stay.until(at), places, licensed));
        }
        // There would be room, but guests are in the way and may not leave soon enough for it
        // to be over in time. It has to go where it can wait for them.
        let mut patient = shape.clone();
        patient.stay.limit = patient.stay.limit + self.patience;
        let (at, places, licensed) = self.earliest_switched(&patient, now)?;
        Some((at, patient.stay.until(at), places, licensed))
    }

    /// The first blocked job of a partition waits for resources, the others for their turn,
    /// unless there is something else in the way. One that is `lacking` licences says so.
    fn waiting_reason(&mut self, shape: usize, now: Time, lacking: bool) -> Reason {
        let has_memory = self.shapes[shape].extras.is_some();
        self.waiting_reason_with(shape, now, lacking, has_memory)
    }

    fn waiting_reason_with(
        &mut self,
        shape: usize,
        now: Time,
        lacking: bool,
        has_memory: bool,
    ) -> Reason {
        if has_memory
            && let Some(m) = self.shapes[shape].memory()
            && !self.connected(m)
        {
            return Reason::ReqNodeNotAvail;
        }
        if let Some(reason) = self.obstacle(shape, now) {
            return reason;
        }
        if lacking {
            return Reason::Licenses;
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
        let holder = shape.holder();
        let open = |i: &NodeIdx| {
            let n = &self.nodes[i.idx()];
            !n.is_away() && n.is_open_for(shape, stay, now)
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
        let table = |until, looked: &mut usize| {
            let open = self.openings.open(list, until, looked);
            self.within_reach(shape, open)
        };
        let subnode = self.has_subnode_reservations();
        let mut example = if subnode {
            looked += list.len();
            self.within_reach(shape, list.iter().copied().filter(open))
        } else {
            table(stay.until(now), &mut looked)
        };
        let found = if example.is_some() {
            None
        } else if table(Time(openings::NEVER.0 + 1), &mut looked).is_none() {
            Some(Reason::ReqNodeNotAvail)
        } else if holder.is_none() || subnode {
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
        let shape = &*shape.relaxed();
        let joint = shape.has_together() || self.fabric.is_joint(shape);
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
            enough = suits && tasks >= shape.tasks && missing == 0 && !joint;
            if enough {
                break;
            }
        }
        let chosen = if enough {
            room
        } else {
            self.choose_any(shape, &room)?
        };
        Some(chosen.into_iter().map(|(n, _)| n).collect())
    }

    /// True if an owner of this shape asks more of each node than any node has free, or for
    /// longer than any is there.
    fn beyond_room(&self, shape: &Shape, now: Time) -> bool {
        let gone = |until| !self.all_there() && !self.openings.is_any_open(until);
        !self.tops.may_any(&shape.least(self.threads_most), now)
            || shape.holder().is_none() && gone(shape.stay.until(now))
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
        licensed: usize,
        now: Time,
        waits: bool,
    ) -> Result<Start, Reason> {
        let wait = if waits { self.patience } else { Span(0) };
        let until = shape.stay.until_late(now, wait);
        let (mut alloc, mut held) = self.allocate(places, shape.part, waits);
        let licenses = shape
            .charges(licensed, alloc.nodes.len())
            .ok_or(Reason::Licenses)?;
        if shape.memory().is_some()
            && self
                .pool
                .lacks(&licenses, shape.holder(), now, until)
                .is_some()
        {
            return Err(Reason::Licenses);
        }
        alloc.licenses = self.pool.named(&licenses);
        let taken = self.within_limits(entry.profile, &alloc, shape, now)?;
        if waits {
            self.make_room(shape.lends, held.iter().map(|(n, _, a)| (*n, a.as_slice())));
            // Only now is it known which guests will leave. The owner must take
            // their cores ahead of any still held by guests that stay.
            for ((node, cores, amount), assigned) in held.iter_mut().zip(&mut alloc.nodes) {
                let count = amount[node::CORES];
                *cores = self.nodes[node.idx()].pick_cores(count, &assigned.devices, true);
                debug_assert_eq!(cores.len() as u32, count);
                assigned.cores.clone_from(cores);
            }
        }
        // A plan made for it under another of its partitions would go on holding that place.
        if self.pass.starts.iter().any(|(job, _)| *job == entry.job) {
            self.pass.valid = false;
        }
        self.pool.take(entry.job, &licenses, now, until);
        for (idx, cores, amount) in &held {
            let node = &mut self.nodes[idx.idx()];
            node.start(cores, now, until, amount);
            if let Some(h) = shape.holder() {
                node.add_holder_job(entry.job, h, cores.len() as u32, until);
            }
            self.tops.lower(*idx, node.top());
        }
        let throttle = entry
            .throttle
            .and_then(|a| self.throttles.get(&a).map(|t| (a, t.1)));
        self.track(entry.job, held, until, throttle);
        if let Some(h) = shape.holder()
            && let Some(entry_held) = self.held.get_mut(&entry.job)
        {
            entry_held.holder = Some(h);
        }
        if let Some(routes) = &mut self.routes {
            routes.add(entry.job, &alloc);
        }
        self.book_start(entry.job, taken, entry.profile, shape, now);
        self.guests.dequeue(entry.job);
        for rank in self.ranks.remove(&entry.job).unwrap_or_default() {
            self.queue.remove(rank);
        }
        Ok(Start {
            job: entry.job,
            part: shape.part,
            cut: shape.grant(self.grace),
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
        // Owners waiting for guests are charged here, once. A later move
        // into the allocation is not another admission decision.
        if let Some(order) = &mut self.grant_order {
            order.push(job);
        }
        if let Some(taken) = taken {
            let end = now + Span(shape.stay.limit.0 - self.grace.0);
            self.ledger.book(job, profile, taken, end);
        }
    }

    /// Makes the allocation and what is taken of each node. When waiting for guests,
    /// choose the actual cores only after checking limits and deciding who leaves.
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
        // GUARDRAIL-ALLOW(DA-RS-UNTRUSTED-PREALLOC): owner=ALLOC-AUDIT reason=bounded by places.len()
        let mut held = Vec::with_capacity(places.len());
        for (idx, d) in places {
            let n = &self.nodes[idx.idx()];
            let count = d.amount[node::CORES];
            let cores = if let Some(grant) = d.placed {
                debug_assert!(!waits && !guest);
                grant
            } else if waits {
                BitSet::new()
            } else if guest {
                n.pick_guest_cores(count, d.borrowed, &d.devices)
            } else {
                n.pick_cores(count, &d.devices, false)
            };
            debug_assert!(waits || cores.len() as u32 == count);
            let (application, cpus) = d
                .specialization
                .map_or((None, count * n.threads), |(mask, charge)| {
                    (Some(mask), charge)
                });
            alloc.nodes.push(NodeAlloc {
                node: idx,
                cpus,
                application,
                cores: cores.clone(),
                mem_mb: u64::from(d.amount[node::MEM]) + u64::from(d.extra_mib),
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
