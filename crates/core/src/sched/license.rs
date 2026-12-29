//! Who holds licences, and who is going to.
//!
//! What is free of each is kept over time like the free resources of a node: with the running
//! jobs in one skyline, and with the pass's plans as well in another. A job starts or is
//! planned only if its licences are there for as long as it may run, so a job with a plan is
//! not delayed by one behind it that takes them first.
//!
//! A reservation withholds its licences from all others while it is on, and what anybody holds
//! comes out of the rest. Slurm counts them in the same way.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use super::node::Demand;
use super::shape::Shape;
use super::skyline::Skyline;
use super::{INSTANT, Impossible, Scheduler};
use crate::ids::{JobId, NodeIdx};
use crate::license;
use crate::reserve::{Period, Stay};
use crate::time::{Span, Time};

/// Licences are counted from this, so that a count that a new configuration has lowered below
/// what jobs hold goes below it without leaving the range of the numbers.
const ZERO: u32 = 1 << 31;

/// How often the reservations are looked at beyond the changes that jobs make, before a time
/// that suits is taken not to exist. Some that come again and again would keep a search going.
const TURNS: usize = 200;

/// Licences by their position in the configuration, and how many of each.
pub(super) type List = Vec<(u16, u32)>;

/// What a job needs: any one of these lists, and all of it. A job that needs none has no list.
pub(super) type Needs = Vec<List>;

/// A choice between software licences never gives a choice between budgets.
pub(super) fn require_all(needs: &mut Needs, shared: &[(u16, u32)]) {
    if shared.is_empty() {
        return;
    }
    if needs.is_empty() {
        needs.push(Vec::new());
    }
    for option in needs {
        option.extend_from_slice(shared);
    }
}

/// What a job keeps in this pass's plans, from when until when.
pub(super) type Planned = (List, Time, Time);

/// From when a job is to start, where, and with which alternative of its licences.
pub(super) type Found = (Time, Vec<(NodeIdx, Demand)>, usize);

#[derive(Clone, Debug, Default)]
pub(super) struct Pool {
    names: Arc<[String]>,
    /// A large change to site policy can exceed the signed planning range.
    blocked: BTreeSet<u16>,
    total: Vec<u32>,
    /// Jobs may ask for more than there are, and wait.
    allow_over: bool,
    /// Free of each, counted from [`ZERO`], with what running jobs hold.
    base: Skyline,
    /// The same with this pass's plans.
    plan: Skyline,
    planned: bool,
    /// The one plan of each job that has one. One in several partitions would else stand in its
    /// own way.
    plans: HashMap<JobId, Planned>,
    /// What each job holds, and until when.
    holds: HashMap<JobId, (List, Time)>,
    by_end: BTreeSet<(Time, JobId)>,
    /// What each reservation withholds while it is on, by its position among them.
    kept: Vec<(u16, Period, List)>,
}

impl Pool {
    /// The configured licences, none of them held.
    pub(super) fn new(configured: &[(String, u32)], allow_over: bool, now: Time) -> Self {
        let total: Vec<u32> = configured.iter().map(|c| c.1.min(ZERO - 1)).collect();
        let free: Vec<u32> = total.iter().map(|t| ZERO + t).collect();
        Self {
            names: configured.iter().map(|c| c.0.clone()).collect(),
            total,
            allow_over,
            base: Skyline::new(now, &free),
            ..Self::default()
        }
    }

    pub(super) fn position(&self, name: &str) -> Option<u16> {
        let at = self.names.iter().position(|n| n == name)?;
        u16::try_from(at).ok()
    }

    /// What a request needs, or what is wrong with it. More than there are is wrong too unless
    /// that is allowed, in which case the job waits for a configuration that has them.
    pub(super) fn needs(&self, text: &str) -> Result<Needs, String> {
        let wanted = license::parse(text).ok_or_else(|| format!("cannot read \"{text}\""))?;
        let mut items = Vec::with_capacity(wanted.items.len());
        for (name, count) in wanted.items {
            if name.starts_with(crate::budget::PREFIX) {
                return Err("use capacity options for site budgets".into());
            }
            let at = self
                .position(name)
                .ok_or_else(|| format!("there is no license \"{name}\""))?;
            let total = self.total[usize::from(at)];
            if count > total && !self.allow_over {
                return Err(format!(
                    "{count} of license \"{name}\" requested, the cluster has {total}"
                ));
            }
            items.push((count > 0).then_some((at, count)));
        }
        Ok(if items.is_empty() {
            Vec::new()
        } else if wanted.any {
            items.into_iter().map(|i| i.into_iter().collect()).collect()
        } else {
            vec![items.into_iter().flatten().collect()]
        })
    }

