//! Guests: jobs of spare partitions.
//!
//! A guest runs on what nobody else holds, or what an owner, that is any other job, lends. It
//! leaves when an owner needs its place. Whether an owner can start is decided without regard to
//! guests. If one is in its way, it goes somewhere else that is as good. Otherwise it gets its
//! place at this moment, as if it started, and is launched there when the guest has left. How
//! long that may take is allowed for from the beginning, so that a job that was planned to
//! follow it does not have to wait.
//!
//! Guests have no plans and are not planned around. They may run on the cores of an owner that
//! lends them, since the kernel always prefers the owner's processes, but not on each other's.

use std::collections::{BTreeMap, HashMap, HashSet};

use super::node::{Demand, View};
use super::queue::{Entry, Queue, Rank};
use super::shape::Shape;
use super::{BitSet, INSTANT, JobId, NodeIdx, PartIdx, Reason, Scheduler, Start, Time, Waiting};
use crate::job::Alloc;
use crate::reserve::Stay;
use crate::time::Span;

/// What a guest holds on one node.
type Holding = (NodeIdx, BitSet, Vec<u32>);

/// A running guest.
#[derive(Clone, Debug)]
struct Guest {
    nodes: Vec<Holding>,
    /// Guests are numbered as they come. The last one leaves first.
    number: u64,
    /// It was told to leave.
    leaving: bool,
    throttle: Option<JobId>,
}

/// An owner that has its place and waits for guests to leave it.
#[derive(Clone, Debug)]
struct Arrival {
    /// Owners are numbered in the order in which they got their places.
    number: u64,
    start: Start,
    /// Last possible start if guests have not vacated the resources yet.
    latest: Time,
    holder: Option<u16>,
    stay: Stay,
    /// When it is expected to be over, if guests leave in time.
    until: Time,
    lends: bool,
}

impl Arrival {
    fn nodes(&self) -> Vec<NodeIdx> {
        self.start.alloc.nodes.iter().map(|a| a.node).collect()
    }
}

/// Waiting and running guests, and the owners that wait for them.
#[derive(Clone, Debug, Default)]
pub(super) struct Guests {
    queue: Queue,
    ranks: HashMap<JobId, Vec<Rank>>,
    running: BTreeMap<JobId, Guest>,
    next: u64,
    /// Something has changed that may let a waiting guest start.
    stale: bool,
    /// Shapes for which there was no room when they were last looked at. Room only shrinks
    /// while guests are placed.
    failed: HashSet<u32>,
    /// Guests to be told to leave.
    evicted: Vec<JobId>,
    /// Owners that can no longer start at their places.
    late: Vec<JobId>,
    /// In the order in which they got their places.
    arriving: Vec<Arrival>,
    /// The number of the last one.
    arrivals: u64,
}

impl Guests {
    pub(super) fn is_queued(&self, job: JobId) -> bool {
        self.ranks.contains_key(&job)
    }

    /// True if a guest holds resources anywhere.
    pub(super) fn runs(&self, job: JobId) -> bool {
        self.running.contains_key(&job)
    }

    /// The places of a job in the queue.
    pub(super) fn ranks(&self, job: JobId) -> &[Rank] {
        self.ranks.get(&job).map_or(&[], Vec::as_slice)
    }

    pub(super) fn is_stale(&self) -> bool {
        self.stale && (self.queue.len() > 0 || !self.arriving.is_empty())
    }

    pub(super) fn enqueue(&mut self, entry: Entry) {
        self.ranks.entry(entry.job).or_default().push(entry.rank);
        self.queue.insert(entry);
        self.stale = true;
    }

    pub(super) fn dequeue(&mut self, job: JobId) -> bool {
        let ranks = self.ranks.remove(&job);
        for rank in ranks.iter().flatten() {
            self.queue.remove(*rank);
        }
        ranks.is_some()
    }

    /// Keeps up with a priority that was changed in the queue.
    pub(super) fn reprioritize(&mut self, job: JobId, priority: u32) {
        for rank in self.ranks.get_mut(&job).into_iter().flatten() {
            *rank = rank.with_priority(priority);
        }
    }

