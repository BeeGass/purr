//! Limits on usage over time (`GrpTRESMins`, `GrpWall`): what groups have used by now, when
//! waiting jobs may start as usage decays, and when running jobs reach a limit and are ended.
//!
//! What a group has used at a later time is computed, not watched for: a waiting job or a
//! running one gets one timer for the moment at which the answer changes.

use std::collections::BTreeMap;
use std::sync::Arc;

use super::{Core, Timer};
use crate::acct::{Change, PER_MINUTE, Usage, Whose, decayed, gathered};
use crate::event::Event;
use crate::ids::JobId;
use crate::job::{EndCause, Job};
use crate::sched::Timed;
use crate::time::{Span, Time};

/// How far ahead anybody looks for usage to have decayed enough.
const HORIZON: Span = Span::from_mins(10 * 366 * 24 * 60);

/// The first moment from `from` to `to` for which `holds`, which changes at most once; none if
/// it does not hold at `to`.
fn first(from: Time, to: Time, holds: impl Fn(Time) -> bool) -> Option<Time> {
    if !holds(to) {
        return None;
    }
    let (mut no, mut yes) = (from.0, to.0);
    if holds(from) {
        return Some(from);
    }
    // To a second, which is what limits are measured in.
    while yes - no > 1000 {
        let middle = no + (yes - no) / 2;
        if holds(Time(middle)) {
            yes = middle;
        } else {
            no = middle;
        }
    }
    Some(Time(yes))
}

impl Core {
    /// The running jobs that count in a group, with the QOS whose usage they add to.
    fn running_of(&self, whose: Whose) -> Vec<&Arc<Job>> {
        let db = &self.st.accounts;
        let held = self.st.jobs.iter().filter(|j| j.holds_resources());
        held.filter(|job| match whose {
            Whose::Assoc(id) => {
                let assoc = job.alloc.as_ref().map_or(0, |a| a.assoc);
                db.path(assoc).any(|(at, _)| at == id)
            }
            Whose::Qos(id) => {
                let part = job.parts.first().and_then(|p| self.part_config(*p));
                let names = [job.spec.qos.as_deref(), part.and_then(|p| p.qos.as_deref())];
                names
                    .into_iter()
                    .flatten()
                    .any(|n| db.qos_id(n) == Some(id))
            }
            Whose::QosUser(..) | Whose::QosAccount(..) => false,
        })
        .collect()
    }

    /// What a job adds to a group's usage by `at`, for the resource or its wall time, and what
    /// it is still going to add afterwards.
    fn adds(&self, job: &Job, tres: Option<&str>, at: Time, half: Span) -> (u128, u128) {
        let Some(start) = job.start else {
            return (0, 0);
        };
        let amount = match tres {
            None => 1,
            Some(name) => {
                let alloc = job.alloc.as_deref();
                alloc.map_or(0, |a| self.tres_of(a).get(name).copied().unwrap_or(0))
            }
        };
        let rate = u128::from(amount) * u128::from(self.usage_factor(job));
        let end = start + job.suspended_for + job.limit;
        let stopped = job.suspended.unwrap_or(Time::FAR);
        let until = at.min(end).min(stopped);
        let ran = Span(((until - start).0 - job.suspended_for.0).max(0));
        let gathered = gathered(rate, ran, half);
        let gathered = decayed(gathered, at - until, half);
        let left = (end - at).0.max(0);
        (gathered, rate.saturating_mul(left as u128))
    }

    /// What a group will have used of a resource by `at`, if its running jobs run that long,
    /// and what they are still going to use after that.
    fn used_at(&self, whose: Whose, tres: Option<&str>, at: Time) -> (u128, u128) {
        let half = self.cfg.params.accounting.half_life;
        let books = &self.st.usage;
        let (kept, half): (Option<&Usage>, Span) = match whose {
            Whose::Assoc(id) => (books.assocs.get(&id), half),
            Whose::Qos(id) => {
                let flags = self.st.accounts.qos(id).map(|q| q.flags);
                let decays = flags.is_none_or(|f| !f.has(crate::acct::QosFlags::NO_DECAY));
                (books.qos.get(&id), if decays { half } else { Span(0) })
            }
            Whose::QosUser(..) | Whose::QosAccount(..) => (None, half),
        };
        let kept = kept.map_or(0, |u| {
            let value = match tres {
                None => u.wall,
                Some(name) => u.tres.get(name).copied().unwrap_or(0),
            };
            decayed(value, at - u.at, half)
        });
        let mut out = (kept, 0u128);
        for job in self.running_of(whose) {
            let (by, after) = self.adds(job, tres, at, half);
            out.0 = out.0.saturating_add(by);
            out.1 = out.1.saturating_add(after);
        }
        out
    }