    /// The names and counts of a list, as the record of an allocation has them.
    pub(super) fn named(&self, list: &[(u16, u32)]) -> Vec<(String, u32)> {
        let named = list
            .iter()
            .map(|(at, n)| (self.names[usize::from(*at)].clone(), *n));
        named.collect()
    }

    /// The list of such a record. Licences that are no longer configured are left out.
    pub(super) fn positions(&self, named: &[(String, u32)]) -> Vec<(u16, u32)> {
        let known = named
            .iter()
            .filter_map(|(name, n)| Some((self.position(name)?, *n)));
        known.collect()
    }

    /// Withholds licences from all but a reservation's jobs while it is on.
    pub(super) fn keep(&mut self, holder: u16, period: Period, licenses: &[(String, u32)]) {
        let list = self.positions(licenses);
        if !list.is_empty() {
            self.kept.push((holder, period, list));
        }
    }

    // --- over time ------------------------------------------------------------------

    /// Forgets this pass's plans.
    pub(super) fn reset_plan(&mut self, now: Time) {
        self.planned = false;
        self.plans.clear();
        if !self.total.is_empty() {
            self.base.advance(now);
        }
    }

    fn sky(&self) -> &Skyline {
        if self.planned { &self.plan } else { &self.base }
    }

    fn amount(&self, list: &[(u16, u32)]) -> Vec<u32> {
        let mut amount = vec![0; self.total.len()];
        for (at, n) in list {
            if !self.blocked.contains(at) {
                amount[usize::from(*at)] = *n;
            }
        }
        amount
    }

    /// What has to be free of one, counted from [`ZERO`], for a job in a reservation or in
    /// none to get so many at a time.
    fn floor(&self, at: u16, count: u32, holder: Option<u16>, time: Time) -> u32 {
        let others = self.kept.iter().filter(|k| Some(k.0) != holder);
        let withheld = others
            .filter(|k| k.1.is_on(time))
            .flat_map(|k| &k.2)
            .filter(|(l, _)| *l == at);
        withheld.fold(ZERO.saturating_add(count), |sum, (_, n)| {
            sum.saturating_add(*n)
        })
    }

    /// The first instant from `from` until `until` at which the list is not there, if any.
    pub(super) fn lacks(
        &self,
        want: &[(u16, u32)],
        holder: Option<u16>,
        from: Time,
        until: Time,
    ) -> Option<Time> {
        let sky = self.sky();
        let mut free = vec![0; self.total.len()];
        let mut at = from;
        // Reservations that come and go turn for ever; after so many turns they have shown all.
        for _ in 0..sky.segments() + TURNS {
            sky.window_min(at, at + INSTANT, &mut free);
            let short =
                |(l, n): &(u16, u32)| free[usize::from(*l)] < self.floor(*l, *n, holder, at);
            if want.iter().any(short) {
                return Some(at);
            }
            at = self.next_change(at).filter(|t| *t < until)?;
        }
        None
    }

    /// The first instant after `after` at which what is free may change.
    fn next_change(&self, after: Time) -> Option<Time> {
        let turns = self.kept.iter().filter_map(|k| k.1.turn(after));
        self.sky().next_change(after).into_iter().chain(turns).min()
    }

    /// Hardware pool names are reserved, so software reservations cannot
    /// withhold them. The skyline includes running jobs and backfill plans.
    pub(super) fn available_mib(&self, index: u16, from: Time, until: Time) -> u32 {
        let mut low = vec![0; self.total.len()];
        self.sky().window_min(from, until, &mut low);
        low.get(usize::from(index))
            .copied()
            .unwrap_or(0)
            .saturating_sub(ZERO)
    }

    /// The first of the alternatives that is there from `from` until `until`.
    pub(super) fn choose(
        &self,
        needs: &Needs,
        holder: Option<u16>,
        from: Time,
        until: Time,
    ) -> Option<usize> {
        needs
            .iter()
            .position(|want| want.is_empty() || self.lacks(want, holder, from, until).is_none())
    }

