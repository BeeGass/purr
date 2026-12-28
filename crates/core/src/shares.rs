//! GPU memory in whole MiB. The controller and the job supervisor must use the same
//! rounding rule, even when a card's memory is not a multiple of its shard count.

/// Memory allowed to a job with `held` of the `parts` shards of this card.
#[must_use]
pub fn allowance(total: u64, parts: u32, held: u32) -> u64 {
    if parts == 0 {
        return 0;
    }
    let amount = u128::from(total) * u128::from(held.min(parts));
    (amount / u128::from(parts)) as u64
}

/// Largest aggregate guest allocation whose allowance fits in `free` MiB. A card
/// without a measurable MiB per shard does not lend. See PurrProofs.Lending.
#[must_use]
pub fn offer(total: u64, parts: u32, free: u64) -> u32 {
    if parts == 0 || total < u64::from(parts) {
        return 0;
    }
    if free >= total {
        return parts;
    }
    // floor(count * total / parts) <= free iff count * total < (free + 1) * parts.
    // The product fits in 96 bits. As free < total the quotient is below parts.
    let last = (u128::from(free) + 1) * u128::from(parts) - 1;
    (last / u128::from(total)) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_small_budget_has_the_largest_safe_offer() {
        for total in 1..=80_u64 {
            for parts in 1..=total as u32 {
                for free in 0..=total {
                    let want = (0..=parts)
                        .rev()
                        .find(|&n| total * u64::from(n) / u64::from(parts) <= free);
                    assert_eq!(Some(offer(total, parts, free)), want);
                }
            }
        }
    }

    #[test]
    fn zero_unknown_and_extreme_capacities() {
        assert_eq!(offer(0, 0, 0), 0);
        assert_eq!(offer(3, 4, 3), 0);
        assert_eq!(offer(11, 4, 6), 2);
        assert_eq!(offer(u64::MAX, u32::MAX, u64::MAX - 1), u32::MAX - 1);
        assert_eq!(allowance(u64::MAX, u32::MAX, u32::MAX), u64::MAX);
        assert_eq!(allowance(11, 4, 3), 8);
        assert_eq!(allowance(11, 0, 3), 0);
    }
}
