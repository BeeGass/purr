//! Licences: none is handed out twice or past what reservations keep, what a job holds is what
//! it asked for, and the first waiting job does not wait for licences that are there. The last
//! is counted here the simple way, and more strictly on the waiting side than the scheduler
//! does it, so that only a job that waits for nothing is found.

use std::sync::Arc;

use purr_core::budget::PREFIX;
use purr_core::event::Event;
use purr_core::ids::JobId;
use purr_core::job::{Alloc, Job, Reason};
use purr_core::license;
use purr_core::machine::Core;
use purr_core::reserve::Reservation;
use purr_core::state::State;
use purr_core::time::{Span, Time};

use super::budgets;
use super::waiting::head_of_queue;
use crate::world::World;
use crate::world::reserve::{occurrence, turn};

/// What a job asks for as alternatives, any one of which will do.
fn alternatives(job: &Job) -> Option<Vec<Vec<(&str, u32)>>> {
    let read = license::parse(job.spec.res.licenses()?)?;
    let items = read.items.into_iter();
    Some(if read.any {
        items
            .map(|i| if i.1 > 0 { vec![i] } else { Vec::new() })
            .collect()
    } else {
        vec![items.filter(|i| i.1 > 0).collect()]
    })
}

/// How many of a licence jobs hold at a time, counted as holding until `end`.
fn held(st: &State, name: &str, at: Time, end: impl Fn(&Job) -> Time) -> u64 {
    let holding = st.jobs.iter().filter(|j| j.holds_resources());
    let holding = holding.filter(|j| end(j) > at);
    let each = holding.filter_map(|j| j.alloc.as_ref());
    let each = each.flat_map(|a| &a.licenses).filter(|l| l.0 == name);
    each.map(|l| u64::from(l.1)).sum()
}

/// How many of a licence reservations keep from a job at a time.
fn kept<'a>(
    all: impl Iterator<Item = &'a Reservation>,
    own: Option<&str>,
    name: &str,
    at: Time,
) -> u64 {
    let others = all.filter(|r| own != Some(&*r.name));
    let on = others.filter(|r| occurrence(&r.period, at).is_some_and(|(from, _)| from <= at));
    let each = on.flat_map(|r| &r.licenses).filter(|l| l.0 == name);
    each.map(|l| u64::from(l.1)).sum()
}

fn total(core: &Core, name: &str) -> Option<u64> {
    if let Some((_, count)) = core.config().params.licenses.iter().find(|l| l.0 == name) {
        return Some(u64::from(*count));
    }
    core.state()
        .accounts
        .effective_licenses()
        .into_iter()
        .find(|(key, _)| key == name)
        .map(|(_, count)| u64::from(count))
}

/// True if a job asks for more licences than there are, which it may wait for under
/// `allow_zero_lic`, for ever unless the configuration changes.
pub(in crate::world) fn never_licensed(core: &Core, job: &Job) -> bool {
    let fits = |list: &Vec<(&str, u32)>| {
        let mut each = list.iter();
        each.all(|&(name, n)| total(core, name).is_some_and(|t| u64::from(n) <= t))
    };
    alternatives(job).is_some_and(|all| !all.iter().any(fits))
        || !budgets::possible(core, job, false)
}

fn software(list: &[(String, u32)]) -> Vec<(&str, u32)> {
    list.iter()
        .filter(|(name, _)| !name.starts_with(PREFIX))
        .map(|(name, n)| (name.as_str(), *n))
        .collect()
}

/// A job is charged when it gets its place, even if a guest delays its launch.
/// Include earlier grants that have not yet appeared in the controller log.
pub(super) fn granted<'a>(
    core: &Core,
    job: &Job,
    alloc: &Alloc,
    now: Time,
    earlier: impl Iterator<Item = &'a Alloc> + Clone,
) -> Result<(), String> {
    let st = core.state();
    let own = job.spec.res.reservation.as_deref();
    for (name, count) in software(&alloc.licenses) {
        let Some(total) = total(core, name) else {
            return Err(format!("job {} was granted unknown licence {name}", job.id));
        };
        let pending: u64 = earlier
            .clone()
            .flat_map(|a| &a.licenses)
            .filter(|l| l.0 == name)
            .map(|l| u64::from(l.1))
            .sum();
        let used = held(st, name, now, |_| Time::FAR) + pending + u64::from(count);
        let withheld = kept(st.reservations.values(), own, name, now);
        if used + withheld > total {
            return Err(format!(
                "job {} brings {name} to {used} granted and {withheld} kept of {total}",
                job.id
            ));
        }
    }
    Ok(())
}

