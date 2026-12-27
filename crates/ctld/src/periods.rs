//! `PriorityUsageResetPeriod`: the controller knows the local time, and tells the state machine
//! when a period is over and all usage starts anew.

use purr_core::acct::{Books, ResetPeriod};
use purr_core::machine::Input;
use purr_core::time::Time;
use purr_sys::localtime::{self, Local};

use crate::server::{Server, now};

/// The start of the period that `at` is in, and that of the next one.
fn bounds(period: ResetPeriod, at: Time) -> Option<(Time, Time)> {
    let now = localtime::local(at.secs());
    let day = |(year, month, day): (i32, i32, i32)| {
        let midnight = Local {
            year,
            month,
            day,
            ..Local::default()
        };
        localtime::unix(&midnight).map(Time::from_secs)
    };
    let (year, month, today) = (now.year, now.month, now.day);
    let (start, next) = match period {
        ResetPeriod::None | ResetPeriod::Now => return None,
        ResetPeriod::Daily => ((year, month, today), (year, month, today + 1)),
        ResetPeriod::Weekly => {
            let sunday = today - now.weekday;
            ((year, month, sunday), (year, month, sunday + 7))
        }
        ResetPeriod::Monthly => ((year, month, 1), (year, month + 1, 1)),
        ResetPeriod::Quarterly => {
            let first = (month - 1) / 3 * 3 + 1;
            ((year, first, 1), (year, first + 3, 1))
        }
        ResetPeriod::Yearly => ((year, 1, 1), (year + 1, 1, 1)),
    };
    Some((day(start)?, day(next)?))
}

/// True if usage from before the period that began at `start` is left: nothing was reset since,
/// and nothing has been used either. That is so after a boundary passed while no controller ran.
fn missed(usage: &Books, start: Time) -> bool {
    let kept = || usage.assocs.values().chain(usage.qos.values());
    usage.reset < start && kept().next().is_some() && kept().all(|u| u.at < start)
}

impl Server {
    /// Sets the next reset of usage from the configuration, after it has been read. `NOW`, and a
    /// boundary that passed unseen, reset at once.
    pub(crate) fn plan_reset(&mut self) {
        let period = self.core.config().params.accounting.reset;
        let at = now();
        let mut due = period == ResetPeriod::Now;
        self.reset_at = bounds(period, at).map(|(start, next)| {
            due |= missed(&self.core.state().usage, start);
            next
        });
        if due {
            self.inbox.push(Input::ResetUsage);
        }
    }

    /// Resets usage when the time for it has come.
    pub(crate) fn reset_when_due(&mut self) {
        let at = now();
        if self.reset_at.is_none_or(|due| at < due) {
            return;
        }
        self.inbox.push(Input::ResetUsage);
        let period = self.core.config().params.accounting.reset;
        self.reset_at = bounds(period, at).map(|(_, next)| next);
    }
}

#[cfg(test)]
mod tests;
