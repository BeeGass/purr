//! Coalescing pure agent work. Only a live job or a successful retained record
//! can answer another caller. A stale hit is never reconstructed from a job id.

use std::collections::HashMap;

use super::{Caller, Core};
use crate::ids::JobId;
use crate::job::JobState;
use crate::msg::{ApiError, ErrorCode};
use crate::outcome;
use crate::spec::{CONTENT_LABEL, JobKind, JobSpec};
use crate::time::Span;

const FRESH: Span = Span::from_secs(3600);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Key {
    uid: u32,
    scope: Option<String>,
    digest: String,
}

impl Key {
    fn of(spec: &JobSpec) -> Option<Self> {
        let digest = spec.content_key()?;
        Some(Self {
            uid: spec.cred.uid,
            scope: spec.scope.clone(),
            digest: digest.to_owned(),
        })
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct Index(HashMap<Key, JobId>);

impl Index {
    pub(super) fn submit(&mut self, id: JobId, spec: &JobSpec) {
        if let Some(key) = Key::of(spec) {
            // If several failed or expired attempts are still present on recovery, only
            // the latest one can speak for this key.
            let latest = self.0.entry(key).or_insert(id);
            *latest = (*latest).max(id);
        }
    }

    pub(super) fn forget(&mut self, id: JobId, spec: &JobSpec) {
        if let Some(key) = Key::of(spec)
            && self.0.get(&key) == Some(&id)
        {
            self.0.remove(&key);
        }
    }
}

impl Core {
    pub(super) fn find_content(
        &mut self,
        who: &Caller,
        spec: &JobSpec,
        digest: &str,
    ) -> Result<Option<(JobId, u32)>, ApiError> {
        if spec.kind != JobKind::Batch
            || spec.array.is_some()
            || spec.requeue != Some(false)
            || spec.dependency.is_some()
            || spec.hold
            || spec.begin.is_some()
            || outcome::of(&spec.labels).next().is_some()
            || spec
                .labels
                .iter()
                .filter(|(k, _)| k == CONTENT_LABEL)
                .count()
                != 1
            || digest.len() != 64
            || !digest.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(ApiError::new(ErrorCode::Invalid, "invalid content request"));
        }
        let uid = who.cred.uid;
        let scope = spec.scope.clone().or_else(|| who.scope.clone());
        if let Some(path) = &scope {
            self.may_enter(who, path)?;
        }
        let key = Key {
            uid,
            scope,
            digest: digest.to_owned(),
        };
        let Some(&id) = self.content.0.get(&key) else {
            return Ok(None);
        };
        let Some(job) = self.job(id) else {
            return Ok(None);
        };
        if let Some(path) = &key.scope
            && self
                .st
                .scopes
                .get(uid, path)
                .is_none_or(|s| s.opened > job.submit)
        {
            // A new scope of the same name is independent of the old one.
            return Ok(None);
        }
        if !self.is_in_reach(who, &job) || job.spec.scope != key.scope || job.spec.cred.uid != uid {
            return Err(ErrorCode::AccessDenied.into());
        }
        if let Some(end) = job.end
            && (job.state != JobState::Completed || !job.exit.success() || end + FRESH <= self.now)
        {
            return Ok(None);
        }
        // The digest is a lookup hint. Recheck the request after site policy, including
        // the actual stored script and environment, effective account and credentials.
        let mut checked = spec.clone();
        checked.scope = key.scope;
        checked.cred = who.cred.clone();
        if !self.is_operator(who) {
            checked.nice = checked.nice.max(0);
        }
        let allowed = self.admit(who, &checked)?;
        self.take_grant(&mut checked, allowed.grant);
        // A batch host can append its results to the labels as part of completion.
        // Compare only input labels, keeping the outcomes on the shared record.
        let mut original = (*job.spec).clone();
        outcome::forget(&mut original.labels);
        if checked != original || allowed.limit != job.uncut.unwrap_or(job.limit) {
            return Err(ApiError::new(
                ErrorCode::KeyReused,
                "the effective content request changed",
            ));
        }
        Ok(Some((id, 0)))
    }
}
