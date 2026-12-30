//! Burst-buffer reservation, staging, and fail-closed fencing state machine (`T6.2.3.1`).
//!
//! Ensures reserved capacity is conserved across restarts, stage-in failures block
//! job launch, and stage-out failures fence teardown until operator release.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::ids::JobId;

/// Lifecycle phase of a job's burst-buffer reservation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BbPhase {
    /// Capacity reserved; stage-in not yet complete.
    Reserved,
    /// Stage-in running.
    StagingIn,
    /// Ready for job execution.
    Ready,
    /// Stage-in failed; job must not launch and capacity stays fenced until teardown.
    StageInFailed,
    /// Stage-out running after job exit.
    StagingOut,
    /// Stage-out failed; automatic teardown is refused to prevent data loss.
    StageOutFailed,
    /// Torn down and capacity released.
    Released,
}

/// Durable burst-buffer claim tracked per job.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BbClaim {
    /// Owning job.
    pub job: JobId,
    /// Named pool.
    pub pool: String,
    /// Reserved capacity in GiB.
    pub gib: u64,
    /// Current lifecycle phase.
    pub phase: BbPhase,
}

/// Error returned when a burst-buffer transition violates capacity or safety rules.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum BbError {
    /// Pool is unknown or lacks sufficient free GiB.
    InsufficientCapacity {
        /// Pool name.
        pool: String,
        /// Requested GiB.
        want: u64,
        /// Free GiB.
        free: u64,
    },
    /// Job already holds a burst-buffer claim.
    AlreadyReserved(JobId),
    /// Referenced claim does not exist.
    NotFound(JobId),
    /// Transition is illegal or fenced from the current phase.
    InvalidPhase {
        /// Job id.
        job: JobId,
        /// Current phase.
        phase: BbPhase,
        /// Requested action.
        action: &'static str,
    },
}

impl fmt::Display for BbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InsufficientCapacity { pool, want, free } => {
                write!(
                    f,
                    "burst buffer pool '{pool}' needs {want} GiB (free {free})"
                )
            }
            Self::AlreadyReserved(job) => write!(f, "job {job} already reserved burst buffer"),
            Self::NotFound(job) => write!(f, "burst buffer claim for job {job} not found"),
            Self::InvalidPhase { job, phase, action } => {
                write!(f, "cannot {action} burst buffer for job {job} in {phase:?}")
            }
        }
    }
}

impl std::error::Error for BbError {}

/// Pool book tracking total capacity, allocated GiB, and per-job claims.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BurstBufferBook {
    pools: BTreeMap<String, u64>,
    used: BTreeMap<String, u64>,
    claims: BTreeMap<JobId, BbClaim>,
}

impl BurstBufferBook {
    /// Configure a pool's total capacity in GiB.
    pub fn set_pool(&mut self, name: impl Into<String>, total_gib: u64) {
        self.pools.insert(name.into(), total_gib);
    }

    /// Free capacity remaining in `pool`.
    #[must_use]
    pub fn free_gib(&self, pool: &str) -> u64 {
        let total = self.pools.get(pool).copied().unwrap_or(0);
        let used = self.used.get(pool).copied().unwrap_or(0);
        total.saturating_sub(used)
    }

    /// Reserve `gib` from `pool` for `job`.
    ///
    /// # Errors
    ///
    /// Returns [`BbError::AlreadyReserved`] if `job` already holds a claim or
    /// [`BbError::InsufficientCapacity`] if `gib == 0` or exceeds `free_gib(pool)`.
    pub fn reserve(&mut self, job: JobId, pool: &str, gib: u64) -> Result<(), BbError> {
        if self.claims.contains_key(&job) {
            return Err(BbError::AlreadyReserved(job));
        }
        let free = self.free_gib(pool);
        if gib == 0 || gib > free {
            return Err(BbError::InsufficientCapacity {
                pool: pool.to_owned(),
                want: gib,
                free,
            });
        }
        *self.used.entry(pool.to_owned()).or_insert(0) += gib;
        self.claims.insert(
            job,
            BbClaim {
                job,
                pool: pool.to_owned(),
                gib,
                phase: BbPhase::Reserved,
            },
        );
        Ok(())
    }

    /// Advance `Reserved -> StagingIn`.
    ///
    /// # Errors
    ///
    /// Returns [`BbError`] if `job` has no claim or is not in [`BbPhase::Reserved`].
    pub fn begin_stage_in(&mut self, job: JobId) -> Result<(), BbError> {
        transition(
            &mut self.claims,
            job,
            BbPhase::Reserved,
            BbPhase::StagingIn,
            "begin stage-in",
        )
    }

    /// Complete stage-in (`ok = true -> Ready`, `ok = false -> StageInFailed`).
    ///
    /// # Errors
    ///
    /// Returns [`BbError`] if `job` has no claim or is not in [`BbPhase::StagingIn`].
    pub fn finish_stage_in(&mut self, job: JobId, ok: bool) -> Result<(), BbError> {
        let next = if ok {
            BbPhase::Ready
        } else {
            BbPhase::StageInFailed
        };
        transition(
            &mut self.claims,
            job,
            BbPhase::StagingIn,
            next,
            "finish stage-in",
        )
    }

