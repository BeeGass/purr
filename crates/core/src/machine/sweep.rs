//! All allocation-local pull operations are serialized with job state changes.

use super::{Caller, Core};
use crate::event::Event;
use crate::ids::Run;
use crate::job::JobState;
use crate::msg::{ApiError, ErrorCode};
use crate::sweep::{Answer, Change, Operation, Plan};

fn invalid(why: &'static str) -> ApiError {
    ApiError::new(ErrorCode::Invalid, why)
}

impl Core {
    pub(super) fn sweep(
        &mut self,
        who: &Caller,
        run: Run,
        op: Operation,
    ) -> Result<Answer, ApiError> {
        let job = self.job(run.job).ok_or(ErrorCode::InvalidJobId)?;
        if job.spec.cred.uid != who.cred.uid || !self.is_in_reach(who, &job) {
            return Err(ErrorCode::AccessDenied.into());
        }
        if job.run() != run {
            return Err(ErrorCode::JobState.into());
        }
        let live = job.state == JobState::Running && job.holds_resources() && job.ending.is_none();
        if !live && !matches!(op, Operation::Status) {
            return Err(ErrorCode::JobState.into());
        }
        // No background scan. Every caller observes expirations before making a
        // decision, even if the original worker disappeared during recovery.
        if live {
            while let Some(ticket) = self
                .st
                .sweeps
                .get(&run.job)
                .and_then(|q| q.expired(self.now))
            {
                self.change_sweep(run, Change::Expired(ticket));
                if self.out.fatal.is_some() {
                    return Err(ErrorCode::Internal.into());
                }
            }
        }
        let queue = self
            .st
            .sweeps
            .get(&run.job)
            .ok_or_else(|| invalid("no sweep on this job"));
        match op {
            Operation::Status => Ok(Answer::Status(queue?.status())),
            Operation::Pull {
                worker,
                sequence,
                command,
            } => {
                let queue = queue?;
                let result = queue
                    .pull(self.now, worker, sequence, command)
                    .map_err(invalid)?;
                if let Answer::Granted(ticket, _) = result
                    && !queue.owns(ticket)
                {
                    self.change_sweep(run, Change::Granted(ticket));
                }
                Ok(result)
            }
            Operation::Complete(ticket, code) => {
                let (answer, publish) =
                    queue?.completion(ticket, code, self.now).map_err(invalid)?;
                if publish {
                    self.change_sweep(run, Change::Completed(ticket, code));
                }
                Ok(answer)
            }
            Operation::Open(plan) => self.open_sweep(run, who.cred.uid, plan),
        }
    }

    fn open_sweep(&mut self, run: Run, uid: u32, plan: Plan) -> Result<Answer, ApiError> {
        if let Some(queue) = self.st.sweeps.get(&run.job) {
            return if queue.matches(&plan) {
                Ok(Answer::Status(queue.status()))
            } else {
                Err(invalid("the allocation already has a different sweep"))
            };
        }
        let tasks = plan.tasks().map_err(invalid)?.len();
        let (mut all, mut own) = (tasks, tasks);
        for (id, other) in &self.st.sweeps {
            let summary = other.status();
            if !summary.closed {
                all += summary.total as usize;
                if self
                    .st
                    .jobs
                    .get(*id)
                    .is_some_and(|j| j.spec.cred.uid == uid)
                {
                    own += summary.total as usize;
                }
            }
        }
        if own > 200_000 || all > 1_000_000 {
            return Err(invalid("sweep capacity exceeded"));
        }
        self.change_sweep(run, Change::Opened(plan));
        let queue = self.st.sweeps.get(&run.job).ok_or(ErrorCode::Internal)?;
        Ok(Answer::Status(queue.status()))
    }

    fn change_sweep(&mut self, run: Run, change: Change) {
        self.emit(Event::Sweep {
            run,
            at: self.now,
            change: Box::new(change),
        });
    }
}
