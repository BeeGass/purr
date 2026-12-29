//! Application reports, stall timers and checkpoint handoff.

use super::{Caller, Core, Timer};
use crate::event::Event;
use crate::ids::{NodeIdx, Run};
use crate::job::{EndCause, Job, JobState};
use crate::msg::{ApiError, ErrorCode};
use crate::time::{Span, Time};
use crate::work::{Checkpoint, MAX_ID, Notice, Progress, Update, Work};

impl Core {
    fn stall_deadline(job: &Job) -> Option<Time> {
        let interval = job.spec.stall_after?;
        if job.state != JobState::Running || job.ending.is_some() {
            return None;
        }
        let work = job.work.as_deref();
        if work.is_some_and(|w| !w.pause.nodes.is_empty()) {
            return None;
        }
        let paused = work.map_or(Span(0), |w| w.pause.total);
        let sample = work.and_then(|w| w.sample(job.attempt));
        let last = sample.map_or(Span(0), |p| p.elapsed);
        Some(job.start? + job.suspended_for + paused + last + interval)
    }

    /// Use the union of GPU pauses, including across controller restarts. Old
    /// attempts and reports from outside this allocation cannot defer a stall.
    pub(super) fn guest_pause(&mut self, node: NodeIdx, run: Run, frozen: bool) {
        let Some(job) = self.job(run.job) else { return };
        let paused = job
            .work
            .as_ref()
            .is_some_and(|w| w.pause.nodes.contains(&node));
        if paused == frozen
            || job.run() != run
            || job.ending.is_some()
            || !job.spec.save_and_yield
            || !job.alloc.as_ref().is_some_and(|a| a.guest)
            || !self.on_node[node.idx()].contains(&run.job)
        {
            return;
        }
        self.forget_progress(&job);
        self.forget_clocks(&job);
        let elapsed = self.ran(&job);
        let mut work = job.work.clone().unwrap_or_default();
        let pause = &mut work.pause;
        if frozen {
            if pause.nodes.is_empty() {
                pause.since = elapsed;
            }
            pause.nodes.insert(node);
        } else {
            pause.nodes.remove(&node);
            if pause.nodes.is_empty() {
                let extra = elapsed.0.saturating_sub(pause.since.0).max(0);
                pause.total.0 = pause.total.0.saturating_add(extra);
            }
        }
        let paused = !pause.nodes.is_empty();
        self.record_work(run, work, Notice::Paused(paused));
        if let Some(updated) = self.job(run.job) {
            self.watch_progress(&updated);
        }
    }

    pub(super) fn watch_progress(&mut self, job: &Job) {
        if let Some(at) = Self::stall_deadline(job) {
            self.timer(at, Timer::Stall(job.run()));
        }
    }

    pub(super) fn forget_progress(&mut self, job: &Job) {
        if let Some(at) = Self::stall_deadline(job) {
            self.timers.remove(&(at, Timer::Stall(job.run())));
        }
    }

    pub(super) fn check_stall(&mut self, run: Run) {
        let Some(job) = self.job(run.job).filter(|j| j.run() == run) else {
            return;
        };
        let Some(at) = Self::stall_deadline(&job) else {
            return;
        };
        if at > self.now {
            return self.watch_progress(&job);
        }
        let mut work = job.work.clone().unwrap_or_default();
        work.stalled = Some(run.attempt);
        self.record_work(run, work, Notice::Stalled);
        self.end(&job, EndCause::Yield);
    }

    pub(super) fn record_work(&mut self, run: Run, work: Box<Work>, notice: Notice) {
        self.emit(Event::Work {
            run,
            work,
            notice,
            at: self.now,
        });
    }

    pub(super) fn update_work(
        &mut self,
        who: &Caller,
        run: Run,
        update: Update,
    ) -> Result<(), ApiError> {
        let job = self.job(run.job).ok_or(ErrorCode::InvalidJobId)?;
        if !self.is_in_reach(who, &job)
            || (who.cred.uid != job.spec.cred.uid
                && !(matches!(update, Update::Yield) && self.is_operator(who)))
        {
            return Err(ErrorCode::AccessDenied.into());
        }
        if job.run() != run || !job.holds_resources() {
            return Err(ErrorCode::JobState.into());
        }
        let cause = job.ending.as_ref().map(|e| e.cause);
        let mut work = job.work.clone().unwrap_or_default();
        let attempt = run.attempt;
        let at = self.now;
        match update {
            Update::Progress(steps) | Update::Interval(steps, _) => {
                if job.state != JobState::Running || cause.is_some() || !work.pause.nodes.is_empty()
                {
                    return Err(ErrorCode::JobState.into());
                }
                let elapsed = Span(self.ran(&job).0.saturating_sub(work.pause.total.0).max(0));
                let last = work.sample(attempt);
                let previous = last.and_then(|p| p.every);
                let every = if let Update::Interval(_, n) = update {
                    if previous.is_some_and(|old| old != n)
                        || steps == 0
                        || previous.is_none() && last.is_some_and(|p| steps == p.steps)
                    {
                        return Err(ErrorCode::Invalid.into());
                    }
                    Some(n)
                } else {
                    previous
                };
                let before = last.map_or(0, |p| p.steps);
                let delta = steps.checked_sub(before).ok_or(ErrorCode::Invalid)?;
                // Retransmission must not postpone the stall deadline.
                if delta == 0 {
                    return Ok(());
                }
                let ms = elapsed.0.saturating_sub(last.map_or(0, |p| p.elapsed.0));
                let rate = u128::from(delta)
                    .saturating_mul(1_000_000)
                    .checked_div(ms.unsigned_abs().into())
                    .map(|v| u64::try_from(v).unwrap_or(u64::MAX));
                self.forget_progress(&job);
                let sample = Progress {
                    attempt,
                    steps,
                    at,
                    elapsed,
                    rate,
                    every,
                };
                work.progress = Some(sample);
                self.record_work(run, work, Notice::Advanced(sample));
                if let Some(after) = job.spec.stall_after {
                    self.timer(at + after, Timer::Stall(run));
                }
            }
            Update::Yield => {
                if !job.spec.save_and_yield || job.state != JobState::Running || cause.is_some() {
                    return Err(ErrorCode::JobState.into());
                }
                self.end(&job, EndCause::Yield);
            }
            Update::Checkpoint(id) => {
                if !job.spec.save_and_yield || cause != Some(EndCause::Yield) {
                    return Err(ErrorCode::JobState.into());
                }
                if id.trim().is_empty() || id.len() > MAX_ID || id.chars().any(char::is_control) {
                    return Err(ErrorCode::Invalid.into());
                }
                if let Some(old) = work.checkpoint.as_ref().filter(|c| c.attempt == attempt) {
                    return if old.id == id {
                        Ok(())
                    } else {
                        Err(ErrorCode::Invalid.into())
                    };
                }
                work.checkpoint = Some(Checkpoint { attempt, id, at });
                self.record_work(run, work, Notice::Saved);
            }
        }
        Ok(())
    }
}
