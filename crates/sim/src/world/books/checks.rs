//! What the controller decides is held against what the books say: each event it makes, and
//! what must be so once it has settled.

use purr_core::event::Event;
use purr_core::ids::{JobId, PartIdx};
use purr_core::job::{EndCause, Job, JobState, Reason};
use purr_core::machine::Core;
use purr_core::scope::End;
use purr_core::state::State;
use purr_core::time::{Span, Time};

use super::{Books, MINUTE, cost, in_scope, is_void, over};

impl Books {
    /// Checks an event that the controller has just made against what the books say. `st` is
    /// the state with the event applied; `was_over` tells when the job of a `Requeued` that was
    /// over had last been queued.
    pub(in crate::world) fn check(
        &self,
        core: &Core,
        st: &State,
        now: Time,
        event: &Event,
        was_over: Option<Time>,
    ) -> Result<(), String> {
        match event {
            Event::ScopeOpened { uid, path, .. } => {
                if self.scopes.contains_key(&(*uid, path.clone())) {
                    return Err(format!("scope {path} of {uid} was opened again"));
                }
                Ok(())
            }
            Event::ScopeEnded { uid, path, why, at } => self.may_end(*uid, path, *why, *at),
            Event::ScopesForgotten { uid, paths } => {
                for path in paths {
                    if !over(&self.scopes, *uid, path) {
                        return Err(format!(
                            "scope {path} was forgotten although it is not over"
                        ));
                    }
                    if let Some(job) =
                        (st.jobs.iter()).find(|j| j.end.is_none() && in_scope(j, *uid, path))
                    {
                        let why = format!("scope {path} was forgotten with job {} in it", job.id);
                        return Err(why);
                    }
                }
                Ok(())
            }
            Event::ScopeSpent { job, cost: told } => {
                let Some(job) = st.jobs.get(*job) else {
                    return Err(format!("job {job} is charged and unknown"));
                };
                let (gpu, cpu) = cost(core, job, job.elapsed(now));
                let near = |mine: i128, told: Span| (mine - i128::from(told.0)).abs() <= 1;
                if !near(gpu, told.gpu) || !near(cpu, told.cpu) {
                    return Err(format!(
                        "job {} is charged {told:?}, it took {gpu} ms of GPU and {cpu} ms of CPU",
                        job.id
                    ));
                }
                Ok(())
            }
            Event::Submitted {
                first,
                spec,
                tasks,
                parts,
                at,
                ..
            } => {
                let count = tasks.len().max(1) as u32;
                let new: Vec<JobId> = (first.0..first.0 + count).map(JobId).collect();
                if let Some(key) = &spec.key
                    && let Some(holder) = self.keys.get(&(spec.cred.uid, key.clone()))
                {
                    let given_up = holder.jobs.iter().all(|j| holder.void.contains(j));
                    let given_up = given_up || holder.jobs.iter().all(|j| is_void(st, *j));
                    if !given_up && !holder.is_over(st, *at) {
                        return Err(format!(
                            "key {key:?} of {} gives job {first} although {} has it",
                            spec.cred.uid, holder.jobs[0]
                        ));
                    }
                }
                self.may_use(core, spec.cred.uid, spec.scope.as_deref(), parts)?;
                let Some(path) = &spec.scope else {
                    return Ok(());
                };
                for (path, book) in self.around(spec.cred.uid, path) {
                    if let Some(rate) = book.limits.rate {
                        let recent = book.recent.iter().filter(|t| t.0 > at.0 - MINUTE);
                        if recent.count() >= rate as usize {
                            return Err(format!(
                                "scope {path} takes more than {rate} submissions a minute"
                            ));
                        }
                    }
                }
                self.within_limits(core, st, spec.cred.uid, path, &new)
            }
            Event::Requeued { run, .. } => {
                let Some(job) = st.jobs.get(run.job) else {
                    return Ok(());
                };
                // Whatever a reservation left of its limit, it has all of it again.
                if (Some(&job.limit), job.uncut) != (self.asked.get(&run.job), None) {
                    return Err(format!(
                        "job {} is queued again with limit {:?} and {:?} put by",
                        job.id, job.limit, job.uncut
                    ));
                }
                let Some(queued) = was_over else {
                    return Ok(());
                };
                let Some(path) = &job.spec.scope else {
                    return Ok(());
                };
                let uid = job.spec.cred.uid;
                if over(&self.scopes, uid, path) {
                    return Err(format!(
                        "job {} is queued again in {path}, which is over",
                        job.id
                    ));
                }
                // A name that is used again names another scope.
                if self.around(uid, path).any(|(_, b)| b.opened > queued) {
                    return Err(format!(
                        "job {} goes back into a scope {path} that was opened after it",
                        job.id
                    ));
                }
                self.within_limits(core, st, job.spec.cred.uid, path, &[job.id])
            }
            Event::Ending {
                run,
                cause: EndCause::ClientGone,
                ..
            } => self.may_abandon(st, run.job, now),
            // One that never started is not ended first.
            Event::Finished {
                run,
                reason: Reason::ClientGone,
                ..
            } if st.jobs.get(run.job).is_some_and(|j| j.start.is_none()) => {
                self.may_abandon(st, run.job, now)
            }
            Event::Started { run, part, cut, .. } => {
                let Some(job) = st.jobs.get(run.job) else {
                    return Ok(());
                };
                let asked = self.asked.get(&run.job).copied();
                let fine = match cut {
                    Some(cut) => (job.limit, job.uncut) == (*cut, asked),
                    None => (Some(job.limit), job.uncut) == (asked, None),
                };
                if !fine {
                    return Err(format!(
                        "job {} starts with limit {:?}, cut to {cut:?} from {:?}; it asked for {asked:?}",
                        job.id, job.limit, job.uncut
                    ));
                }
                let scope = job.spec.scope.as_deref();
                self.may_use(core, job.spec.cred.uid, scope, &[*part])
                    .map_err(|why| format!("job {} started: {why}", job.id))
            }
            _ => Ok(()),
        }
    }

