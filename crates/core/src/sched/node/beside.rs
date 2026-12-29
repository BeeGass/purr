//! What owners and guests can have beside each other on a node.
//!
//! There has to be room for an owner twice: now, with all guests that are still there, and for
//! good, when those that were told to leave are gone and the owners that wait for that are
//! there. And nobody takes now what an owner that got its place before them needs to move in,
//! once those are gone that were told to leave for it or for an earlier one.

use super::{CORES, DeviceAlloc, MEM, Node, View};
use crate::bits::BitSet;
use crate::ids::JobId;
use crate::sched::shape::Shape;

/// What some of the guests on a node hold.
#[derive(Clone, Debug, Default)]
struct Tally {
    cores: BitSet,
    /// Amount in each dimension except cores.
    amount: Vec<u32>,
}

impl Tally {
    fn add(&mut self, cores: &BitSet, amount: &[u32]) {
        self.cores.union_with(cores);
        for (sum, a) in self.amount.iter_mut().zip(amount).skip(MEM) {
            *sum += a;
        }
    }

    fn remove(&mut self, cores: &BitSet, amount: &[u32]) {
        self.cores.subtract(cores);
        for (sum, a) in self.amount.iter_mut().zip(amount).skip(MEM) {
            *sum -= a;
        }
    }
}

/// A guest that was told to leave.
#[derive(Clone, Debug)]
struct Going {
    job: JobId,
    /// The number of the owner it was told for, or 0 if it leaves for another reason.
    told_for: u64,
    cores: BitSet,
    amount: Vec<u32>,
}

/// An owner that has its place here and waits for guests to leave.
#[derive(Clone, Debug)]
struct Claim {
    /// Owners are numbered in the order in which they got their places.
    number: u64,
    amount: Vec<u32>,
    lends: bool,
}

/// The guests on a node, those who wait for them to leave, and what they are lent.
#[derive(Clone, Debug, Default)]
pub(super) struct Company {
    /// What all guests hold.
    guests: Tally,
    /// What those hold that were not told to leave.
    staying: Tally,
    going: Vec<Going>,
    /// In the order of their numbers.
    waiting: Vec<Claim>,
    /// What all who wait hold together. Not kept for cores.
    expected: Vec<u32>,
    /// Cores of owners that lend them.
    lent_cores: BitSet,
    /// For each device, how many units guests can have together if its owners lend, and whether
    /// these let guests compute. Less with every owner that starts, until it is measured again.
    offers: Vec<(u32, bool)>,
}

/// What is missing in each dimension, which is nothing where nothing is wanted.
fn short(wanted: &[u32], room: &[i64]) -> Vec<u32> {
    let missing = |(want, room): (&u32, &i64)| match i64::from(*want) {
        0 => 0,
        want => (want - room).max(0) as u32,
    };
    wanted.iter().zip(room).map(missing).collect()
}

/// True if nothing is missing.
fn suffices(wanted: &[u32], room: &[i64]) -> bool {
    let mut each = wanted.iter().zip(room);
    each.all(|(want, room)| *want == 0 || i64::from(*want) <= *room)
}

impl Company {
    /// Nobody, on a node with this many dimensions.
    pub(super) fn nobody(dims: usize) -> Self {
        let none = Tally {
            cores: BitSet::new(),
            amount: vec![0; dims],
        };
        Self {
            guests: none.clone(),
            staying: none,
            expected: vec![0; dims],
            ..Self::default()
        }
    }
}

impl Node {
    pub(super) fn has_guests(&self) -> bool {
        !self.company.guests.cores.is_empty()
    }

    /// True if any guest currently occupies one of `cores`.
    pub(super) fn guests_on(&self, cores: &BitSet) -> bool {
        cores.intersects(&self.company.guests.cores)
    }