    /// Waiting guests have to be looked at again.
    pub(super) const fn look_again(&mut self) {
        self.stale = true;
    }

    /// Waiting guests in order, as a snapshot.
    pub(super) const fn queue(&self) -> &Queue {
        &self.queue
    }

    pub(super) const fn queue_mut(&mut self) -> &mut Queue {
        &mut self.queue
    }
}

/// Where an owner can go.
pub(super) enum Place {
    /// It can start there now.
    Free(Vec<(NodeIdx, Demand)>),
    /// It can start there as soon as some guests have left.
    Occupied(Vec<(NodeIdx, Demand)>),
}

impl Scheduler {
    /// Guests that have to make room for an owner, since the last call.
    pub fn take_evicted(&mut self) -> Vec<JobId> {
        std::mem::take(&mut self.guests.evicted)
    }

    pub(super) fn group_evictions(&mut self, guests: Vec<JobId>) {
        for guest in guests {
            if self.guests.running.get(&guest).is_some_and(|g| !g.leaving) {
                self.guest_leaves(guest);
                self.guests.evicted.push(guest);
            }
        }
    }

    /// Owners that have waited for guests until a reservation was in their way, since the last
    /// call. They have to be queued again.
    pub fn take_late(&mut self) -> Vec<JobId> {
        std::mem::take(&mut self.guests.late)
    }

    /// Says for each device of a node how many units guests can have there together, whoever
    /// holds them, if its owners lend what they do not use, and whether they let guests
    /// compute.
    pub fn set_offers(&mut self, node: NodeIdx, offers: &[(u32, bool)]) {
        if let Some(n) = self.nodes.get_mut(node.idx()) {
            // More lets guests start. Less may mean that others have to leave for an owner that
            // waits already.
            self.guests.stale |= n.set_offers(offers) || !self.guests.arriving.is_empty();
        }
    }

    /// A counted preference can need more nodes than the ordinary request. If those
    /// resources would break a limit, try the ordinary request instead.
    pub(super) fn place_preferred(
        &mut self,
        shape: &Shape,
        profile: u32,
        now: Time,
    ) -> Option<Vec<(NodeIdx, Demand)>> {
        let preferred = shape.preferred.as_deref()?;
        let until = preferred.stay.until(now);
        let view = if self.is_spare(shape.part) {
            View::Guest(now)
        } else if self.guests.running.is_empty() {
            View::Owner(now, until)
        } else {
            View::Beside(now, until)
        };
        let places = self.place(preferred, view)?;
        if profile != 0 {
            let (alloc, _) = self.allocate(places.clone(), shape.part, false);
            self.within_limits(profile, &alloc, preferred, now).ok()?;
        }
        Some(places)
    }

    /// Finds nodes on which an owner's job can start now. The first line is all there would be
    /// without guests.
    pub(super) fn place_owner(&mut self, shape: &Shape, now: Time) -> Option<Place> {
        let until = shape.stay.until(now);
        let best = self.place(shape, View::Owner(now, until))?;
        if self.guests.running.is_empty() || self.is_clear(shape, &best) {
            return Some(Place::Free(best));
        }
        // A node that is to be used last is no way around a guest.
        let weight = |s: &Self, places: &[(NodeIdx, Demand)]| -> u64 {
            let each = places.iter().map(|(n, _)| s.nodes[n.idx()].weight);
            each.map(u64::from).sum()
        };
        let most = weight(self, &best);
        let beside = self.place(shape, View::Beside(now, until));
        if beside.as_ref().is_some_and(|b| weight(self, b) <= most) {
            return beside.map(Place::Free);
        }
        // Rather wait for guests that are leaving anyway than send others away.
        let until = shape.stay.until_late(now, self.patience);
        if let Some(places) = self.place(shape, View::Soon(now, until))
            && weight(self, &places) <= most
        {
            return Some(Place::Occupied(places));
        }
        // It has to be over in time for jobs ahead of it even if guests leave late, so the
        // best place may be out of the question now.
        let best = self.place(shape, View::Owner(now, until));
        let better = |s: &Self, best: &Vec<_>| {
            let beside = beside.as_ref().map(|b| weight(s, b));
            beside.is_none_or(|b| weight(s, best) < b)
        };
        let Some(best) = best.filter(|b| better(self, b)) else {
            return beside.map(Place::Free);
        };
        Some(Place::Occupied(best))
    }

