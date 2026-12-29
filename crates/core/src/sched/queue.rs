//! Eligible jobs in the order they are considered.

use std::collections::HashMap;

use super::Waiting;
use crate::ids::JobId;
use crate::job::Reason;
use crate::time::Time;

/// Sort key: higher tier first, then higher priority, then lower job id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Rank(u64, u32);

impl Rank {
    pub(super) const fn new(tier: u16, priority: u32, job: JobId) -> Self {
        let tier = (u16::MAX - tier) as u64;
        Self(tier << 32 | (u32::MAX - priority) as u64, job.0)
    }

    pub(super) const fn priority(self) -> u32 {
        u32::MAX - self.0 as u32
    }

    /// The same job in the same tier with another priority.
    #[must_use]
    pub(super) const fn with_priority(self, priority: u32) -> Self {
        let tier = self.0 & !(u32::MAX as u64);
        Self(tier | (u32::MAX - priority) as u64, self.1)
    }
}

/// One job in one partition.
#[derive(Clone, Copy, Debug)]
pub(super) struct Entry {
    pub(super) rank: Rank,
    pub(super) job: JobId,
    pub(super) shape: u32,
    /// Job id of the array if the array limits how many tasks run at once.
    pub(super) throttle: Option<JobId>,
    /// The limits that hold for it, zero for none.
    pub(super) profile: u32,
    /// Last possible start. Kept out of the shared resource shape.
    pub(super) latest: Time,
    /// Last reason reported for the job.
    pub(super) reason: Reason,
    dead: bool,
}

impl Entry {
    pub(super) const fn new(rank: Rank, job: JobId, shape: u32, throttle: Option<JobId>) -> Self {
        Self {
            rank,
            job,
            shape,
            throttle,
            profile: 0,
            latest: Time::FAR,
            reason: Reason::None,
            dead: false,
        }
    }

    pub(super) const fn is_live(&self) -> bool {
        !self.dead
    }
}

/// A sorted vector. Removal only marks entries, so that a scan can continue across it and
/// removing many jobs does not move the rest of the queue each time.
#[derive(Clone, Debug, Default)]
pub(super) struct Queue {
    entries: Vec<Entry>,
    dead: usize,
}

impl Queue {
    /// Live entries.
    pub(super) fn len(&self) -> usize {
        self.entries.len() - self.dead
    }

    /// Positions, including removed entries.
    pub(super) fn slots(&self) -> usize {
        self.entries.len()
    }

    pub(super) fn get(&self, slot: usize) -> &Entry {
        &self.entries[slot]
    }

    /// Notes why the job at a position waits. Returns that if it is news.
    pub(super) fn set_reason(&mut self, slot: usize, reason: Reason) -> Option<Waiting> {
        let entry = &mut self.entries[slot];
        let job = entry.job;
        let old = std::mem::replace(&mut entry.reason, reason);
        (old != reason).then_some(Waiting { job, reason })
    }

    /// Adds an entry and returns its position.
    pub(super) fn insert(&mut self, entry: Entry) -> usize {
        // New jobs nearly always go to the end.
        let at = if self.entries.last().is_none_or(|e| e.rank <= entry.rank) {
            self.entries.len()
        } else {
            self.entries.partition_point(|e| e.rank <= entry.rank)
        };
        self.entries.insert(at, entry);
        at
    }

    /// The positions of the live entries with this rank: a job has one for each partition of
    /// the same tier.
    pub(super) fn ranked(&self, rank: Rank) -> impl Iterator<Item = usize> {
        let first = self.entries.partition_point(|e| e.rank < rank);
        let same = move |i: &usize| self.entries[*i].rank == rank;
        let slots = (first..self.entries.len()).take_while(same);
        slots.filter(|i| self.entries[*i].is_live())
    }

    /// Why the job with this rank waits, in each partition where that is known.
    pub(super) fn reasons(&self, rank: Rank) -> impl Iterator<Item = Reason> {
        let all = self.ranked(rank).map(|i| self.entries[i].reason);
        all.filter(|r| *r != Reason::None)
    }

    /// Removes the entry with this rank and returns the position it had.
    pub(super) fn remove(&mut self, rank: Rank) -> Option<usize> {
        let slot = self.ranked(rank).next()?;
        self.kill(slot);
        Some(slot)
    }

    /// Removes the entry at a position.
    pub(super) fn kill(&mut self, slot: usize) {
        let entry = &mut self.entries[slot];
        if !entry.dead {
            entry.dead = true;
            self.dead += 1;
        }
    }

    /// Gives jobs other priorities, and puts all in order at once. Positions change.
    pub(super) fn rerank(&mut self, new: &HashMap<JobId, u32>) {
        for entry in &mut self.entries {
            if let Some(&priority) = new.get(&entry.job) {
                entry.rank = entry.rank.with_priority(priority);
            }
        }
        self.entries.sort_by_key(|e| e.rank);
    }

    /// Gives the shapes of all entries other numbers.
    pub(super) fn renumber(&mut self, mut new: impl FnMut(u32) -> u32) {
        self.entries.retain(Entry::is_live);
        self.dead = 0;
        for entry in &mut self.entries {
            entry.shape = new(entry.shape);
        }
    }

    /// Drops removed entries for good if they are worth the work. Positions change.
    pub(super) fn compact(&mut self) {
        if self.dead > 32 && self.dead * 4 > self.entries.len() {
            self.entries.retain(Entry::is_live);
            self.dead = 0;
        }
    }

    /// Live entries in order.
    pub(super) fn iter(&self) -> impl Iterator<Item = &Entry> {
        self.entries.iter().filter(|e| e.is_live())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(tier: u16, priority: u32, job: u32) -> Entry {
        let job = JobId(job);
        Entry::new(Rank::new(tier, priority, job), job, 0, None)
    }

    fn order(q: &Queue) -> Vec<u32> {
        q.iter().map(|e| e.job.0).collect()
    }

    #[test]
    fn orders_by_tier_then_priority_then_age() {
        let mut q = Queue::default();
        for e in [
            entry(1, 5, 3),
            entry(1, 5, 1),
            entry(1, 9, 4),
            entry(2, 0, 9),
        ] {
            q.insert(e);
        }
        assert_eq!(order(&q), [9, 4, 1, 3]);
    }

    #[test]
    fn removal_keeps_positions_until_compaction() {
        let mut q = Queue::default();
        for i in 0..200 {
            assert_eq!(q.insert(entry(1, 1, i)), i as usize);
        }
        for i in 0..100 {
            assert_eq!(q.remove(Rank::new(1, 1, JobId(i))), Some(i as usize));
        }
        assert_eq!(q.remove(Rank::new(1, 1, JobId(5))), None);
        assert_eq!((q.len(), q.slots()), (100, 200));
        q.compact();
        assert_eq!((q.len(), q.slots()), (100, 100));
        assert_eq!(order(&q)[0], 100);
    }
}
