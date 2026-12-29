//! Taking a cancellation back: `purr undo`. See `docs/design/undo.md`.
//!
//! The site can set a hard time limit. Otherwise a job can come back as long as
//! the controller retains it. Dependent jobs each have their own cancellation time.

use std::collections::BTreeMap;
use std::sync::Arc;

use super::{Caller, Core};
use crate::event::Event;
use crate::ids::JobId;
use crate::job::{EndCause, Job, JobState, Reason};
use crate::msg::{ApiError, Back, ErrorCode, JobSel, Reply, Restored};
use crate::spec::{DepTerm, JobKind};
use crate::time::{Span, Time};

/// Minimum retention for cancellations when the site sets no undo window.
const UNDO: Span = Span::from_secs(60);

impl Core {
    /// Check time at admission, independently of retention and the purge timer.
    /// A late cleanup report must never restart the clock.
    fn check_undo_window(&self, job: &Job) -> Result<(), &'static str> {
        let Some(window) = self.cfg.params.undo_window else {
            return Ok(());
        };
        if window == Span(0) {
            return Err("undo is disabled by UndoWindow=0");
        }
        let cancelled = if job.alloc.is_none() {
            job.end
        } else if let Some(ending) = &job.ending {
            Some(ending.since)
        } else {
            self.st.cancelled_at.get(&job.id).copied()
        };
        // An older snapshot may have kept only the time cleanup finished.
        if cancelled.is_none() {
            return Err("the time of cancellation is unknown");
        }
        if !self.now.permits_undo(cancelled, window) {
            return Err("the cancellation is outside UndoWindow");
        }
        Ok(())
    }

    /// A long window can require retaining a job beyond MinJobAge.
    pub(super) fn retain_for_undo(&self, job: &Job, end: Time) -> bool {
        let waited = job.reason == Reason::DependencyNeverSatisfied;
        job.state == JobState::Cancelled
            && (job.cancelled_by.is_some() || waited)
            && if self.cfg.params.undo_window.is_some() {
                self.check_undo_window(job).is_ok()
            } else {
                self.now < end + UNDO
            }
    }

    /// Takes back the cancellation of these jobs, or of those that the caller cancelled last.
    pub(super) fn undo(&mut self, who: &Caller, mut jobs: Vec<JobSel>) -> Reply {
        if jobs.is_empty() {
            let last = self.cancelled.get(&who.cred.uid).cloned();
            jobs = last
                .unwrap_or_default()
                .into_iter()
                .map(JobSel::job)
                .collect();
            if jobs.is_empty() {
                let why = "nothing of yours was cancelled since the controller started; name \
                           the job";
                return Reply::Refused(ApiError::new(ErrorCode::InvalidJobId, why));
            }
        }
        // In the order of their ids, as a job only waits for older ones.
        let mut chosen: BTreeMap<JobId, usize> = BTreeMap::new();
        for (i, sel) in jobs.iter().enumerate() {
            for id in self.select(sel) {
                chosen.entry(id).or_insert(i);
            }
        }
        // For each selector, why nothing of it came back; none once something did.
        let gone = ApiError::new(ErrorCode::InvalidJobId, "no such job is in memory");
        let mut refused: Vec<Option<ApiError>> = vec![Some(gone); jobs.len()];
        let mut seen = vec![false; jobs.len()];
        let mut back = Vec::new();
        for (id, i) in chosen {
            let Some(job) = self.job(id) else {
                continue;
            };
            match self.may_undo(who, &job) {
                Ok(how) => {
                    back.push(self.bring_back(&job, how, None));
                    (refused[i], seen[i]) = (None, true);
                }
                // The first reason stands for an array, where one task that cannot come
                // back is no reason to complain.
                Err(e) if !std::mem::replace(&mut seen[i], true) => refused[i] = Some(e),
                Err(_) => {}
            }
        }
        self.bring_dependents(who, &mut back);
        let failed = jobs.into_iter().zip(refused);
        let failed = failed.filter_map(|(sel, why)| Some((sel, why?))).collect();
        Reply::Undone { back, failed }
    }

    /// How a job would come back, or why it cannot.
    fn may_undo(&mut self, who: &Caller, job: &Job) -> Result<Back, ApiError> {
        let refuse = |code, why: &str| Err(ApiError::new(code, why));
        if job.spec.service.is_some() {
            return refuse(
                ErrorCode::JobState,
                "service slots are managed by the deployment",
            );
        }
        if !self.may_touch(who, job) {
            return Err(ErrorCode::AccessDenied.into());
        }
        if job.state != JobState::Cancelled {
            return refuse(ErrorCode::JobState, "it was not cancelled");
        }
        let stopping = job.end.is_none();
        let waited = job.reason == Reason::DependencyNeverSatisfied && job.alloc.is_none();
        let by = job.cancelled_by;
        if (!waited && by.is_none())
            || (stopping
                && !matches!(
                    job.ending.as_ref().map(|e| e.cause),
                    Some(EndCause::Cancelled(_))
                ))
        {
            let why = "it was not cancelled by a user, but with its client or its scope";
            return refuse(ErrorCode::JobState, why);
        }
        if by.is_some_and(|by| by != who.cred.uid) && !self.is_operator(who) {
            let why = "somebody else cancelled it";
            return refuse(ErrorCode::AccessDenied, why);
        }
        self.restore_mode(job)
    }

    /// A dependent coming back automatically is subject to the same cutoff,
    /// job-kind restrictions, keys and admission checks as one named directly.
    fn restore_mode(&mut self, job: &Job) -> Result<Back, ApiError> {
        let refuse = |code, why: &str| Err(ApiError::new(code, why));
        if job.spec.group.is_some() && job.attempt == 0 && job.alloc.is_none() {
            return refuse(ErrorCode::JobState, "resubmit the cancelled group together");
        }
        let stopping = job.end.is_none();
        if let Err(why) = self.check_undo_window(job) {
            return refuse(ErrorCode::JobState, why);
        }
        if job.spec.kind != JobKind::Batch {
            let why = "the command that ran it is gone; only batch jobs can come back";
            return refuse(ErrorCode::BatchOnly, why);
        }
        // The client of a tied job left while it was ending: it would be cancelled again.
        if stopping && self.abandoned.contains(&job.id) {
            let why = "the command that waited for it is gone";
            return refuse(ErrorCode::JobState, why);
        }
        // What runs again has to bear being started again.
        let ran = stopping || job.alloc.is_some();
        if ran && !job.spec.requeue.unwrap_or(self.cfg.params.requeue) {
            let why = "it ran, and may not be started again (--no-requeue or JobRequeue=0)";
            return refuse(ErrorCode::NotRequeueable, why);
        }
        if job.alloc.is_none() && self.is_hopeless(job) {
            let why = "a job that it waits for did not end as it has to; bring that one back too";
            return refuse(ErrorCode::Dependency, why);
        }
        self.may_repeat(job).map_err(ApiError::from)?;
        if let Some(key) = &job.spec.key {
            let first = job.array.map_or(job.id, |a| a.base);
            let holder = self.st.keys.find(job.spec.cred.uid, key);
            if let Some((other, _)) = holder.filter(|&(holder, _)| holder != first) {
                let why = format!("job {other} was submitted with its key since");
                return Err(ApiError::new(ErrorCode::KeyReused, why));
            }
        }
        Ok(if stopping {
            Back::Stopping
        } else if job.alloc.is_some() {
            Back::Restarted
        } else {
            Back::Waiting
        })
    }

    /// Records that a cancellation is taken back and puts the job where it now belongs.
    fn bring_back(&mut self, job: &Arc<Job>, how: Back, after: Option<JobId>) -> Restored {
        if let Some(end) = job.end {
            self.finished.remove(&(end, job.id));
        }
        self.emit(Event::Undone {
            run: job.run(),
            at: self.now,
        });
        if let Some(back) = self.job(job.id)
            && back.end.is_none()
            && back.state == JobState::Pending
        {
            // An attempt still stopping has kept its charge. A finished one lost it.
            if job.end.is_some() {
                self.count_job(&back, 1);
            }
            self.index_dependency(&back);
            self.refresh(job.id);
            self.wake_dependents(&back);
        }
        Restored {
            job: job.id,
            array: job.array,
            name: job.spec.name.clone(),
            how,
            after,
        }
    }

    /// Brings back what was cancelled because it waited for a job that is back now, and what
    /// waited for that in turn.
    fn bring_dependents(&mut self, who: &Caller, back: &mut Vec<Restored>) {
        let mut next = 0;
        while next < back.len() {
            let (id, base) = (back[next].job, back[next].array.map(|a| a.base));
            next += 1;
            let waited_for = |job: &Job| {
                job.spec
                    .dependency
                    .iter()
                    .flat_map(|d| &d.terms)
                    .any(|term| {
                        let target = match term {
                            DepTerm::After(t, _)
                            | DepTerm::AfterAny(t)
                            | DepTerm::AfterOk(t)
                            | DepTerm::AfterNotOk(t)
                            | DepTerm::AfterCorr(t)
                            | DepTerm::AfterIf(t, _) => t.job,
                            DepTerm::Singleton => return false,
                        };
                        target == id || Some(target) == base
                    })
            };
            let lost: Vec<Arc<Job>> = self
                .st
                .jobs
                .iter()
                .filter(|j| j.state == JobState::Cancelled && j.end.is_some())
                .filter(|j| j.reason == Reason::DependencyNeverSatisfied && j.alloc.is_none())
                .filter(|j| waited_for(j))
                .cloned()
                .collect();
            for job in lost {
                if who.scoped_token && !self.is_in_reach(who, &job) {
                    continue;
                }
                if let Ok(Back::Waiting) = self.restore_mode(&job) {
                    back.push(self.bring_back(&job, Back::Waiting, Some(id)));
                }
            }
        }
    }
}