    /// Only an owner that can actually take a place may displace its guests.
    pub(super) fn make_room<'a>(
        &mut self,
        lends: bool,
        needs: impl Iterator<Item = (NodeIdx, &'a [u32])>,
    ) {
        let next = self.guests.arrivals + 1;
        for (node, amount) in needs {
            let short = self.nodes[node.idx()].shortage(amount, lends);
            if short.iter().any(|&n| n != 0) {
                self.send_away(node, &short, next);
            }
        }
    }

    /// Whether an owner would get its place now.
    pub(super) fn has_place(&mut self, shape: &Shape, now: Time) -> bool {
        if self.licenses_now(shape, now, Span(0)).is_none() {
            return false;
        }
        let until = shape.stay.until(now);
        if self.guests.running.is_empty() {
            return self.place(shape, View::Owner(now, until)).is_some();
        }
        let beside = self.place(shape, View::Beside(now, until)).is_some();
        let later = shape.stay.until_late(now, self.patience);
        beside || self.place(shape, View::Owner(now, later)).is_some()
    }

    fn is_clear(&self, shape: &Shape, places: &[(NodeIdx, Demand)]) -> bool {
        let mut places = places.iter();
        places.all(|(n, d)| self.nodes[n.idx()].is_clear(&d.amount, shape.lends))
    }

    /// Lets an owner that holds its place wait for the guests that are still there.
    pub(super) fn arrive(&mut self, start: Start, shape: &Shape, latest: Time) {
        self.guests.arrivals += 1;
        let number = self.guests.arrivals;
        for (n, _, amount) in self.held.get(&start.job).iter().flat_map(|h| &h.nodes) {
            // GUARDRAIL-ALLOW(API-PRIV-PANIC-CALL): owner=API-AUDIT reason=Node::expect is a non-panicking reservation method
            self.nodes[n.idx()].expect(number, amount, shape.lends);
        }
        let until = self.held.get(&start.job).map_or(Time(0), |h| h.until);
        self.guests.arriving.push(Arrival {
            number,
            start,
            latest,
            holder: shape.holder(),
            stay: shape.stay,
            until,
            lends: shape.lends,
        });
    }

    /// Starts the owners whose places are clear now, and says how many.
    pub(super) fn receive(&mut self, now: Time, starts: &mut Vec<Start>) -> usize {
        let before = starts.len();
        for mut a in std::mem::take(&mut self.guests.arriving) {
            let held = self.held.get(&a.start.job);
            let places = held.map(|h| h.nodes.clone()).unwrap_or_default();
            let open = |(n, ..): &Holding| self.nodes[n.idx()].is_open(a.holder, a.stay, now);
            if now > a.latest || !places.iter().all(open) {
                self.guests.late.push(a.start.job);
                self.guests.arriving.push(a);
                continue;
            }
            let clear = |(n, cores, amount): &Holding| {
                self.nodes[n.idx()].is_vacated(a.number, cores, amount, a.lends)
            };
            if places.iter().all(clear) {
                for (n, cores, amount) in &places {
                    let node = &mut self.nodes[n.idx()];
                    node.expect_no_more(a.number);
                    node.moves_in(cores, amount, a.lends);
                }
                // The deadline is absolute even while a guest is leaving.
                if let Some(wall) = a.start.cut
                    && !a.latest.is_far()
                {
                    let minimum = Span(a.stay.floor.0 - self.grace.0);
                    let grant = wall.min(a.latest + minimum - now);
                    a.start.cut = Some(grant);
                    a.stay.limit = grant + self.grace;
                }
                // It runs from now on, not from when it got its place.
                self.set_end(a.start.job, now, a.stay.until(now));
                self.pass.starts.retain(|(job, _)| *job != a.start.job);
                self.guests.stale = true;
                starts.push(a.start);
                continue;
            }
            for (n, _, amount) in &places {
                // Usually nobody else has to leave, unless less is lent than there was.
                let short = self.nodes[n.idx()].missing(a.number, amount, a.lends);
                self.send_away(*n, &short, a.number);
            }
            self.guests.arriving.push(a);
        }
        starts.len() - before
    }

