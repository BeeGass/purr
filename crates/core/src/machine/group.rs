//! Transactional admission for dissimilar batch components.

use super::{Caller, Core};
use crate::ids::JobId;
use crate::job::JobState;
use crate::msg::{ApiError, ErrorCode, Reply};
use crate::spec::{Group, JobKind, JobSpec};

impl Core {
    /// A component can consume the last available submission, credit or scope
    /// slot. Apply admissions in order to a private state, then commit once.
    pub(super) fn submit_group(&mut self, who: &Caller, specs: Vec<JobSpec>) -> Reply {
        let invalid = |s| Reply::Refused(ApiError::new(ErrorCode::Invalid, s));
        if !(2..=Group::MAX).contains(&specs.len()) {
            return invalid("a group needs between 2 and 32 components");
        }
        let group = Group {
            first: JobId(self.st.next_job),
            count: specs.len() as u32,
        };
        if group.first.0.checked_add(group.count).is_none() {
            return Reply::Refused(ErrorCode::TooManyJobs.into());
        }
        let group_kind = specs[0].kind;
        if !matches!(group_kind, JobKind::Batch | JobKind::Alloc) {
            return invalid(
                "each component needs a batch or allocation job in one partition and the same scope, without an array or key",
            );
        }
        let scope = specs[0].scope.as_ref().or(who.scope.as_ref());
        for (position, spec) in specs.iter().enumerate() {
            if spec.kind != group_kind
                || spec.tied
                || spec.array.is_some()
                || spec.group.is_some()
                || spec.dispatch.is_some()
                || spec.service.is_some()
                || spec.key.is_some()
                || spec.partitions.len() > 1
                || spec.scope.as_ref().or(who.scope.as_ref()) != scope
            {
                return invalid(
                    "each component needs a batch or allocation job in one partition and the same scope, without an array or key",
                );
            }
            // A dependency on another member can only be met after the very
            // grant it blocks. Only dependencies on older jobs may enter.
            if spec.dependency.as_ref().is_some_and(|dep| {
                (dep.all || dep.terms.len() == 1)
                    && dep.terms.contains(&crate::spec::DepTerm::Singleton)
            }) && specs[..position]
                .iter()
                .any(|earlier| earlier.name == spec.name)
            {
                return invalid("a singleton cannot wait for a same-name member of its own group");
            }
            if let Some(dep) = &spec.dependency
                && let Err(e) = self.check_dependency(group.first, dep)
            {
                return Reply::Refused(e);
            }
        }
        let buffered = std::mem::take(&mut self.out);
        let mut trial = self.clone();
        self.out = buffered;
        for (id, mut spec) in group.jobs().zip(specs) {
            spec.group = Some(group);
            if let Err(why) = trial.submit(who, spec) {
                return Reply::Refused(why);
            }
            let Some(job) = trial.job(id) else {
                return invalid("component registration failed");
            };
            if job.state != JobState::Pending
                || job.parts.len() != 1
                || trial
                    .partition_of(&job)
                    .is_none_or(|part| part.sharing.spare)
            {
                return invalid("a group needs ordinary partitions and valid dependencies");
            }
        }
        let mut batch = std::mem::take(&mut self.out);
        batch.events.append(&mut trial.out.events);
        batch.effects.append(&mut trial.out.effects);
        batch.news.append(&mut trial.out.news);
        if trial.out.fatal.is_some() {
            batch.fatal = trial.out.fatal.take();
        }
        trial.out = batch;
        *self = trial;
        Reply::Submitted {
            job: group.first,
            tasks: 0,
            known: false,
        }
    }
}