    /// Tells the scheduler what the groups with limits on usage have used by now.
    pub(super) fn say_usage(&mut self) {
        if !self.acct.on || !self.sched.ledger().uses_time() {
            return;
        }
        let limits = self.sched.ledger().usage_limits();
        let mut said: BTreeMap<Whose, (BTreeMap<String, u128>, u128)> = BTreeMap::new();
        for limit in limits {
            let (used, _) = self.used_at(limit.whose, limit.tres.as_deref(), self.now);
            let slot = said.entry(limit.whose).or_default();
            match limit.tres {
                Some(name) => {
                    slot.0.insert(name, used);
                }
                None => slot.1 = used,
            }
        }
        for (whose, (tres, wall)) in said {
            let of = |name: &str| tres.get(name).copied().unwrap_or(0);
            self.sched.ledger_mut().set_used(whose, &of, wall);
        }
    }

    /// True if a group is within a limit on usage at a time, with `need` still to come.
    fn within(&self, limit: &Timed, at: Time) -> bool {
        let max = u128::from(limit.max) * PER_MINUTE;
        let (used, coming) = self.used_at(limit.whose, limit.tres.as_deref(), at);
        if self.cfg.params.accounting.enforce.safe {
            used.saturating_add(coming).saturating_add(limit.need) <= max
        } else {
            used < max
        }
    }

    /// Sets the one timer of usage, for the first moment at which usage lets a waiting job
    /// start or ends a running one. What running jobs come to is computed only after something
    /// about them has changed.
    pub(super) fn watch_usage(&mut self) {
        if !self.acct.on || !self.sched.ledger().uses_time() {
            return;
        }
        let later = self.now + Span::from_secs(1);
        let horizon = self.now + HORIZON;
        for waiting in self.sched.ledger_mut().take_timed() {
            let at = first(later, horizon, |t| self.within(&waiting, t));
            let limit = (waiting.whose, waiting.bound, waiting.tres);
            match at {
                Some(at) => self.acct.wakes.insert(limit, at),
                None => self.acct.wakes.remove(&limit),
            };
        }
        if std::mem::take(&mut self.acct.moved) {
            self.acct.ends = self.first_end(later, horizon);
        }
        let next = (self.acct.wakes.values().copied())
            .chain(self.acct.ends)
            .min();
        if next != self.acct.armed {
            if let Some(at) = self.acct.armed {
                self.timers.remove(&(at, Timer::Usage));
            }
            if let Some(at) = next {
                self.timer(at, Timer::Usage);
            }
            self.acct.armed = next;
        }
    }

    /// The first moment from `from` at which running jobs use up a limit, if they run to their
    /// ends. `safe` starts none that could.
    fn first_end(&self, from: Time, to: Time) -> Option<Time> {
        if self.cfg.params.accounting.enforce.safe {
            return None;
        }
        let limits = self.sched.ledger().usage_limits();
        let spent = |limit: &Timed| {
            let held = self.running_of(limit.whose);
            let mut ends: Vec<Time> = (held.iter())
                .filter_map(|j| Some((j.start? + j.suspended_for + j.limit).min(to)))
                .filter(|end| *end > from)
                .collect();
            if held.is_empty() {
                return None;
            }
            if !self.within(limit, from) {
                return Some(from);
            }
            // Between two ends the rates stand still, so usage moves in one direction.
            ends.sort_unstable();
            let mut after = from;
            for end in ends {
                if !self.within(limit, end) {
                    return first(after, end, |t| !self.within(limit, t));
                }
                after = end;
            }
            None
        };
        limits.iter().filter_map(spent).min()
    }

    /// The moment that the timer was set for has come: ends the jobs of groups that have used
    /// up their limit, and lets the others be looked at again.
    pub(super) fn usage_due(&mut self) {
        self.acct.armed = None;
        self.acct.moved = true;
        let now = self.now;
        self.acct.wakes.retain(|_, at| *at > now);
        if !self.cfg.params.accounting.enforce.safe {
            let spent: Vec<Timed> = (self.sched.ledger().usage_limits().into_iter())
                .filter(|limit| !self.within(limit, self.now))
                .collect();
            let over: Vec<JobId> = (spent.iter())
                .flat_map(|limit| self.running_of(limit.whose))
                .filter(|j| j.ending.is_none())
                .map(|j| j.id)
                .collect();
            for id in over {
                if let Some(job) = self.job(id).filter(|j| j.ending.is_none()) {
                    self.end(&job, EndCause::UsageLimit);
                }
            }
        }
        self.sched.look_again();
    }

    /// `PriorityUsageResetPeriod`: all usage starts anew.
    pub(super) fn reset_usage(&mut self) {
        if !self.acct.on {
            return;
        }
        let change = Change::ResetAll(self.now);
        self.emit(Event::Accounts(Box::new(change)));
        self.reprioritize();
        self.sched.look_again();
    }
}