    /// A tied job is not ended while somebody waits for it, or might still come back to.
    fn may_abandon(&self, st: &State, id: JobId, now: Time) -> Result<(), String> {
        if !st.jobs.get(id).is_some_and(|j| j.spec.tied) {
            return Ok(());
        }
        if self.waiting.get(&id).is_some_and(|w| !w.is_empty()) {
            return Err(format!(
                "tied job {id} is ended although somebody waits for it"
            ));
        }
        if let Some(by) = self.alone.get(&id).filter(|by| **by > now) {
            return Err(format!(
                "tied job {id} is ended although its clients have until {by:?} to come back"
            ));
        }
        Ok(())
    }

    /// Jobs can be given to a scope, or start in it, only while it and all around it go on.
    fn may_use(
        &self,
        core: &Core,
        uid: u32,
        scope: Option<&str>,
        parts: &[PartIdx],
    ) -> Result<(), String> {
        let parts = parts.iter().filter_map(|p| core.part_config(*p));
        let Some(path) = scope else {
            for part in parts {
                if part.require_scope {
                    return Err(format!("partition {} insists on a scope", part.name));
                }
            }
            return Ok(());
        };
        if over(&self.scopes, uid, path) {
            return Err(format!("scope {path} is over"));
        }
        let names: Vec<&str> = parts.map(|p| &*p.name).collect();
        for (path, book) in self.around(uid, path) {
            if book.stopped {
                return Err(format!("scope {path} is stopped"));
            }
            let only = &book.limits.partitions;
            if let Some(other) = names
                .iter()
                .find(|n| !only.is_empty() && !only.iter().any(|o| o == *n))
            {
                return Err(format!("scope {path} does not allow partition {other}"));
            }
        }
        Ok(())
    }

    /// What has been spent and what has been promised, the new jobs included, fits the
    /// budgets, and the jobs that are not over are few enough.
    fn within_limits(
        &self,
        core: &Core,
        st: &State,
        uid: u32,
        path: &str,
        new: &[JobId],
    ) -> Result<(), String> {
        let mut wanted = (0, 0);
        for job in new.iter().filter_map(|id| st.jobs.get(*id)) {
            let (gpu, cpu) = cost(core, job, job.limit);
            wanted = (wanted.0 + gpu, wanted.1 + cpu);
        }
        for (path, book) in self.around(uid, path) {
            let unfinished: Vec<&Job> = (st.jobs.iter())
                .filter(|j| j.end.is_none() && in_scope(j, uid, path))
                .map(|j| &**j)
                .collect();
            if let Some(most) = book.limits.jobs
                && unfinished.len() > most as usize
            {
                return Err(format!(
                    "scope {path} has {} jobs that are not over, and may have {most}",
                    unfinished.len()
                ));
            }
            let promised = unfinished.iter().fold((0, 0), |sum, job| {
                let (gpu, cpu) = cost(core, job, job.limit);
                (sum.0 + gpu, sum.1 + cpu)
            });
            for (what, budget, spent, promised, wanted) in [
                ("GPU", book.limits.gpu, book.spent.gpu, promised.0, wanted.0),
                ("CPU", book.limits.cpu, book.spent.cpu, promised.1, wanted.1),
            ] {
                let Some(budget) = budget.filter(|_| wanted > 0) else {
                    continue;
                };
                let all = i128::from(spent.0) + promised;
                if all > i128::from(budget.0.max(0)) {
                    return Err(format!(
                        "scope {path} has {budget:?} of {what}, and {all} ms are spent or promised"
                    ));
                }
            }
        }
        Ok(())
    }

