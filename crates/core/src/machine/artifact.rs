//! Artifact metadata on the controller. The server verifies and stores the
//! bytes and returns the reply only after the transaction is durable.

use super::{Caller, Core};
use crate::artifact::{self, Artifact};
use crate::event::Event;
use crate::ids::JobId;
use crate::job::JobState;
use crate::msg::{ApiError, ErrorCode};
use crate::time::Time;

impl Core {
    /// True for an exact retransmission. Validate before charging for data.
    ///
    /// # Errors
    /// Only the current, running attempt in the caller's scope may publish.
    pub fn check_artifact(&self, who: &Caller, info: &Artifact) -> Result<bool, ApiError> {
        let job = self
            .st
            .jobs
            .get(info.run.job)
            .ok_or(ErrorCode::InvalidJobId)?;
        if who.cred.uid != job.spec.cred.uid
            || !self.is_in_reach(who, job)
            || job.spec.tenant.is_some()
        {
            return Err(ErrorCode::AccessDenied.into());
        }
        if job.run() != info.run
            || job.state != JobState::Running
            || job.ending.is_some()
            || !job.holds_resources()
        {
            return Err(ErrorCode::JobState.into());
        }
        let invalid = |why| ApiError::new(ErrorCode::Invalid, why);
        if !artifact::valid(&info.name)
            || info.bytes as usize > artifact::LIMIT
            || info.rows > info.bytes
        {
            return Err(invalid("invalid artifact name, length or row count"));
        }
        if let Some(work) = &job.work {
            if let Some(old) = work.artifacts.iter().find(|a| a.name == info.name) {
                return if old == info {
                    Ok(true)
                } else {
                    Err(invalid("artifact name is already bound"))
                };
            }
            if work.artifacts.len() >= artifact::MOST {
                return Err(invalid("too many artifacts on this attempt"));
            }
        }
        if !crate::outcome::fits(&job.spec.labels, &info.fields()) {
            return Err(invalid("not enough outcome entries for this artifact"));
        }
        Ok(false)
    }

    /// Record verified data. Only the controller's upload handler supplies this descriptor.
    ///
    /// # Errors
    /// Returns the same admission errors as [`Self::check_artifact`].
    pub fn publish_artifact(
        &mut self,
        now: Time,
        who: &Caller,
        info: &Artifact,
    ) -> Result<(), ApiError> {
        self.tick(now);
        if !self.check_artifact(who, info)? {
            self.emit(Event::Artifact(Box::new(info.clone())));
        }
        Ok(())
    }

    /// Check authorization at retrieval time, even for a caller with a known digest.
    ///
    /// # Errors
    /// Incomplete jobs, old attempts and objects outside the current scope are unavailable.
    pub fn artifact(&self, who: &Caller, id: JobId, name: &str) -> Result<&Artifact, ApiError> {
        let job = self.st.jobs.get(id).ok_or(ErrorCode::InvalidJobId)?;
        if job.spec.cred.uid != who.cred.uid
            || !self.is_in_reach(who, job)
            || job.spec.tenant.is_some()
        {
            return Err(ErrorCode::AccessDenied.into());
        }
        if job.state != JobState::Completed || !job.exit.success() || job.end.is_none() {
            return Err(ErrorCode::JobState.into());
        }
        job.work
            .as_ref()
            .and_then(|w| {
                w.artifacts
                    .iter()
                    .find(|a| a.run == job.run() && a.name == name)
            })
            .ok_or_else(|| ApiError::new(ErrorCode::Invalid, "no such retained artifact"))
    }
}