    /// True if an owner has its place and waits for guests to leave it.
    #[must_use]
    pub fn is_arriving(&self, job: JobId) -> bool {
        self.arrival(job).is_some()
    }

    /// The place already charged to an owner while it waits for guests to leave.
    #[must_use]
    pub fn arrival(&self, job: JobId) -> Option<&Start> {
        let mut arriving = self.guests.arriving.iter();
        arriving.find(|a| a.start.job == job).map(|a| &a.start)
    }

    /// Owners that are going to start on a node.
    #[must_use]
    pub fn arriving_on(&self, node: NodeIdx) -> Vec<JobId> {
        let here = |a: &&Arrival| a.nodes().contains(&node);
        let arriving = self.guests.arriving.iter().filter(here);
        arriving.map(|a| a.start.job).collect()
    }

    /// Where an owner is going to start.
    pub(super) fn destination(&self, job: JobId, at: Time) -> Option<(PartIdx, Vec<NodeIdx>)> {
        let arrival = self
            .guests
            .arriving
            .iter()
            .find(|a| a.start.job == job && at <= a.latest)?;
        let start = &arrival.start;
        Some((
            start.part,
            start.alloc.nodes.iter().map(|n| n.node).collect(),
        ))
    }

    /// Takes the place back from an owner that has not started there yet. False if it has none.
    pub(super) fn turn_back(&mut self, job: JobId) -> bool {
        let mut arriving = self.guests.arriving.iter();
        let Some(at) = arriving.position(|a| a.start.job == job) else {
            return false;
        };
        let number = self.guests.arriving.remove(at).number;
        let places = self.held.get(&job).map(|h| h.nodes.clone());
        for (n, ..) in places.unwrap_or_default() {
            self.nodes[n.idx()].expect_no_more(number);
            let since = self.nodes[n.idx()].base.origin();
            self.free_node(job, n, since);
        }
        true
    }

    /// Notes that owners have waited for guests until now, which matters once that is longer
    /// than guests may take, and when their jobs would start.
    pub(super) fn go_on_waiting(&mut self, now: Time) -> Vec<(JobId, Time)> {
        let end = |a: &Arrival| (a.start.job, a.until.max(a.stay.until(now)));
        let ends: Vec<(JobId, Time)> = self.guests.arriving.iter().map(end).collect();
        for (job, until) in &ends {
            self.set_end(*job, now, *until);
        }
        self.guests
            .arriving
            .iter()
            .filter(|a| now + INSTANT <= a.latest)
            .map(|a| (a.start.job, now + INSTANT))
            .collect()
    }