    /// The earliest time from `from` on at which one of the alternatives is there for as long
    /// as a run would stay, and which.
    pub(super) fn earliest(
        &self,
        needs: &Needs,
        holder: Option<u16>,
        stay: Stay,
        from: Time,
    ) -> Option<(Time, usize)> {
        let each = needs.iter().enumerate();
        let found = each.filter_map(|(i, want)| {
            let at = self.earliest_of(want, holder, stay, from)?;
            Some((at, i))
        });
        found.min()
    }

    fn earliest_of(
        &self,
        want: &[(u16, u32)],
        holder: Option<u16>,
        stay: Stay,
        from: Time,
    ) -> Option<Time> {
        if want.is_empty() {
            return Some(from);
        }
        if self.kept.is_empty() {
            let mut low = vec![0; self.total.len()];
            let fits = |free: &[u32]| {
                want.iter()
                    .all(|(l, n)| free[usize::from(*l)] >= ZERO.saturating_add(*n))
            };
            let until = |at| stay.until(at);
            return self.sky().earliest_until(from, until, &mut low, fits);
        }
        let mut at = from;
        for _ in 0..self.sky().segments() + TURNS {
            match self.lacks(want, holder, at, stay.until(at)) {
                None => return Some(at),
                Some(short) => at = self.next_change(short)?,
            }
        }
        None
    }

    /// Lets a job that is to start later keep licences from one time until another, unless it
    /// has a plan that starts no later already.
    pub(super) fn reserve(&mut self, job: JobId, list: &[(u16, u32)], from: Time, until: Time) {
        if list.is_empty() || self.plans.get(&job).is_some_and(|p| p.1 <= from) {
            return;
        }
        self.set_aside(job);
        if !self.planned {
            self.plan.copy_from(&self.base);
            self.planned = true;
        }
        let amount = self.amount(list);
        self.plan.take(from, until, &amount);
        self.plans.insert(job, (list.to_vec(), from, until));
    }

    /// True if any job currently holds a licence plan in this pass.
    pub(crate) fn has_plans(&self) -> bool {
        !self.plans.is_empty()
    }

    /// Takes the plan of a job out, while it is looked at again.
    pub(super) fn set_aside(&mut self, job: JobId) -> Option<Planned> {
        if self.plans.is_empty() {
            return None;
        }
        let plan = self.plans.remove(&job)?;
        let amount = self.amount(&plan.0);
        self.plan.give(plan.1, plan.2, &amount);
        Some(plan)
    }

    /// Puts a plan back that was set aside, unless the job holds its licences now or has got a
    /// plan that starts no later.
    pub(super) fn put_back(&mut self, job: JobId, plan: Option<Planned>) {
        if let Some((list, from, until)) = plan
            && !self.holds.contains_key(&job)
        {
            self.reserve(job, &list, from, until);
        }
    }

    /// Lets a job that runs hold licences from now until it is expected to end.
    pub(super) fn take(&mut self, job: JobId, list: &[(u16, u32)], now: Time, until: Time) {
        if list.is_empty() {
            return;
        }
        let amount = self.amount(list);
        self.base.advance(now);
        self.base.take(now, until, &amount);
        if self.planned {
            self.plan.take(now, until, &amount);
        }
        self.by_end.insert((until, job));
        self.holds.insert(job, (list.to_vec(), until));
    }

    /// Returns what a job holds. Plans must be reset afterwards.
    pub(super) fn free(&mut self, job: JobId, now: Time) {
        let Some((list, until)) = self.holds.remove(&job) else {
            return;
        };
        self.by_end.remove(&(until, job));
        let amount = self.amount(&list);
        self.base.give(now, until, &amount);
        if self.planned {
            self.plan.give(now, until, &amount);
        }
    }

    /// How many times what is free changes, reservations aside.
    fn changes(&self) -> usize {
        self.sky().segments()
    }

    /// Forgets the plans, so that only what runs counts.
    pub(super) fn forget_plans(&mut self) {
        self.planned = false;
        self.plans.clear();
    }

