//! Allocation and launch use the same arithmetic on each physical package.
//! The caller supplies only free units in a measured, permitted CPU set.

/// Logical processors available from a scheduler unit and processors
/// consumed by one complete task. Each may be one CPU or a whole core.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slots {
    /// Usable hardware threads in a single placement unit.
    pub threads: u32,
    /// Logical CPUs per rank, rounded to whole units for core isolation.
    pub per_rank: u32,
    /// At most this many ranks per package. Zero leaves it unrestricted.
    pub cap: u32,
}

impl Slots {
    /// Maximum complete ranks in a package, with no overflow.
    #[must_use]
    pub fn capacity(self, free: u32) -> u32 {
        if self.threads == 0 || self.per_rank == 0 {
            return 0;
        }
        let ranks = u64::from(free) * u64::from(self.threads) / u64::from(self.per_rank);
        let cap = if self.cap == 0 { u32::MAX } else { self.cap };
        ranks.min(u64::from(cap)) as u32
    }

    /// Minimum units on this package. Never rounds a capped request down.
    #[must_use]
    pub fn need(self, tasks: u32) -> Option<u32> {
        if self.threads == 0 || self.per_rank == 0 || self.cap != 0 && tasks > self.cap {
            return None;
        }
        let n = (u64::from(tasks) * u64::from(self.per_rank)).div_ceil(u64::from(self.threads));
        u32::try_from(n).ok()
    }
}

/// Distribute in socket order, one rank at a time, up to each measured
/// capacity. Find the last complete round without a loop per rank.
#[must_use]
pub fn deal(capacities: &[u32], tasks: u32) -> Option<Vec<u32>> {
    let at = |round| {
        capacities
            .iter()
            .map(|&n| u64::from(n.min(round)))
            .sum::<u64>()
    };
    if at(tasks) < u64::from(tasks) {
        return None;
    }
    let (mut low, mut high) = (0, tasks);
    while low < high {
        let mid = low + (high - low).div_ceil(2);
        if at(mid) <= u64::from(tasks) {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    let mut extra = tasks - at(low) as u32;
    Some(
        capacities
            .iter()
            .map(|&n| {
                let next = u32::from(n > low && extra > 0);
                extra -= next;
                low.min(n) + next
            })
            .collect(),
    )
}