    /// Sends as many guests away as have to leave a node to give back what is `short` in each
    /// dimension to the owner with this number, the last to come first.
    fn send_away(&mut self, node: NodeIdx, short: &[u32], owner: u64) {
        let n = &self.nodes[node.idx()];
        let gives = |g: &Guest| {
            let (_, cores, amount) = g.nodes.iter().find(|(n, ..)| *n == node)?;
            Some(n.gives_back(cores, amount))
        };
        let mut here: Vec<(u64, JobId, Vec<u32>)> = (self.guests.running.iter())
            .filter(|(_, g)| !g.leaving)
            .filter_map(|(id, g)| Some((g.number, *id, gives(g)?)))
            .collect();
        here.sort_unstable();
        let mut left = short.to_vec();
        let mut chosen = Vec::new();
        for (_, id, back) in here.into_iter().rev() {
            if left.iter().zip(&back).any(|(l, b)| *l > 0 && *b > 0) {
                for (l, b) in left.iter_mut().zip(&back) {
                    *l = l.saturating_sub(*b);
                }
                chosen.push((id, back));
            }
        }
        // A small one that was chosen early may not matter any more after a large one.
        let mut extra: Vec<u32> = (0..short.len())
            .map(|dim| chosen.iter().map(|(_, back)| back[dim]).sum::<u32>() - short[dim])
            .collect();
        for (id, back) in chosen.into_iter().rev() {
            let of_use = |(dim, b): (usize, &u32)| short[dim] > 0 && *b > extra[dim];
            if back.iter().enumerate().any(of_use) {
                self.guest_leaves_for(id, owner);
                self.guests.evicted.push(id);
            } else {
                for (e, b) in extra.iter_mut().zip(back) {
                    *e = e.saturating_sub(b);
                }
            }
        }
    }

    /// Notes that a guest is on its way out, for another reason than to make room.
    pub(super) fn guest_leaves(&mut self, job: JobId) {
        self.guest_leaves_for(job, 0);
    }

    fn guest_leaves_for(&mut self, job: JobId, owner: u64) {
        if let Some(guest) = self.guests.running.get_mut(&job).filter(|g| !g.leaving) {
            guest.leaving = true;
            for (n, cores, amount) in &guest.nodes {
                self.nodes[n.idx()].guest_leaves(job, owner, cores, amount);
            }
        }
    }

    /// Guests on these nodes that are on their way out.
    pub(super) fn leaving(&self, nodes: &[NodeIdx]) -> Vec<JobId> {
        let here = |g: &Guest| g.nodes.iter().any(|(n, ..)| nodes.contains(n));
        let leaving = self.guests.running.iter();
        let leaving = leaving.filter(|(_, g)| g.leaving && here(g));
        leaving.map(|(id, _)| *id).collect()
    }

    /// Records that a guest runs, while rebuilding after a restart.
    pub(super) fn hold_guest(&mut self, job: JobId, alloc: &Alloc, throttle: Option<(JobId, u32)>) {
        let mut nodes = Vec::with_capacity(alloc.nodes.len());
        for a in &alloc.nodes {
            if let Some(n) = self.nodes.get_mut(a.node.idx()) {
                let amount = n.amount_of(a);
                n.guest_comes(&a.cores, &amount);
                nodes.push((a.node, a.cores.clone(), amount));
            }
        }
        self.track_guest(job, nodes, throttle);
    }

    fn track_guest(&mut self, job: JobId, nodes: Vec<Holding>, throttle: Option<(JobId, u32)>) {
        if let Some((array, max)) = throttle {
            self.throttles.entry(array).or_insert((0, max)).0 += 1;
        }
        self.guests.next += 1;
        let guest = Guest {
            nodes,
            number: self.guests.next,
            leaving: false,
            throttle: throttle.map(|t| t.0),
        };
        self.guests.running.insert(job, guest);
    }

    /// Returns what a guest holds on one node. False if the job is not a guest.
    pub(super) fn free_guest(&mut self, job: JobId, node: NodeIdx) -> bool {
        let Some(guest) = self.guests.running.get_mut(&job) else {
            return false;
        };
        if let Some(i) = guest.nodes.iter().position(|(n, ..)| *n == node) {
            let (n, cores, amount) = guest.nodes.swap_remove(i);
            self.nodes[n.idx()].guest_goes(job, &cores, &amount, guest.leaving);
            // An owner may have waited for this, or another guest.
            self.pass.valid = false;
        }
        if guest.nodes.is_empty() {
            let throttle = guest.throttle;
            self.guests.running.remove(&job);
            self.ledger.release(job);
            if let Some(t) = throttle.and_then(|a| self.throttles.get_mut(&a)) {
                t.0 = t.0.saturating_sub(1);
            }
        }
        true
    }

    #[cfg(test)]
    pub(super) fn guest_ids(&self) -> Vec<JobId> {
        self.guests.running.keys().copied().collect()
    }