    /// Changes when a job is expected to give back what it holds. True if that changed
    /// anything.
    pub(super) fn set_end(&mut self, job: JobId, now: Time, until: Time) -> bool {
        let Some((list, old)) = self.holds.get(&job) else {
            return false;
        };
        let old = *old;
        if old == until {
            return false;
        }
        let amount = self.amount(list);
        let mut skies = vec![&mut self.base];
        if self.planned {
            skies.push(&mut self.plan);
        }
        for sky in skies {
            if until > old {
                sky.take(old.max(now), until, &amount);
            } else {
                sky.give(until.max(now), old, &amount);
            }
        }
        if let Some(held) = self.holds.get_mut(&job) {
            held.1 = until;
        }
        self.by_end.remove(&(old, job));
        self.by_end.insert((until, job));
        true
    }

    /// A job that was expected to give back its licences by now and has not.
    pub(super) fn overdue(&self, now: Time) -> Option<JobId> {
        let first = self.by_end.first().filter(|(until, _)| *until <= now);
        first.map(|(_, job)| *job)
    }

    /// A holder past its end holds on until it is gone: it is taken to for a moment more.
    /// At or past [`Time::FAR`] `now + INSTANT` cannot advance past `now`.
    pub(super) fn stretch_overdue(&mut self, now: Time) {
        if now.is_far() {
            return;
        }
        while let Some(job) = self.overdue(now) {
            self.set_end(job, now, now + INSTANT);
        }
    }

    /// Jobs that are expected to give back some of these licences at a time.
    pub(super) fn ending<'a>(
        &'a self,
        at: Time,
        needs: &'a Needs,
    ) -> impl Iterator<Item = JobId> + 'a {
        let ends = self.by_end.range((at, JobId(0))..=(at, JobId(u32::MAX)));
        let holds_one = move |job: &JobId| {
            let held = self.holds.get(job).map_or(&[][..], |h| h.0.as_slice());
            let mut wanted = needs.iter().flatten();
            wanted.any(|(l, _)| held.iter().any(|h| h.0 == *l))
        };
        ends.map(|(_, job)| *job).filter(holds_one)
    }

    /// For each licence of a list, its name, how many are wanted, how many are free now for a
    /// job in this reservation or in none, and how many there are.
    pub(super) fn shortage(
        &self,
        needs: &Needs,
        holder: Option<u16>,
        now: Time,
    ) -> Vec<(String, u32, u32, u32)> {
        let mut free = vec![0; self.total.len()];
        if free.is_empty() {
            return Vec::new();
        }
        self.base.window_min(now, now + INSTANT, &mut free);
        let mut seen = BTreeSet::new();
        let each = needs
            .iter()
            .flatten()
            .filter(|pair| seen.insert(**pair))
            .map(|(l, n)| {
                let at = usize::from(*l);
                let there = free[at].saturating_sub(self.floor(*l, 0, holder, now));
                (self.names[at].clone(), *n, there, self.total[at])
            });
        each.collect()
    }
}

