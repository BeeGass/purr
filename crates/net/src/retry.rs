//! Bounded `NotLeader` redirect discovery and retry policy (`T5.1.3.5`).
//!
//! Ensures clients and node daemons follow legitimate standby redirects to the
//! current Primary epoch while refusing loops, stale epochs, and unbounded hops.

use std::collections::BTreeSet;
use std::fmt;
use std::time::Duration;

pub mod sdk;

/// Default maximum redirect hops before failing closed.
pub const DEFAULT_MAX_HOPS: usize = 5;

/// Leader redirect returned by a standby controller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Redirect {
    /// Epoch observed by the standby controller.
    pub epoch: u64,
    /// Endpoint address (`host:port` or Unix path) of the suspected Primary.
    pub leader_addr: String,
}

/// Reason redirect following terminated without reaching a Primary.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RedirectError {
    /// Standby advertised an empty leader endpoint.
    EmptyTarget,
    /// Exceeded configured maximum hop budget.
    TooManyHops(usize),
    /// Redirect pointed back to an endpoint already visited during this call.
    LoopDetected(String),
    /// Standby advertised an epoch strictly lower than one already observed.
    StaleEpoch {
        /// Incoming redirect epoch.
        got: u64,
        /// Highest epoch observed so far.
        observed: u64,
    },
}

impl fmt::Display for RedirectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyTarget => f.write_str("standby returned empty leader redirect"),
            Self::TooManyHops(n) => write!(f, "exceeded maximum leader redirect hops ({n})"),
            Self::LoopDetected(addr) => write!(f, "leader redirect loop detected at '{addr}'"),
            Self::StaleEpoch { got, observed } => {
                write!(f, "stale redirect epoch {got} < observed {observed}")
            }
        }
    }
}

impl std::error::Error for RedirectError {}

/// Tracks visited endpoints, monotonic epoch, and bounded backoff across redirects.
#[derive(Clone, Debug)]
pub struct RedirectTracker {
    max_hops: usize,
    observed_epoch: u64,
    visited: BTreeSet<String>,
    hops: usize,
    base_delay: Duration,
    max_delay: Duration,
}

impl RedirectTracker {
    /// Create a new tracker starting from `initial_addr` and `max_hops`.
    #[must_use]
    pub fn new(initial_addr: impl Into<String>, max_hops: usize) -> Self {
        let mut visited = BTreeSet::new();
        visited.insert(initial_addr.into());
        Self {
            max_hops: max_hops.max(1),
            observed_epoch: 0,
            visited,
            hops: 0,
            base_delay: Duration::from_millis(25),
            max_delay: Duration::from_secs(1),
        }
    }

    /// Validate a redirect target and return the bounded retry backoff delay.
    ///
    /// # Errors
    ///
    /// Returns [`RedirectError`] if the target address is empty, the epoch regressed, a redirect
    /// loop is detected, or `max_hops` is exhausted.
    pub fn follow(&mut self, redirect: &Redirect) -> Result<Duration, RedirectError> {
        let addr = redirect.leader_addr.trim();
        if addr.is_empty() {
            return Err(RedirectError::EmptyTarget);
        }
        if redirect.epoch < self.observed_epoch {
            return Err(RedirectError::StaleEpoch {
                got: redirect.epoch,
                observed: self.observed_epoch,
            });
        }
        if self.visited.contains(addr) {
            return Err(RedirectError::LoopDetected(addr.to_owned()));
        }
        if self.hops >= self.max_hops {
            return Err(RedirectError::TooManyHops(self.max_hops));
        }
        self.observed_epoch = redirect.epoch;
        self.visited.insert(addr.to_owned());
        let shift = u32::try_from(self.hops.min(6)).unwrap_or(6);
        self.hops += 1;
        let factor = 1_u32.checked_shl(shift).unwrap_or(64);
        Ok(self.base_delay.saturating_mul(factor).min(self.max_delay))
    }

    /// Number of redirects followed so far.
    #[must_use]
    pub const fn hops(&self) -> usize {
        self.hops
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redirect_tracker_follows_valid_and_rejects_loops_and_stale_epochs() {
        let mut t = RedirectTracker::new("ctl-1:6817", 2);
        let d1 = t.follow(&Redirect {
            epoch: 2,
            leader_addr: "ctl-2:6817".into(),
        });
        assert_eq!(d1, Ok(Duration::from_millis(25)));

        // Loop back to ctl-1 rejected.
        assert_eq!(
            t.follow(&Redirect {
                epoch: 2,
                leader_addr: "ctl-1:6817".into(),
            }),
            Err(RedirectError::LoopDetected("ctl-1:6817".into()))
        );

        // Stale epoch rejected.
        assert_eq!(
            t.follow(&Redirect {
                epoch: 1,
                leader_addr: "ctl-3:6817".into(),
            }),
            Err(RedirectError::StaleEpoch {
                got: 1,
                observed: 2
            })
        );

        // Valid second hop succeeds; third exceeds max_hops=2.
        let d2 = t.follow(&Redirect {
            epoch: 3,
            leader_addr: "ctl-3:6817".into(),
        });
        assert_eq!(d2, Ok(Duration::from_millis(50)));
        assert_eq!(
            t.follow(&Redirect {
                epoch: 3,
                leader_addr: "ctl-4:6817".into(),
            }),
            Err(RedirectError::TooManyHops(2))
        );
    }
}