    /// Advance `Ready -> StagingOut` after job finishes.
    ///
    /// # Errors
    ///
    /// Returns [`BbError`] if `job` has no claim or is not in [`BbPhase::Ready`].
    pub fn begin_stage_out(&mut self, job: JobId) -> Result<(), BbError> {
        transition(
            &mut self.claims,
            job,
            BbPhase::Ready,
            BbPhase::StagingOut,
            "begin stage-out",
        )
    }

    /// Complete stage-out (`ok = false` fences teardown to avoid losing job output).
    ///
    /// # Errors
    ///
    /// Returns [`BbError`] if `job` has no claim or is not in [`BbPhase::StagingOut`].
    pub fn finish_stage_out(&mut self, job: JobId, ok: bool) -> Result<(), BbError> {
        if ok {
            self.release_inner(job, BbPhase::StagingOut, "complete stage-out")
        } else {
            transition(
                &mut self.claims,
                job,
                BbPhase::StagingOut,
                BbPhase::StageOutFailed,
                "record stage-out failure",
            )
        }
    }

    /// Tear down a claim; refuses `StageOutFailed` unless `force = true` (operator override).
    ///
    /// # Errors
    ///
    /// Returns [`BbError::NotFound`] if `job` has no claim or [`BbError::InvalidPhase`] if
    /// teardown is fenced (e.g. `StageOutFailed` without `force`).
    pub fn teardown(&mut self, job: JobId, force: bool) -> Result<(), BbError> {
        let Some(claim) = self.claims.get(&job) else {
            return Err(BbError::NotFound(job));
        };
        match claim.phase {
            BbPhase::Reserved | BbPhase::StageInFailed => {
                self.release_inner(job, claim.phase, "teardown")
            }
            BbPhase::StageOutFailed if force => {
                self.release_inner(job, BbPhase::StageOutFailed, "force teardown")
            }
            phase => Err(BbError::InvalidPhase {
                job,
                phase,
                action: "teardown",
            }),
        }
    }

    /// Current claim state for `job`.
    #[must_use]
    pub fn claim(&self, job: JobId) -> Option<&BbClaim> {
        self.claims.get(&job)
    }

    fn release_inner(
        &mut self,
        job: JobId,
        expected: BbPhase,
        action: &'static str,
    ) -> Result<(), BbError> {
        let Some(claim) = self.claims.get(&job) else {
            return Err(BbError::NotFound(job));
        };
        if claim.phase != expected {
            return Err(BbError::InvalidPhase {
                job,
                phase: claim.phase,
                action,
            });
        }
        let Some(removed) = self.claims.remove(&job) else {
            return Err(BbError::NotFound(job));
        };
        if let Some(used) = self.used.get_mut(&removed.pool) {
            *used = used.saturating_sub(removed.gib);
        }
        Ok(())
    }
}

fn transition(
    claims: &mut BTreeMap<JobId, BbClaim>,
    job: JobId,
    from: BbPhase,
    to: BbPhase,
    action: &'static str,
) -> Result<(), BbError> {
    let Some(claim) = claims.get_mut(&job) else {
        return Err(BbError::NotFound(job));
    };
    if claim.phase != from {
        return Err(BbError::InvalidPhase {
            job,
            phase: claim.phase,
            action,
        });
    }
    claim.phase = to;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn burst_buffer_conserves_capacity_and_fences_stage_out_failure() {
        let mut book = BurstBufferBook::default();
        book.set_pool("nvme", 100);
        assert!(book.reserve(JobId(1), "nvme", 60).is_ok());
        assert_eq!(book.free_gib("nvme"), 40);
        assert!(matches!(
            book.reserve(JobId(2), "nvme", 50),
            Err(BbError::InsufficientCapacity { .. })
        ));
        assert!(book.begin_stage_in(JobId(1)).is_ok());
        assert!(book.finish_stage_in(JobId(1), true).is_ok());
        assert!(book.begin_stage_out(JobId(1)).is_ok());
        assert!(book.finish_stage_out(JobId(1), false).is_ok());
        // Failed stage-out blocks automatic teardown and keeps capacity reserved.
        assert!(matches!(
            book.teardown(JobId(1), false),
            Err(BbError::InvalidPhase {
                phase: BbPhase::StageOutFailed,
                ..
            })
        ));
        assert_eq!(book.free_gib("nvme"), 40);
        // Operator override releases capacity cleanly.
        assert!(book.teardown(JobId(1), true).is_ok());
        assert_eq!(book.free_gib("nvme"), 100);
    }

    #[test]
    fn stage_in_failure_blocks_stage_out_and_allows_teardown() {
        let mut book = BurstBufferBook::default();
        book.set_pool("nvme", 50);
        assert!(book.reserve(JobId(7), "nvme", 20).is_ok());
        assert!(book.begin_stage_in(JobId(7)).is_ok());
        assert!(book.finish_stage_in(JobId(7), false).is_ok());
        assert!(book.begin_stage_out(JobId(7)).is_err());
        assert!(book.teardown(JobId(7), false).is_ok());
        assert_eq!(book.free_gib("nvme"), 50);
    }
}
