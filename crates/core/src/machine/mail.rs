//! Active-runtime thresholds. An explicit event records each trigger before
//! the corresponding message can be claimed, even on a large clock advance.
use super::{Caller, Core, Event, Job, JobState, Reason, Run, Span, Time, Timer};
use crate::mail::{Change, Claim, Kind, Outcome};
use crate::msg::{ApiError, ErrorCode, JobChange};
use crate::spec::JobSpec;

const TIMED: [(Kind, i128); 4] = [
    (Kind::Half, 50),
    (Kind::Eighty, 80),
    (Kind::Ninety, 90),
    (Kind::Limit, 100),
];

fn thresholds(job: &Job) -> impl Iterator<Item = (Kind, Time)> + '_ {
    TIMED.into_iter().filter_map(|(kind, percent)| {
        if job.state != JobState::Running
            || job.ending.is_some()
            || job.limit.is_unlimited()
            || !job.spec.mail.as_ref()?.events.contains(&kind)
        {
            return None;
        }
        let elapsed = (i128::from(job.limit.0) * percent + 99) / 100;
        Some((kind, job.start? + job.suspended_for + Span(elapsed as i64)))
    })
}

impl Core {
    pub(super) fn resolve_mail(&self, who: &Caller, spec: &mut JobSpec) -> Result<(), ApiError> {
        let Some(plan) = &mut spec.mail else {
            return Ok(());
        };
        if self.cfg.params.mail_program.is_none() {
            return Err(ApiError::new(
                ErrorCode::Invalid,
                "job mail is disabled (MailProg)",
            ));
        }
        plan.resolve(who.name.as_deref(), self.cfg.params.mail_domain.as_deref())
            .map_err(|why| ApiError::new(ErrorCode::Invalid, why))
    }

    pub(super) fn trigger_mail(&mut self, job: &Job, kind: Kind) {
        if job
            .spec
            .mail
            .as_ref()
            .is_some_and(|plan| plan.events.contains(&kind))
            && !self.st.mail.fired(job.run(), kind)
        {
            self.emit(Event::Mail(Change::Trigger(job.run(), kind, self.now)));
        }
    }

    pub(super) fn check_mail(&mut self, run: Run) {
        if let Some(job) = self
            .job(run.job)
            .filter(|j| j.run() == run && j.spec.mail.is_some())
        {
            for (kind, at) in thresholds(&job) {
                if at <= self.now {
                    self.trigger_mail(&job, kind);
                }
            }
        }
    }

    pub(super) fn watch_mail(&mut self, job: &Job) {
        if job.spec.mail.is_some() {
            for (kind, at) in thresholds(job) {
                if !self.st.mail.fired(job.run(), kind) {
                    self.timer(at, Timer::Mail(job.run()));
                }
            }
        }
    }

    pub(super) fn before_mail(&mut self, event: &Event) {
        let id = match event {
            Event::Ending { run, .. }
            | Event::Finished { run, .. }
            | Event::Requeued { run, .. } => run.job,
            Event::Suspended { job, .. }
            | Event::Changed {
                job,
                change: JobChange::Limit(_),
                ..
            } => *job,
            _ => return,
        };
        if let Some(job) = self.job(id).filter(|j| j.spec.mail.is_some()) {
            for (kind, at) in thresholds(&job) {
                self.timers.remove(&(at, Timer::Mail(job.run())));
                if at <= self.now {
                    self.trigger_mail(&job, kind);
                }
            }
            if matches!(
                event,
                Event::Finished {
                    reason: Reason::TimeLimit,
                    ..
                }
            ) {
                self.trigger_mail(&job, Kind::Limit);
            }
        }
    }

    pub(super) fn after_mail(&mut self, event: &Event) {
        let id = match event {
            Event::Started { run, .. } => run.job,
            Event::Resumed { job, .. }
            | Event::Changed {
                job,
                change: JobChange::Limit(_),
                ..
            } => *job,
            Event::Named(..)
            | Event::Submitted { .. }
            | Event::Ending { .. }
            | Event::NodeDone { .. }
            | Event::Finished { .. }
            | Event::Requeued { .. }
            | Event::Held { .. }
            | Event::Changed { .. }
            | Event::Suspended { .. }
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
            | Event::Relicensed { .. }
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
            | Event::Reboot(..)
            | Event::MemoryReleased(..)
            | Event::Crontab(_)
            | Event::Trigger(_)
            | Event::SuspendUpdated { .. }
            | Event::EpochFence { .. }
            | Event::DynamicNode(_)
            | Event::Ecosystem(_)
            | Event::JobResized { .. }
            | Event::PartitionConfigUpdated { .. } => return,
        };
        if let Some(job) = self.job(id) {
            self.watch_mail(&job);
        }
    }

    /// Reserve before dispatch. The caller must wait for this position to
    /// become durable before calling the local provider.
    pub fn claim_mail(&mut self, now: Time) -> Option<(u64, Claim)> {
        self.tick(now);
        let (due, claim) = self.st.mail.next()?;
        if due > self.now {
            return None;
        }
        self.emit(Event::Mail(Change::Claim(claim, self.now)));
        Some((self.st.applied, claim))
    }

    /// Stale results cannot settle a second attempt with the same message id.
    pub fn settle_mail(&mut self, now: Time, claim: Claim, outcome: Outcome) -> bool {
        if self.st.mail.claimed != Some(claim) {
            return false;
        }
        self.tick(now);
        self.emit(Event::Mail(Change::Receipt(claim, outcome, self.now)));
        true
    }
}
