//! A bounded, deterministic relay tree over node positions in one allocation.

use crate::ids::Run;

/// Maximum number of children assigned to one relay.
pub const MAX: usize = 16;

/// The root has no parent. A cached worker can itself serve as a relay.
#[must_use]
pub fn parent(width: usize, rank: usize) -> Option<usize> {
    if !(1..=MAX).contains(&width) {
        return None;
    }
    Some(rank.checked_sub(1)? / width)
}

/// Outgoing edges that require payloads. Cached children receive no bytes.
pub fn targets(width: usize, rank: usize, hits: &[bool]) -> impl Iterator<Item = usize> + '_ {
    let first = rank.saturating_mul(width).saturating_add(1);
    let last = first.saturating_add(width).min(hits.len());
    (first..last).filter(move |&i| !hits[i] && parent(width, i) == Some(rank))
}

/// A partial scan or a single missing digest prevents the launch.
#[must_use]
pub fn verified(count: usize, reports: &[bool]) -> bool {
    count > 0 && count == reports.len() && reports.iter().all(|v| *v)
}

/// Check one cancellation against the connection's still-armed run and
/// the sender's role. Only the controller opens rank zero. A non-root
/// receives data from the cluster tunnel. Consumption is a separate step.
#[must_use]
pub fn admit_cancel(
    armed: Option<(Run, usize)>,
    offered: Run,
    from_controller: bool,
    verified: bool,
    live: bool,
) -> bool {
    live && verified
        && armed.is_some_and(|(run, rank)| offered == run && from_controller == (rank == 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_missing_non_root_has_exactly_one_sender() {
        for width in 1..=MAX {
            for n in 1..=9 {
                for mask in 0..1usize << n {
                    let hits = (0..n).map(|i| mask & (1 << i) != 0).collect::<Vec<_>>();
                    let mut sent = vec![0; n];
                    for i in 0..n {
                        let targets = targets(width, i, &hits).collect::<Vec<_>>();
                        assert!(targets.len() <= width);
                        for to in targets {
                            assert!(i < to);
                            sent[to] += 1;
                        }
                    }
                    assert_eq!(sent[0], 0);
                    for i in 1..n {
                        assert_eq!(sent[i], usize::from(!hits[i]));
                    }
                }
            }
        }
    }
}