/// A launch must still fit physical capacity. A change to a running job's
/// licences is a new decision and must respect current reservations too.
pub(in crate::world) fn handed_out(
    core: &Core,
    replay: &State,
    now: Time,
    event: &Event,
    before_reload: Option<&Alloc>,
) -> Result<(), String> {
    let (id, holds) = match event {
        Event::Started { run, alloc, .. } => (run.job, &alloc.licenses),
        Event::Relicensed { job, licenses } => (*job, licenses),
        Event::Named(_, _)
        | Event::Submitted { .. }
        | Event::Ending { .. }
        | Event::NodeDone { .. }
        | Event::Finished { .. }
        | Event::Requeued { .. }
        | Event::Held { .. }
        | Event::Changed { .. }
        | Event::Suspended { .. }
        | Event::Resumed { .. }
        | Event::Purged(_)
        | Event::NodeSet { .. }
        | Event::NodeSeen { .. }
        | Event::PartitionSet { .. }
        | Event::Reprioritized(_)
        | Event::Layouts(_)
        | Event::ScopeOpened { .. }
        | Event::ScopeEnded { .. }
        | Event::ScopeResumed { .. }
        | Event::ScopeSpent { .. }
        | Event::ScopesForgotten { .. }
        | Event::Reserved(_)
        | Event::Unreserved(_)
        | Event::Accounts(_)
        | Event::Undone { .. }
        | Event::Work { .. }
        | Event::Service(_)
        | Event::Sweep { .. }
        | Event::GpuProfile { .. }
        | Event::PowerProfile { .. }
        | Event::Routed { .. }
        | Event::Artifact(_)
        | Event::Phase { .. }
        | Event::Accrual(_)
        | Event::Eligible { .. }
        | Event::Mail(_)
        | Event::Reboot(_, _)
        | Event::MemoryReleased(_, _)
        | Event::Crontab(_)
        | Event::Trigger(_)
        | Event::SuspendUpdated { .. }
        | Event::EpochFence { .. }
        | Event::DynamicNode(_)
        | Event::Ecosystem(_)
        | Event::JobResized { .. }
        | Event::PartitionConfigUpdated { .. } => return Ok(()),
    };
    let Some(job) = replay.jobs.get(id) else {
        return Err(format!("job {id} holds licences but does not exist"));
    };
    budgets::granted(core, replay, job, matches!(event, Event::Started { .. }))?;
    let holds_as = software(holds);
    if let Some(old) = before_reload {
        // A simultaneous change in ordinary licence counts may also leave
        // debt. Rebinding must preserve the exact alternative already in use.
        if software(&old.licenses) != holds_as {
            return Err(format!(
                "job {id} changed software licences during a budget reload"
            ));
        }
        return Ok(());
    }
    let asked = alternatives(job).unwrap_or_else(|| vec![Vec::new()]);
    if !asked.contains(&holds_as) {
        let request = job.spec.res.licenses();
        return Err(format!(
            "job {id} asked for {request:?} and holds {holds:?}"
        ));
    }
    let own = job.spec.res.reservation.as_deref();
    for (name, _) in holds_as {
        let Some(total) = total(core, name) else {
            return Err(format!("job {id} holds {name}, of which there is none"));
        };
        let used = held(replay, name, now, |_| Time::FAR);
        let withheld = if matches!(event, Event::Relicensed { .. }) {
            kept(replay.reservations.values(), own, name, now)
        } else {
            // The launch is tied to its checked grant by Grants::published.
            // A reservation's own jobs can have been admitted in between.
            0
        };
        if used + withheld > total {
            return Err(format!(
                "job {id} brings {name} to {used} held and {withheld} kept of {total}"
            ));
        }
    }
    Ok(())
}

/// When a job is expected to give back what it holds, never earlier than the scheduler thinks.
fn expected_end(job: &Job, now: Time, over_time: Span, patience: Span) -> Time {
    if job.suspended.is_some() {
        return Time::FAR;
    }
    let due = job.start.unwrap_or(now) + job.suspended_for + job.limit + over_time;
    due.max(now) + patience + Span(2)
}