    pub(crate) fn arrivals(&self) -> Vec<Start> {
        let arriving = self.guests.arriving.iter();
        arriving.map(|a| a.start.clone()).collect()
    }

    /// The numbers of the arrivals, in the same order.
    #[cfg(test)]
    pub(super) fn arrival_numbers(&self) -> Vec<u64> {
        self.guests.arriving.iter().map(|a| a.number).collect()
    }

    /// Starts every waiting guest for which there is room now, up to `most`.
    pub(super) fn run_guests(
        &mut self,
        now: Time,
        most: usize,
        starts: &mut Vec<Start>,
        waiting: &mut Vec<Waiting>,
    ) {
        self.begin_guests();
        let mut started = 0;
        for slot in 0..self.guests.queue.slots() {
            if !self.guests.queue.get(slot).is_live() {
                continue;
            }
            if started == most {
                self.guests.stale = true;
                return;
            }
            match self.consider_guest(slot, now) {
                Ok(start) => {
                    self.stats.started += 1;
                    started += 1;
                    starts.push(start);
                }
                Err(reason) => waiting.extend(self.guests.queue.set_reason(slot, reason)),
            }
        }
    }

    pub(super) fn begin_guests(&mut self) {
        self.guests.stale = false;
        self.guests.queue.compact();
        self.guests.failed.clear();
    }

    /// Starts the guest at a queue position, or says why it waits.
    pub(super) fn consider_guest(&mut self, slot: usize, now: Time) -> Result<Start, Reason> {
        let entry = *self.guests.queue.get(slot);
        if now > entry.latest {
            return Err(Reason::Deadline);
        }
        let mut shape = self.shapes[entry.shape as usize].at(now).into_owned();
        if let Some(reason) = shape.blocked {
            return Err(reason);
        }
        let throttle = entry.throttle.and_then(|a| {
            let (running, max) = self.throttles.get(&a)?;
            Some((a, *running, *max))
        });
        if throttle.is_some_and(|(_, running, max)| running >= max) {
            return Err(Reason::JobArrayTaskLimit);
        }
        if let Some(reason) = self.over_limit(entry.profile, entry.shape, now) {
            return Err(reason);
        }
        let known = self.guests.failed.contains(&entry.shape);
        // Licences are not taken back from a guest, so it needs them for all of its time.
        let mut lacking = false;
        let found = shape.fit_time(now, entry.latest, self.grace, |candidate| {
            let licensed = self.licenses_now(candidate, now, Span(0));
            lacking = licensed.is_none();
            let licensed = licensed.filter(|_| !known)?;
            let preferred = self.place_preferred(candidate, entry.profile, now);
            let places = preferred.or_else(|| self.place(candidate, View::Guest(now)))?;
            Some((licensed, places))
        });
        let Some((licensed, places)) = found else {
            self.guests.failed.insert(entry.shape);
            let obstacle = self.obstacle(entry.shape as usize, now);
            let lacking = if lacking {
                Reason::Licenses
            } else {
                Reason::Resources
            };
            return Err(obstacle.unwrap_or(lacking));
        };
        let (mut alloc, nodes) = self.allocate(places, shape.part, false);
        let licenses = shape.license_list(licensed);
        alloc.licenses = self.pool.named(licenses);
        let taken = self.within_limits(entry.profile, &alloc, &shape, now)?;
        self.pool
            .take(entry.job, licenses, now, shape.stay.until(now));
        for (n, cores, amount) in &nodes {
            self.nodes[n.idx()].guest_comes(cores, amount);
        }
        self.track_guest(entry.job, nodes, throttle.map(|(a, _, max)| (a, max)));
        if let Some(routes) = &mut self.routes {
            routes.add(entry.job, &alloc);
        }
        self.book_start(entry.job, taken, entry.profile, &shape, now);
        self.dequeue(entry.job);
        Ok(Start {
            job: entry.job,
            part: shape.part,
            cut: shape.grant(self.grace),
            alloc,
        })
    }
}
