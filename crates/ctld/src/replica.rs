//! Horizontal snapshot read-replica follower server with `ReadBarrier` fencing (`T5.3.2.1`).
//!
//! Replicas answer read-only queries against immutable `Arc<State>` snapshots
//! published at monotonic log sequences. Any query requesting a `min_seq` newer
//! than the replica's current snapshot fails closed with `StaleReplica` so callers
//! can fall back to the Primary or wait for catch-up without serving stale reads.

use std::fmt;
use std::sync::Arc;

use purr_core::ids::JobId;
use purr_core::state::State;

/// Snapshot served by one read-replica follower.
#[derive(Clone, Debug)]
pub struct ReplicaSnapshot {
    /// Monotonic log sequence represented by this snapshot.
    pub seq: u64,
    /// Immutable cluster state at `seq`.
    pub state: Arc<State>,
}

/// Error returned when a replica cannot satisfy a query's `ReadBarrier`.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplicaError {
    /// Replica has not yet loaded any snapshot.
    NotReady,
    /// Caller required `min_seq`, but replica is only at `have_seq`.
    Stale {
        /// Required barrier sequence.
        min_seq: u64,
        /// Replica's current snapshot sequence.
        have_seq: u64,
    },
}

impl fmt::Display for ReplicaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotReady => f.write_str("read replica has no published snapshot"),
            Self::Stale { min_seq, have_seq } => {
                write!(
                    f,
                    "read replica stale: have seq {have_seq} < barrier {min_seq}"
                )
            }
        }
    }
}

impl std::error::Error for ReplicaError {}

/// Follower holding the newest published immutable snapshot for lock-free queries.
#[derive(Clone, Debug, Default)]
pub struct ReadReplica {
    current: Option<ReplicaSnapshot>,
    queries_served: u64,
    barrier_rejections: u64,
}

impl ReadReplica {
    /// Publish a newer snapshot; ignores strictly older sequences to guarantee monotonicity.
    pub fn publish(&mut self, seq: u64, state: Arc<State>) -> bool {
        if self.current.as_ref().is_some_and(|c| seq <= c.seq) {
            return false;
        }
        self.current = Some(ReplicaSnapshot { seq, state });
        true
    }

    /// Current published sequence (`None` before first snapshot).
    #[must_use]
    pub fn seq(&self) -> Option<u64> {
        self.current.as_ref().map(|c| c.seq)
    }

    /// Execute a read-only query after checking `min_seq` against the snapshot barrier.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicaError::NotReady`] if no snapshot has been published or
    /// [`ReplicaError::Stale`] if the replica's sequence is below `min_seq`.
    pub fn query<T>(
        &mut self,
        min_seq: u64,
        run: impl FnOnce(&State, u64) -> T,
    ) -> Result<(u64, T), ReplicaError> {
        let Some(snap) = &self.current else {
            self.barrier_rejections = self.barrier_rejections.saturating_add(1);
            return Err(ReplicaError::NotReady);
        };
        if snap.seq < min_seq {
            self.barrier_rejections = self.barrier_rejections.saturating_add(1);
            return Err(ReplicaError::Stale {
                min_seq,
                have_seq: snap.seq,
            });
        }
        self.queries_served = self.queries_served.saturating_add(1);
        Ok((snap.seq, run(&snap.state, snap.seq)))
    }

    /// Convenience read-only lookup counting jobs visible at `min_seq`.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicaError`] if the replica is not ready or lags `min_seq`.
    pub fn job_count(&mut self, min_seq: u64) -> Result<(u64, usize), ReplicaError> {
        self.query(min_seq, |st, _| st.jobs.len())
    }

    /// Convenience read-only check whether `job` exists at `min_seq`.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicaError`] if the replica is not ready or lags `min_seq`.
    pub fn has_job(&mut self, min_seq: u64, job: JobId) -> Result<(u64, bool), ReplicaError> {
        self.query(min_seq, |st, _| st.jobs.get(job).is_some())
    }

    /// Cumulative `(queries_served, barrier_rejections)` counters.
    #[must_use]
    pub const fn stats(&self) -> (u64, u64) {
        (self.queries_served, self.barrier_rejections)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replica_enforces_monotonic_snapshots_and_read_barriers() {
        let mut rep = ReadReplica::default();
        assert_eq!(rep.job_count(0), Err(ReplicaError::NotReady));

        assert!(rep.publish(10, Arc::new(State::default())));
        // Older or equal sequence ignored.
        assert!(!rep.publish(9, Arc::new(State::default())));
        assert!(!rep.publish(10, Arc::new(State::default())));
        assert_eq!(rep.seq(), Some(10));

        assert_eq!(rep.job_count(10), Ok((10, 0)));
        assert_eq!(
            rep.job_count(11),
            Err(ReplicaError::Stale {
                min_seq: 11,
                have_seq: 10
            })
        );
        assert!(rep.publish(12, Arc::new(State::default())));
        assert_eq!(rep.has_job(11, JobId(1)), Ok((12, false)));
        assert_eq!(rep.stats(), (2, 2));
    }
}
