//! Minimize the slowest rank's predicted integer milliseconds, using at
//! least one item per active rank. Rates are thousandths of an item per
//! second, obtained from application progress reports.

use crate::ids::Run;
use serde::{Deserialize, Serialize};

/// A single worker's share of a proposed batch.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Share {
    /// Which worker and attempt should occupy this rank.
    pub worker: Run,
    /// Items to assign.
    pub items: u32,
    /// Measured rate used to make this choice.
    pub rate: u64,
}

/// A hint for one complete membership. The rank order is fastest first.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Balance {
    /// Requested items across all workers.
    pub total: u32,
    /// Minimum feasible predicted duration in integer milliseconds.
    pub ms: u64,
    /// Shares in proposed rank order.
    pub shares: Vec<Share>,
}

/// Number of whole items that fit the time bound, saturated at the largest
/// representable batch. Both input factors can be maximal.
#[must_use]
pub fn capacity(rate: u64, ms: u64) -> u32 {
    (u128::from(rate) * u128::from(ms) / 1_000_000).min(u128::from(u32::MAX)) as u32
}

/// Exact minimax assignment in the constant, independent rate model.
#[must_use]
pub fn distribute(mut rates: Vec<(Run, u64)>, total: u32) -> Option<Balance> {
    if rates.is_empty()
        || rates.len() > super::MAX as usize
        || rates.len() > total as usize
        || rates.iter().any(|r| r.1 == 0)
    {
        return None;
    }
    rates.sort_by_key(|&(_, rate)| std::cmp::Reverse(rate));
    let fits = |ms| {
        let mut count = 0u64;
        for &(_, rate) in &rates {
            let can = capacity(rate, ms);
            if can == 0 {
                return false;
            }
            count += u64::from(can);
        }
        count >= u64::from(total)
    };
    let (mut lo, mut hi) = (0, u64::from(total) * 1_000_000);
    while lo + 1 < hi {
        let mid = lo + (hi - lo) / 2;
        if fits(mid) {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    let mut remaining = total;
    let n = rates.len();
    let shares = rates
        .into_iter()
        .enumerate()
        .map(|(index, (worker, rate))| {
            let keep = (n - index - 1) as u32;
            let items = capacity(rate, hi).min(remaining - keep);
            remaining -= items;
            Share {
                worker,
                items,
                rate,
            }
        })
        .collect();
    (remaining == 0).then_some(Balance {
        total,
        ms: hi,
        shares,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::JobId;

    #[test]
    fn small_three_rank_plans_equal_brute_force() {
        let values = [1000, 1500, 9001, 100_000_000];
        for a in values {
            for b in values {
                for c in values {
                    for total in 3..=17 {
                        let runs = [a, b, c]
                            .into_iter()
                            .enumerate()
                            .map(|(i, rate)| {
                                (
                                    Run {
                                        job: JobId(i as u32 + 1),
                                        attempt: 0,
                                    },
                                    rate,
                                )
                            })
                            .collect();
                        let found = distribute(runs, total).unwrap();
                        let mut best = u64::MAX;
                        for x in 1..total - 1 {
                            for y in 1..total - x {
                                let duration = [(x, a), (y, b), (total - x - y, c)]
                                    .map(|(n, r)| (u64::from(n) * 1_000_000).div_ceil(r));
                                best = best.min(*duration.iter().max().unwrap());
                            }
                        }
                        assert_eq!(found.ms, best);
                        assert_eq!(found.shares.iter().map(|s| s.items).sum::<u32>(), total);
                        assert!(
                            found
                                .shares
                                .iter()
                                .all(|s| s.items != 0 && s.items <= capacity(s.rate, best))
                        );
                    }
                }
            }
        }
        assert_eq!(capacity(u64::MAX, u64::MAX), u32::MAX);
        assert_eq!(distribute(Vec::new(), 1), None);
        assert_eq!(distribute(vec![(Run::default(), 0)], 1), None);
    }
}