    /// What these guests leave to an owner in each dimension if `claimed` is what other owners
    /// have got and still have to move into. Less than nothing if guests have more than nobody
    /// holds, because it is lent.
    fn beside(&self, there: &Tally, claimed: &[u32], lends: bool) -> Vec<i64> {
        let room = |(dim, free): (usize, &u32)| {
            let free = i64::from(*free);
            if dim == CORES {
                // One that lends its cores does not mind if guests are there already.
                let taken = self.free_cores.common(&there.cores) as i64;
                return if lends { free } else { free - taken };
            }
            let claimed = claimed.get(dim).copied().map_or(0, i64::from);
            let free = free + i64::from(self.company.expected[dim]) - claimed;
            let guests = i64::from(there.amount[dim]);
            if !lends || dim < self.first_device() {
                return free - guests;
            }
            // Nor does it mind them on its devices as long as there is enough for all.
            let lent = i64::from(self.offer(dim)) - guests - claimed;
            (free - guests).max(lent)
        };
        self.base.current().iter().enumerate().map(room).collect()
    }

    /// What there is for an owner when the guests are gone that were told to leave, and all
    /// have come that wait for that.
    fn later(&self, lends: bool) -> Vec<i64> {
        self.beside(&self.company.staying, &self.company.expected, lends)
    }

    /// What an owner may take at once, if `ahead` of those that wait got their places before
    /// it did. Each of those must still be able to move in when the guests are gone that were
    /// told to leave for it or for somebody before it. Cores are theirs already. If all of them
    /// are ahead, this is never more than what there is later.
    fn at_once(&self, ahead: usize, lends: bool) -> Vec<i64> {
        let mut room = self.beside(&self.company.guests, &[], lends);
        let mut claimed = vec![0; room.len()];
        for claim in &self.company.waiting[..ahead] {
            let mut there = self.company.staying.clone();
            let going = self.company.going.iter();
            for g in going.filter(|g| g.told_for > claim.number) {
                there.add(&g.cores, &g.amount);
            }
            let for_it = self.beside(&there, &claimed, claim.lends && lends);
            let dims = room.iter_mut().zip(for_it).zip(&claim.amount);
            for (((room, for_it), amount), claimed) in dims.zip(&mut claimed).skip(MEM) {
                if *amount > 0 {
                    *room = (*room).min(for_it - i64::from(*amount));
                    *claimed += amount;
                }
            }
        }
        room
    }