/// True if one of a job's alternatives is there for all the time that it may take.
fn free_for(core: &Core, job: &Job, now: Time, patience: Span) -> bool {
    if !budgets::possible(core, job, true) {
        return false;
    }
    let st = core.state();
    let over_time = core.config().params.over_time;
    let end = |j: &Job| expected_end(j, now, over_time, patience);
    let own = job.spec.res.reservation.as_deref();
    let mut until = now + job.limit + over_time + patience;
    if let Some(r) = own.and_then(|name| st.reservations.get(name))
        && let Some((_, over)) = occurrence(&r.period, now)
    {
        until = until.min(over);
    }
    // What is free changes only where a job ends or a reservation turns.
    let holding = st.jobs.iter().filter(|j| j.holds_resources());
    let mut instants: Vec<Time> = holding.map(|j| end(j)).collect();
    for r in st.reservations.values() {
        let mut at = now;
        while let Some(next) = turn(&r.period, at).filter(|t| *t < until) {
            instants.push(next);
            at = next;
        }
    }
    instants.retain(|t| *t > now && *t < until);
    instants.push(now);
    let there = |&(name, n): &(&str, u32)| {
        total(core, name).is_some_and(|total| {
            instants.iter().all(|&at| {
                let used = held(st, name, at, end);
                used + kept(st.reservations.values(), own, name, at) + u64::from(n) <= total
            })
        })
    };
    let asked = alternatives(job).unwrap_or_else(|| vec![Vec::new()]);
    asked
        .iter()
        .any(|alternative| alternative.iter().all(there))
}

impl World<'_> {
    /// The first job that waits for room does not wait for licences that are free.
    pub(in crate::world) fn check_licensed(&mut self) {
        let patience = self.patience();
        let Some(ctl) = &self.ctl else {
            return;
        };
        let core = &ctl.core;
        if core.scheduler().is_stale() {
            return;
        }
        let st = core.state();
        // What a job holds that waits for guests to leave is in no record yet.
        let needs =
            |j: &Arc<Job>| j.spec.res.licenses().is_some() || budgets::takes(core, j, |_| true);
        let held_unseen = |j: &Arc<Job>| core.scheduler().is_arriving(j.id) && needs(j);
        if st.jobs.iter().any(held_unseen) {
            return;
        }
        let first = head_of_queue(core).and_then(|(id, _)| st.jobs.get(id).map(Arc::clone));
        // Of a job in several partitions the reason may be that of one in which others are
        // ahead of it.
        // A job that has become impossible keeps its old reason; the scheduler gives none.
        let said = |j: &Arc<Job>| core.scheduler().reason(j.id) == Some(Reason::Licenses);
        let judged = first.filter(|j| said(j) && j.parts.len() == 1);
        let Some(job) = judged else {
            return;
        };
        // One planned ahead of it may keep licences until its start, whatever it waits for.
        let planned = core.scheduler().planned().iter();
        let keeps = |p: &(JobId, Time)| st.jobs.get(p.0).is_some_and(needs);
        if planned.take_while(|p| p.0 != job.id).any(keeps) {
            return;
        }
        if free_for(core, &job, self.now, patience) {
            let why = format!(
                "job {} waits for licences {:?} and capacity {:?}, which are free for it",
                job.id,
                job.spec.res.licenses(),
                job.spec.res.budget()
            );
            self.fail(why);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_licences_are_counted_in_admission_order() {
        // Job 36 took the two unreserved licences and waited for a guest.
        // Job 16 then took the last licence in its reservation and ran first.
        let seed = 20_261_478_636;
        assert_eq!(crate::world::play(seed, None).failure, None);

        // In the reverse order the outside job would have to wait. Recheck
        // its allocation as a fresh request after the reservation's job starts.
        let mut world = World::new(seed, None);
        world.boot();
        let end = world.now + world.setup.horizon;
        while world.failure.is_none() && world.step(end) {}
        world.calm_down();
        let deadline = world.now + Span::from_mins(10);
        while world.failure.is_none() && world.step(deadline) {
            let Some(ctl) = &world.ctl else { continue };
            let core = &ctl.core;
            let Some(start) = core.scheduler().arrival(JobId(36)) else {
                continue;
            };
            let job = core.state().jobs.get(start.job).unwrap();
            let why = granted(core, job, &start.alloc, world.now, std::iter::empty()).unwrap_err();
            assert!(why.contains("3 granted and 1 kept of 3"), "{why}");
            return;
        }
        panic!("the overlapping grants did not occur: {:?}", world.failure);
    }
}
