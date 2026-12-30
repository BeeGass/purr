//! A deadline limits the start of a pending attempt. End times of other
//! jobs are predictions, so even an unplannable job can still start early.

use super::{Core, Timer};
use crate::ids::JobId;
use crate::job::{Job, JobState, Reason};
use crate::msg::{ApiError, ErrorCode};
use crate::time::{Span, Time};

impl Core {
    /// Only hard lower bounds count for admission. Compare by subtraction
    /// so that a saturated addition cannot make an unlimited request fit.
    pub(super) fn check_deadline(
        &self,
        deadline: Option<Time>,
        begin: Option<Time>,
        reservation: Option<&str>,
        limit: Span,
    ) -> Result<(), ApiError> {
        let Some(deadline) = deadline else {
            return Ok(());
        };
        let invalid = |detail| ApiError::new(ErrorCode::InvalidDeadline, detail);
        if limit.is_unlimited() || deadline.is_far() {
            return Err(invalid("a deadline needs a finite time limit and end time"));
        }
        let first = self.now.max(begin.unwrap_or(self.now));
        let latest = deadline - limit;
        if first > latest {
            return Err(invalid(
                "the time limit does not fit between the earliest start and the deadline",
            ));
        }
        if let Some(r) = reservation.and_then(|name| self.resolve_reservation(name, first))
            && r.period.next(first).is_none_or(|(from, _)| from > latest)
        {
            return Err(invalid(
                "the reservation does not begin in time to meet the deadline",
            ));
        }
        Ok(())
    }

    /// Starts at the very last millisecond that fits are allowed.
    pub(super) fn arm_deadline(&mut self, job: &Job) -> Time {
        let Some(end) = job.spec.deadline else {
            return Time::FAR;
        };
        let latest = end - job.spec.res.time_min().unwrap_or(job.limit);
        self.timer(latest + Span(1), Timer::Deadline(job.id));
        latest
    }

    /// A completed or started job must not keep an alarm for years. A
    /// pending update replaces its alarm only after validation succeeds.
    pub(super) fn disarm_deadline(&mut self, job: &Job) {
        if let Some(end) = job.spec.deadline {
            self.timers.remove(&(
                end - job.spec.res.time_min().unwrap_or(job.limit) + Span(1),
                Timer::Deadline(job.id),
            ));
        }
    }

    pub(super) fn expire_deadline(&mut self, id: JobId) {
        if let Some(job) = self.job(id)
            && job.state == JobState::Pending
            && job
                .spec
                .deadline
                .is_some_and(|end| self.now > end - job.spec.res.time_min().unwrap_or(job.limit))
        {
            self.finish_pending(&job, None, Reason::Deadline);
        }
    }
}
