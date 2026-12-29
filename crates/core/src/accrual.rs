//! The age of pending jobs. Eligibility, time already earned and the current
//! accrual interval are distinct. No accrual limit prevents a job starting.

use crate::job::{Job, JobState, Reason};
use crate::time::{Span, Time};
use serde::{Deserialize, Serialize};

/// A recovered controller's wall clock can lag the previous writer.
#[must_use]
pub fn eligible_since(submitted: Time, previous: Time, now: Time) -> Time {
    now.max(submitted).max(previous)
}

/// Admit together only if all applicable counters can take one more job.
#[must_use]
pub fn room(groups: impl IntoIterator<Item = (u64, Option<u64>)>) -> bool {
    groups
        .into_iter()
        .all(|(used, limit)| limit.is_none_or(|n| used < n))
}

/// Saved only for attempts that need a separate age clock.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Clock {
    /// Completed intervals of eligible, admitted waiting.
    pub banked: Span,
    /// Beginning of the current interval, or the last one when a job started.
    pub since: Option<Time>,
    /// Eligible since this time, including a wait for an accrual slot.
    pub waiting: Option<Time>,
}

impl Clock {
    /// Time earned by a given instant, ignoring any backwards clock movement.
    #[must_use]
    pub fn earned(self, now: Time) -> Span {
        self.banked + self.since.map_or(Span(0), |t| (now - t).max(Span(0)))
    }

    /// Opening a slot starts its interval now. Closing one preserves exactly
    /// the duration earned before it closed. Repeating a decision is harmless.
    #[must_use]
    pub fn decide(self, now: Time, eligible: bool, room: bool) -> Self {
        let active = eligible && room;
        let banked = if active {
            self.banked
        } else {
            self.earned(now)
        };
        let since = active.then_some(self.since.unwrap_or(now));
        let waiting = eligible.then_some(self.waiting.unwrap_or(now));
        Self {
            banked,
            since,
            waiting,
        }
    }

    pub(crate) fn running(since: Time) -> Self {
        Self {
            since: Some(since),
            waiting: Some(since),
            banked: Span(0),
        }
    }
}

impl Job {
    /// Ordinary eligibility for an age slot. Waiting for resources or a
    /// running-job cap is allowed. Holds, dependencies and policy blocks are not.
    #[must_use]
    pub fn age_eligible(&self) -> bool {
        self.state == JobState::Pending
            && self.hold.is_none()
            && !self.priority_fixed
            && !matches!(
                self.reason,
                Reason::Dependency
                    | Reason::DependencyNeverSatisfied
                    | Reason::BeginTime
                    | Reason::ScopeStopped
                    | Reason::ReservationDeleted
                    | Reason::JobHeldUser
                    | Reason::JobHeldAdmin
                    | Reason::JobRequeuedHeld
                    | Reason::PartitionTimeLimit
                    | Reason::PartitionNodeLimit
                    | Reason::MaxMemPerLimit
                    | Reason::AccountNotAllowed
                    | Reason::QosNotAllowed
                    | Reason::InvalidAccount
                    | Reason::InvalidQos
                    | Reason::Deadline
            )
    }

    /// Actual start of the current or last accrual interval.
    #[must_use]
    pub fn accrue_time(&self) -> Option<Time> {
        if let Some(clock) = &self.accrual {
            return clock.since;
        }
        (self.state != JobState::Pending || self.age_eligible()).then_some(self.eligible)
    }

    /// Total earned age, excluding paused intervals and time spent running.
    #[must_use]
    pub fn accrued(&self, now: Time) -> Span {
        let until = self.start.or(self.end).unwrap_or(now).min(now);
        self.accrual.as_ref().map_or_else(
            || {
                self.accrue_time()
                    .map_or(Span(0), |since| (until - since).max(Span(0)))
            },
            |clock| clock.earned(until),
        )
    }
}
