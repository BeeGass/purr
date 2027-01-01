//! Reservations for the oldest eligible wide jobs, never transferable to the narrow queue.
use crate::workload::Job;
use purr_core::ids::JobId;
use std::collections::BTreeSet;

pub(crate) const GATE: u64 = 600;
pub(crate) const CAP: u64 = 1800;
const EXTRA: usize = 2;

pub(crate) fn wide(width: usize, capacity: usize) -> bool {
    // Strictly above one quarter: nine of 32, not eight.
    width > capacity / 4
}

pub(crate) fn select(
    jobs: &[Job],
    pending: &BTreeSet<usize>,
    head: usize,
    capacity: usize,
    now: u64,
) -> Vec<JobId> {
    pending
        .iter()
        .copied()
        .filter(|&i| i != head && wide(jobs[i].nodes, capacity) && now - jobs[i].submit >= GATE)
        .take(EXTRA)
        .map(|i| JobId(i as u32 + 1))
        .collect()
}

/// Absolute priority is reconstructed every pass. Age cannot freeze in a stale snapshot.
pub(crate) fn priority(wait: u64, is_wide: bool, delta: f64, variance: f64) -> u32 {
    let mut tilt = if delta.is_finite() && variance.is_finite() && variance >= 0.0 {
        delta.clamp(-1.0, 1.0) / (1.0 + 4.0 * variance)
    } else {
        0.0
    };
    if is_wide {
        if wait >= GATE {
            tilt = tilt.max(0.0);
        }
        let aged = (wait.saturating_sub(GATE) as f64 / (CAP - GATE) as f64).min(1.0);
        tilt *= 1.0 - aged;
        if wait >= CAP {
            return 2_000_000_000 + wait.min(1_000_000_000) as u32;
        }
    }
    (400_000.0 + 100_000.0 * (wait as f64 / 600.0 + tilt)).clamp(1.0, 1_999_999_999.0) as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn the_age_barrier_damps_both_signs_and_outranks_younger_jobs() {
        assert!(!wide(8, 32) && wide(9, 32));
        let base = priority(GATE, true, 0.0, 0.0);
        assert_eq!(priority(GATE, true, -1.0, 0.1), base);
        assert_eq!(
            priority(CAP, true, -1.0, 0.0),
            priority(CAP, true, 1.0, 0.0)
        );
        assert!(priority(CAP, true, -1.0, 0.0) > priority(CAP - 1, false, 1.0, 0.0));
        assert_eq!(
            priority(0, false, f64::NAN, 0.0),
            priority(0, false, 0.0, 0.0)
        );
        assert!(priority(0, false, 1.0, 2.0) < priority(0, false, 1.0, 0.0));
    }

    #[test]
    fn extras_are_exclusive_and_in_arrival_order() {
        let jobs: Vec<_> = [32, 8, 9, 10, 32, 20]
            .into_iter()
            .enumerate()
            .map(|(id, nodes)| Job {
                id,
                submit: id as u64,
                nodes,
                actual: 1,
                limit: 2,
                group: 0,
                signature: 1,
            })
            .collect();
        let pending = (0..jobs.len()).collect();
        assert!(select(&jobs, &pending, 0, 32, GATE).is_empty());
        assert_eq!(
            select(&jobs, &pending, 0, 32, GATE + 10),
            [JobId(3), JobId(4)]
        );
        assert_eq!(
            select(&jobs, &pending, 2, 32, GATE + 10),
            [JobId(1), JobId(4)]
        );
    }
}