    /// A scope ends only for a reason.
    fn may_end(&self, uid: u32, path: &str, why: End, at: Time) -> Result<(), String> {
        let Some(book) = self.scopes.get(&(uid, path.to_owned())) else {
            return Err(format!("scope {path} ended and was never opened"));
        };
        match why {
            End::LeaseExpired => {
                let Some(lease) = book.limits.lease else {
                    return Err(format!("scope {path} has no lease and ran out of it"));
                };
                if self.attended(uid, path) {
                    return Err(format!(
                        "the lease of {path} ran out while somebody was there"
                    ));
                }
                let since = book.seen.max(self.started);
                if at < since + lease {
                    return Err(format!(
                        "the lease of {path} ran out after {:?} of {lease:?}",
                        at - since
                    ));
                }
                Ok(())
            }
            End::Won(job) => {
                if book.winner != Some(job) {
                    return Err(format!(
                        "scope {path} was won by job {job}, the first to succeed was {:?}",
                        book.winner
                    ));
                }
                Ok(())
            }
            End::Stopped(who) if who != uid => {
                Err(format!("user {who} ended scope {path} of {uid}"))
            }
            End::Stopped(_) | End::Unused => Ok(()),
        }
    }

    // --- what must hold when the controller has settled -------------------------------

    pub(in crate::world) fn settled(&mut self, st: &State, now: Time) -> Result<(), String> {
        for ((uid, path), book) in &self.scopes {
            if over(&self.scopes, *uid, path) {
                let left = (st.jobs.iter()).find(|j| {
                    in_scope(j, *uid, path)
                        && j.end.is_none()
                        && (!j.holds_resources() || j.ending.is_none())
                });
                if let Some(job) = left {
                    return Err(format!(
                        "scope {path} is over and job {} is left: {:?}, {:?}",
                        job.id, job.state, job.ending
                    ));
                }
                continue;
            }
            if let Some(lease) = book.limits.lease
                && !self.attended(*uid, path)
                && now >= book.seen.max(self.started) + lease
            {
                return Err(format!(
                    "scope {path} is open although nobody was there for {:?} of {lease:?}",
                    now - book.seen.max(self.started)
                ));
            }
            if let Some(job) = book.winner {
                return Err(format!("scope {path} goes on although job {job} won it"));
            }
        }
        // A job that is queued again after it has ended is tied to nobody.
        self.alone.retain(|id, _| {
            let job = st.jobs.get(*id);
            job.is_some_and(|j| j.end.is_none() && j.spec.tied)
        });
        let left = self
            .alone
            .iter()
            .find(|(id, by)| now >= **by && st.jobs.get(**id).is_some_and(|j| j.ending.is_none()));
        if let Some((job, by)) = left {
            return Err(format!(
                "tied job {job} is there although nobody has waited for it since {by:?}"
            ));
        }
        Ok(())
    }

    /// Only the winner of a scope succeeds after it was won, apart from those that were all
    /// but over.
    pub(in crate::world) fn after_winning(&self, st: &State, event: &Event) -> Result<(), String> {
        let Event::Finished { run, state, .. } = event else {
            return Ok(());
        };
        if *state != JobState::Completed {
            return Ok(());
        }
        let Some(job) = st.jobs.get(run.job) else {
            return Ok(());
        };
        let Some(path) = &job.spec.scope else {
            return Ok(());
        };
        for (path, book) in self.around(job.spec.cred.uid, path) {
            let Some((End::Won(winner), _)) = book.ended else {
                continue;
            };
            if job.id != winner && !book.finishing.contains(&job.id) {
                return Err(format!(
                    "job {} succeeded in scope {path} although job {winner} had won it",
                    job.id
                ));
            }
        }
        Ok(())
    }
}
