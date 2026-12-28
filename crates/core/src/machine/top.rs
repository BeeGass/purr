//! Stable, atomic queue reordering for `scontrol top`. Priority is descending
//! and the job ID breaks ties in ascending order, just as in sched::queue.

use std::cmp::Reverse;
use std::collections::HashSet;

use super::{Caller, Core};
use crate::event::Event;
use crate::ids::JobId;
use crate::job::{Job, JobState};
use crate::msg::{ApiError, ErrorCode, JobChange, JobSel};

const MAX_NICE: i128 = 2_147_483_645;
const MAX_PRIORITY: u32 = u32::MAX - 1;
const MOST: usize = 131_072;

/// Highest score that cannot overtake the former occupant of a slot
/// or the preceding job already placed. A lower ID wins ties.
#[must_use]
pub fn ceiling(id: JobId, slot: (JobId, u32), previous: Option<(JobId, u32)>) -> Option<u32> {
    let bound = |(other, score): (JobId, u32)| score.checked_sub(u32::from(id < other));
    let limit = bound(slot)?;
    let limit = match previous {
        Some(before) => limit.min(bound(before)?),
        None => limit,
    };
    (limit > 0).then_some(limit)
}

/// Smallest representable nice adjustment that respects all three guards.
/// The score loss relative to this slot is paid for in nice. Summing over
/// the permutation, total nice cannot decrease. Never create or deepen
/// an operator's negative adjustment, even when invoked by an operator.
#[must_use]
pub fn adjust(nice: i32, priority: u32, nominal: i128, limit: u32) -> Option<(i32, u32)> {
    if !(1..=MAX_PRIORITY).contains(&limit) {
        return None;
    }
    let old = i128::from(nice);
    let ceiling = i128::from(limit);
    let mut next = (old + i128::from(priority) - ceiling).max(old.min(0));
    // A saturated nominal priority may require no adjustment at the upper
    // bound, but escaping saturation must pay for the entire excess.
    if limit != MAX_PRIORITY {
        next = next.max(nominal.saturating_sub(ceiling));
    }
    if !(-MAX_NICE..=MAX_NICE).contains(&next) {
        return None;
    }
    let priority = nominal
        .saturating_sub(next)
        .clamp(1, i128::from(MAX_PRIORITY));
    Some((next as i32, priority as u32))
}

fn invalid(why: &str) -> ApiError {
    ApiError::new(ErrorCode::Invalid, why)
}

fn same_queue(a: &Job, b: &Job) -> bool {
    a.spec.cred.uid == b.spec.cred.uid
        && a.parts == b.parts
        && a.spec.account == b.spec.account
        && a.spec.qos == b.spec.qos
        && a.spec.scope == b.spec.scope
        && a.spec.tenant == b.spec.tenant
}

impl Core {
    fn movable(&self, job: &Job) -> bool {
        job.state == JobState::Pending
            && job.ending.is_none()
            && job.hold.is_none()
            && !job.priority_fixed
            && job.priority > 0
            && job.parts.len() == 1
            && job.spec.partitions.len() <= 1
            && job.spec.group.is_none()
            && job.spec.content_key().is_none()
            && !self.parked(job)
            && !self.sched.is_arriving(job.id)
    }

    pub(super) fn top(&mut self, who: &Caller, selectors: &[JobSel]) -> Result<(), ApiError> {
        let operator = self.is_operator(who);
        if !operator && !self.cfg.params.enable_user_top || who.scoped_token && who.scope.is_none()
        {
            return Err(ErrorCode::AccessDenied.into());
        }
        if self
            .cfg
            .params
            .plugins
            .iter()
            .any(|p| p.asks(crate::plugin::Hook::Modify))
        {
            return Err(ApiError::new(
                ErrorCode::Rejected,
                "scontrol top cannot atomically authorize a queue reorder with a site Modify hook",
            ));
        }
        let mut selected = HashSet::new();
        let mut order = Vec::new();
        for selector in selectors {
            let found = self.select(selector);
            if found.is_empty() {
                return Err(ErrorCode::InvalidJobId.into());
            }
            for id in found {
                let job = self.job(id).ok_or(ErrorCode::InvalidJobId)?;
                if (who.cred.uid != job.spec.cred.uid && (!operator || job.spec.tenant.is_some()))
                    || !self.is_in_reach(who, &job)
                {
                    return Err(ErrorCode::AccessDenied.into());
                }
                if !self.movable(&job) {
                    return Err(ApiError::new(
                        ErrorCode::JobState,
                        "top needs unheld, single-partition pending jobs with computed priorities. Cached work, reserved arrivals and joint launches are excluded",
                    ));
                }
                if !selected.insert(id) || selected.len() > MOST {
                    return Err(invalid(
                        "top needs distinct job IDs and at most 131072 tasks",
                    ));
                }
                order.push(id);
            }
        }
        let first = order
            .first()
            .and_then(|&id| self.job(id))
            .ok_or(ErrorCode::InvalidJobId)?;
        let mut queue: Vec<_> = self
            .st
            .jobs
            .iter()
            .filter(|j| same_queue(j, &first) && self.movable(j) && self.is_in_reach(who, j))
            .take(MOST + 1)
            .map(|j| (j.id, j.priority))
            .collect();
        if queue.len() > MOST {
            return Err(invalid("too many waiting jobs to reorder at once"));
        }
        queue.sort_unstable_by_key(|&(id, score)| (Reverse(score), id));
        order.extend(
            queue
                .iter()
                .map(|&(id, _)| id)
                .filter(|id| !selected.contains(id)),
        );
        if order.len() != queue.len() {
            return Err(invalid(
                "top requires one owner, partition, account, QOS, tenant and scope",
            ));
        }
        if order.iter().copied().eq(queue.iter().map(|&(id, _)| id)) {
            return Ok(());
        }

        // Prevalidate every change. A tie at priority 1 might require a
        // zero (held) priority or an unearned boost. Neither is permitted.
        let mut changes = Vec::new();
        let mut scores = Vec::new();
        let mut previous = None;
        for (id, slot) in order.into_iter().zip(queue) {
            let job = self.st.jobs.get(id).ok_or(ErrorCode::InvalidJobId)?;
            let cap = ceiling(id, slot, previous).ok_or_else(|| {
                invalid("top cannot break a tie at minimum priority without a hold or a boost")
            })?;
            if slot.0 == id && cap == job.priority {
                previous = Some(slot);
                continue;
            }
            let nominal = self
                .factors(&job.spec, &job.parts, job.limit, self.age_from(job))
                .nominal();
            let (nice, priority) = adjust(job.spec.nice, job.priority, nominal, cap)
                .ok_or_else(|| invalid("top would exceed the nice or priority range"))?;
            if nice != job.spec.nice {
                changes.push((id, nice));
            }
            if priority != job.priority {
                scores.push((id, priority));
            }
            previous = Some((id, priority));
        }
        for (job, nice) in changes {
            self.emit(Event::Changed {
                job,
                change: JobChange::Nice(nice),
                parts: None,
            });
        }
        self.change_priorities(scores);
        Ok(())
    }
}