    /// The guests here that were told to leave, and the number of the owner each was told for.
    #[cfg(test)]
    pub(in crate::sched) fn told(&self) -> impl Iterator<Item = (JobId, u64)> + '_ {
        self.company.going.iter().map(|g| (g.job, g.told_for))
    }

    /// How many owners wait that got their places before this one.
    fn ahead_of(&self, number: u64) -> usize {
        self.company.waiting.partition_point(|c| c.number < number)
    }

    /// Lowers `low` to what an owner can have beside the guests, now or at least later.
    pub(super) fn make_way(&self, shape: &Shape, view: View, low: &mut [u32]) {
        let room = match view {
            View::Beside(..) => self.at_once(self.company.waiting.len(), shape.lends),
            _ => self.later(shape.lends),
        };
        for (l, room) in low.iter_mut().zip(room) {
            *l = i64::from(*l).min(room.max(0)) as u32;
        }
    }

    /// Turns what owners leave free for a while into what a guest may use now. Returns how many
    /// of the cores nobody holds.
    pub(super) fn room_for_guest(&self, shape: &Shape, low: &mut [u32]) -> u32 {
        let now = self.base.current();
        let guests = &self.company.guests;
        for dim in MEM..low.len() {
            // Nothing is borrowed on a device on which another owner is about to start.
            let awaited = low[dim] < now[dim] || self.company.expected[dim] > 0;
            low[dim] = low[dim].saturating_sub(guests.amount[dim]);
            if dim >= self.first_device() && now[dim] < self.capacity[dim] {
                let device = dim - self.first_device();
                let quiet = self.company.offers.get(device).is_some_and(|o| o.1);
                let offer = if awaited { 0 } else { self.offer(dim) };
                let lent = offer.saturating_sub(guests.amount[dim]);
                low[dim] = if quiet { low[dim].max(lent) } else { 0 };
            }
        }
        let occupied = self.free_cores.common(&guests.cores) as u32;
        let own = low[CORES].saturating_sub(occupied);
        let lent = &self.company.lent_cores;
        let borrowed = lent.len() - lent.common(&guests.cores);
        low[CORES] = own + if shape.exclusive { 0 } else { borrowed as u32 };
        own
    }

    fn first_device(&self) -> usize {
        2 + self.counts.len()
    }

    /// Units that guests can have together in the dimension of a device, whoever holds them.
    fn offer(&self, dim: usize) -> u32 {
        let offer = self.company.offers.get(dim - self.first_device());
        offer.map_or(0, |(units, _)| *units)
    }

    /// True if a new owner can start here at once in spite of the guests.
    pub(in crate::sched) fn is_clear(&self, wanted: &[u32], lends: bool) -> bool {
        suffices(wanted, &self.at_once(self.company.waiting.len(), lends))
    }

    /// How much more guests have to give back in each dimension before a new owner can start,
    /// beyond what is on its way back already.
    pub(in crate::sched) fn shortage(&self, wanted: &[u32], lends: bool) -> Vec<u32> {
        short(wanted, &self.later(lends))
    }

    /// True if an owner that waits can move in: there is room for it, and it takes nothing
    /// that those ahead of it need.
    pub(in crate::sched) fn is_vacated(
        &self,
        number: u64,
        cores: &BitSet,
        amount: &[u32],
        lends: bool,
    ) -> bool {
        // Its cores are its own already.
        let room = self.at_once(self.ahead_of(number), lends);
        suffices(&amount[MEM..], &room[MEM..])
            && (lends || !cores.intersects(&self.company.guests.cores))
    }

    /// How much more guests have to give back in each dimension before an owner that waits can
    /// move in, beyond what is on its way back already. None of its cores are among it.
    pub(in crate::sched) fn missing(&self, number: u64, amount: &[u32], lends: bool) -> Vec<u32> {
        let mut claimed = vec![0; amount.len()];
        for claim in &self.company.waiting[..self.ahead_of(number)] {
            for (sum, a) in claimed.iter_mut().zip(&claim.amount) {
                *sum += a;
            }
        }
        let mut short = short(amount, &self.beside(&self.company.staying, &claimed, lends));
        short[CORES] = 0;
        short
    }

    /// What a guest gives back in each dimension that an owner could use.
    pub(in crate::sched) fn gives_back(&self, cores: &BitSet, amount: &[u32]) -> Vec<u32> {
        let mut back = amount.to_vec();
        back[CORES] = self.free_cores.common(cores) as u32;
        back
    }

    /// How many of the cores for a guest would be those of an owner, if `own` are nobody's.
    pub(in crate::sched) fn borrowed(&self, shape: &Shape, tasks: u32, own: u32) -> u32 {
        self.cores_for(shape, tasks).saturating_sub(own)
    }

    // --- who comes and goes ---------------------------------------------------------

    /// Notes what owners lend. True if there is more than before.
    pub(in crate::sched) fn set_offers(&mut self, offers: &[(u32, bool)]) -> bool {
        let old = std::mem::replace(&mut self.company.offers, offers.to_vec());
        let before = |i: usize| old.get(i).copied().unwrap_or_default();
        let more = |(i, (lent, quiet)): (usize, &(u32, bool))| {
            let (was_lent, was_quiet) = before(i);
            *lent > was_lent || *quiet && !was_quiet
        };
        offers.iter().enumerate().any(more)
    }

    pub(in crate::sched) fn guest_comes(&mut self, cores: &BitSet, amount: &[u32]) {
        self.company.guests.add(cores, amount);
        self.company.staying.add(cores, amount);
    }

    /// A guest was told to leave, for the owner with this number or for another reason (0).
    pub(in crate::sched) fn guest_leaves(
        &mut self,
        job: JobId,
        told_for: u64,
        cores: &BitSet,
        amount: &[u32],
    ) {
        self.company.staying.remove(cores, amount);
        self.company.going.push(Going {
            job,
            told_for,
            cores: cores.clone(),
            amount: amount.to_vec(),
        });
    }

    /// A guest is gone. `was_leaving` if it was told to leave before.
    pub(in crate::sched) fn guest_goes(
        &mut self,
        job: JobId,
        cores: &BitSet,
        amount: &[u32],
        was_leaving: bool,
    ) {
        self.company.guests.remove(cores, amount);
        if was_leaving {
            self.company.going.retain(|g| g.job != job);
        } else {
            self.company.staying.remove(cores, amount);
        }
    }

    /// Notes that an owner holds this but waits for guests to leave. Numbers must rise.
    pub(in crate::sched) fn expect(&mut self, number: u64, amount: &[u32], lends: bool) {
        for (sum, a) in self.company.expected.iter_mut().zip(amount).skip(MEM) {
            *sum += a;
        }
        self.company.waiting.push(Claim {
            number,
            amount: amount.to_vec(),
            lends,
        });
    }

    pub(in crate::sched) fn expect_no_more(&mut self, number: u64) {
        let at = self.ahead_of(number);
        let Some(claim) = self.company.waiting.get(at).filter(|c| c.number == number) else {
            return;
        };
        for (sum, a) in self
            .company
            .expected
            .iter_mut()
            .zip(&claim.amount)
            .skip(MEM)
        {
            *sum -= a;
        }
        self.company.waiting.remove(at);
    }

    /// An owner begins to use its place, which is lent to guests from now on or not at all.
    pub(in crate::sched) fn moves_in(&mut self, cores: &BitSet, amount: &[u32], lends: bool) {
        if lends {
            self.lend(cores);
        }
        // What it uses of its devices is not known yet. If it does not lend, nothing on them is
        // lent any more.
        let devices = amount.iter().skip(self.first_device());
        for ((offer, _), a) in self.company.offers.iter_mut().zip(devices) {
            let ends = !lends && *a > 0;
            *offer = if ends { 0 } else { offer.saturating_sub(*a) };
        }
    }

    /// Lets guests use the cores of a job that runs.
    pub(in crate::sched) fn lend(&mut self, cores: &BitSet) {
        self.company.lent_cores.union_with(cores);
    }

    /// A job that ends takes its cores with it.
    pub(super) fn lend_no_more(&mut self, cores: &BitSet) {
        self.company.lent_cores.subtract(cores);
    }

    // --- cores ----------------------------------------------------------------------

    /// Picks `count` free cores for an owner: rather cores without guests, and rather those of
    /// guests that are leaving than of others. An owner that `waits` for guests to leave takes
    /// theirs first, so that others can start on the rest at once.
    pub(in crate::sched) fn pick_cores(
        &self,
        count: u32,
        devices: &[DeviceAlloc],
        waits: bool,
    ) -> BitSet {
        let near = self.next_to(devices);
        let guests = &self.company.guests.cores;
        if guests.is_empty() {
            return self.pick_near(&self.free_cores, count, &near);
        }
        let mut empty = self.free_cores.clone();
        empty.subtract(guests);
        let mut staying = self.free_cores.clone();
        staying.keep(&self.company.staying.cores);
        let mut leaving = self.free_cores.clone();
        leaving.subtract(&empty);
        leaving.subtract(&staying);
        let pools = if waits {
            [leaving, empty, staying]
        } else {
            [empty, leaving, staying]
        };
        let mut picked = BitSet::new();
        for pool in pools {
            let left = count.saturating_sub(picked.len() as u32);
            picked.union_with(&self.pick_near(&pool, left.min(pool.len() as u32), &near));
        }
        picked
    }

    /// Picks `count` cores for a guest, `borrowed` of them from owners that lend theirs.
    pub(in crate::sched) fn pick_guest_cores(
        &self,
        count: u32,
        borrowed: u32,
        devices: &[DeviceAlloc],
    ) -> BitSet {
        let near = self.next_to(devices);
        let pick = |from: &BitSet, count: u32| {
            let mut pool = from.clone();
            pool.subtract(&self.company.guests.cores);
            self.pick_near(&pool, count, &near)
        };
        let mut picked = pick(&self.free_cores, count - borrowed);
        picked.union_with(&pick(&self.company.lent_cores, borrowed));
        picked
    }
}