impl Scheduler {
    /// Close only those dimensions too deeply overdrawn for exact time planning.
    /// Recompute them on the next release. The allocations keep their full charges.
    pub(crate) fn guard_debt<'a>(
        &mut self,
        held: impl Iterator<Item = &'a (String, u32)>,
        now: Time,
    ) {
        let mut used = vec![0_u64; self.pool.total.len()];
        for (name, n) in held {
            if let Some(i) = self.pool.position(name) {
                used[usize::from(i)] += u64::from(*n);
            }
        }
        let mut close = vec![0; used.len()];
        for (i, sum) in used.iter().enumerate() {
            if *sum > u64::from(ZERO + self.pool.total[i]) {
                self.pool.blocked.insert(i as u16);
                close[i] = self.pool.total[i];
            }
        }
        if !self.pool.blocked.is_empty() {
            self.pool.base.take(now, Time::FAR, &close);
        }
    }

    pub(crate) fn deep_debt(&self) -> bool {
        !self.pool.blocked.is_empty()
    }

    /// The licences that a running job would hold if it asked for `text` instead, from `now`
    /// until it is expected to end. `None` if they are not there. What is planned for is not
    /// there either, so that an owner cannot take what an earlier job waits for; an operator
    /// can.
    ///
    /// # Errors
    /// Says what is wrong with the request.
    pub fn relicensed(
        &self,
        job: JobId,
        reservation: Option<&str>,
        text: Option<&str>,
        now: Time,
        until: Time,
        operator: bool,
    ) -> Result<Option<Vec<(String, u32)>>, Impossible> {
        let mut needs = match text {
            Some(text) => self.pool.needs(text).map_err(Impossible::License)?,
            None => Vec::new(),
        };
        // Replacing or clearing software licences cannot drop a power or
        // bandwidth reservation that is still in force.
        if let Some((held, _)) = self.pool.holds.get(&job) {
            let shared: List = held
                .iter()
                .copied()
                .filter(|(i, _)| {
                    self.pool.names[usize::from(*i)].starts_with(crate::budget::PREFIX)
                })
                .collect();
            require_all(&mut needs, &shared);
        }
        let holder = reservation.and_then(|name| {
            let at = self.holders.iter().position(|h| h.name == name)?;
            u16::try_from(at).ok()
        });
        let mut pool = self.pool.clone();
        pool.stretch_overdue(now);
        pool.free(job, now);
        if operator {
            pool.forget_plans();
        }
        if needs.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let chosen = pool.choose(&needs, holder, now, until);
        Ok(chosen.map(|i| pool.named(&needs[i])))
    }

    /// Makes a running job hold these licences instead of what it holds.
    pub fn hold_licenses(&mut self, job: JobId, named: &[(String, u32)], now: Time, until: Time) {
        self.pool.free(job, now);
        let list = self.pool.positions(named);
        self.pool.take(job, &list, now, until);
        self.pass.valid = false;
    }

    /// The alternative of its licences that a job of this shape would take if it started now,
    /// or a while later at the latest. `None` if its licences are not there. One that needs
    /// none takes the first of no alternatives.
    pub(super) fn licenses_now(&self, shape: &Shape, now: Time, wait: Span) -> Option<usize> {
        if shape.extras.is_none() && shape.licenses.is_empty() {
            return Some(0);
        }
        if let Some(m) = shape.memory()
            && !self.connected(m)
        {
            return None;
        }
        if shape.licenses.is_empty() {
            return Some(0);
        }
        let until = shape.stay.until_late(now, wait);
        self.pool
            .choose(&shape.licenses, shape.holder(), now, until)
    }

    /// The earliest start after `now`, where, and with which alternative of the licences: a
    /// time at which both the nodes and the licences are there for as long as it may run.
    pub(super) fn earliest_licensed(&mut self, shape: &Shape, now: Time) -> Option<Found> {
        let (has_memory, holder) = match shape.extras.as_deref() {
            None => (false, None),
            Some(e) => {
                if let Some(m) = e.memory
                    && !self.connected(m)
                {
                    return None;
                }
                (e.memory.is_some(), e.holder)
            }
        };
        if shape.licenses.is_empty() {
            let (at, places) = self.earliest(shape, now)?;
            return Some((at, places, 0));
        }
        let mut from = now;
        // Between reservations that come and go the two could miss each other for ever.
        for _ in 0..self.pool.changes() + TURNS {
            let needs = &shape.licenses;
            let (licensed, alternative) = self.pool.earliest(needs, holder, shape.stay, from)?;
            let (at, places) = self.earliest(shape, licensed)?;
            if has_memory {
                let until = shape.stay.until(at);
                // Node availability can move the start beyond a later
                // reservation. Reprice both the time and the actual width.
                let mut next = self.pool.next_change(at);
                if let Some(narrow) = self.bounded_width(shape, at, until) {
                    let found = if places.len() <= narrow.max_nodes as usize {
                        Some((at, places))
                    } else {
                        self.earliest(&narrow, at)
                    };
                    if let Some((fits, places)) = found {
                        if fits > at {
                            next = Some(next.map_or(fits, |n| fits.min(n)));
                        } else if let Some(which) = self.pool.choose(needs, holder, at, until) {
                            let list = shape.charges(which, places.len())?;
                            if self.pool.lacks(&list, holder, at, until).is_none() {
                                return Some((at, places, which));
                            }
                        }
                    }
                }
                from = next?;
                continue;
            }
            if at == licensed {
                return Some((at, places, alternative));
            }
            // The nodes are free only later, when the licences may not be.
            if let Some(alternative) = self.pool.choose(needs, holder, at, shape.stay.until(at)) {
                return Some((at, places, alternative));
            }
            from = at;
        }
        None
    }
}

#[cfg(test)]
mod tests;
