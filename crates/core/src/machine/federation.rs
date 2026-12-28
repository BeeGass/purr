//! The home never changes an existing binding. On the selected site the
//! submission itself records the receipt, atomically with normal admission.

use super::{Caller, Core};
use crate::event::Event;
use crate::federation::{Action, Admission, Dispatch, Policy, Record, Route, delivery, valid};
use crate::ids::JobId;
use crate::msg::{ApiError, ErrorCode, JobSel, Reply, SignalScope};
use crate::spec::{Constraint, JobKind, JobSpec};
use crate::time::Span;

fn denied() -> ApiError {
    ErrorCode::AccessDenied.into()
}

fn invalid(message: &str) -> ApiError {
    ApiError::new(ErrorCode::Invalid, message)
}

/// Site plugins must not accidentally turn a required feature into an
/// optional alternative or remove it altogether.
fn requires(constraint: &Constraint, feature: &str) -> bool {
    match constraint {
        Constraint::Has(name) => name == feature,
        Constraint::All(items) => items.iter().any(|c| requires(c, feature)),
        Constraint::Any(_) | Constraint::Not(_) | Constraint::Count(..) | Constraint::OneOf(_) => {
            false
        }
    }
}

fn actor(who: &Caller) -> Result<&str, ApiError> {
    if who.scoped_token || who.scope.is_some() || who.cred.uid < 1000 || who.cred.uid == u32::MAX {
        return Err(denied());
    }
    who.name.as_deref().filter(|s| valid(s)).ok_or_else(denied)
}

impl Core {
    fn policy(&self) -> Result<&Policy, ApiError> {
        let p = self
            .cfg
            .params
            .federation
            .as_ref()
            .ok_or_else(|| invalid("federation is disabled"))?;
        if !p.sites.contains(&self.cfg.name) {
            return Err(denied());
        }
        Ok(p)
    }

    fn route_at(&self, who: &Caller, key: &str) -> Result<Option<Record>, ApiError> {
        if !valid(key) {
            return Err(invalid("invalid federation key"));
        }
        let Some(row) = self.st.federation.lookup(actor(who)?, key) else {
            return Ok(None);
        };
        if row.uid != who.cred.uid || !row.route.allowed(self.policy()?) {
            return Err(denied());
        }
        let mut found = row.clone();
        if let Some(id) = row.job
            && let Some(job) = self.st.jobs.get(id)
        {
            found.state = Some(job.state);
        }
        Ok(Some(found))
    }

    fn check_binding(&self, who: &Caller, route: &Route) -> Result<Option<Record>, ApiError> {
        if route.owner != actor(who)? || !route.allowed(self.policy()?) {
            return Err(denied());
        }
        let previous = self.route_at(who, &route.key)?;
        if let Some(row) = &previous {
            if row.route != *route {
                return Err(ErrorCode::KeyReused.into());
            }
        } else if !self.st.federation.room(&route.owner) {
            return Err(ApiError::new(
                ErrorCode::Rejected,
                "federated key capacity reached, existing keys retained",
            ));
        }
        Ok(previous)
    }

    fn verified_site(&self, grant: &Dispatch, cancel: bool) -> Result<(), ApiError> {
        // Only the server that has verified the authenticator clears it.
        if grant.cancel != cancel
            || grant.route.site != self.cfg.name
            || grant.seal != [0; 32]
            || grant.until <= self.now
        {
            return Err(denied());
        }
        Ok(())
    }

    pub(super) fn dispatch(
        &self,
        who: &Caller,
        spec: &JobSpec,
        grant: &Dispatch,
    ) -> Result<Option<(JobId, u32)>, ApiError> {
        self.verified_site(grant, false)?;
        let required = |feature: &str| {
            spec.res
                .constraint
                .as_ref()
                .is_some_and(|c| requires(c, feature))
        };
        if grant
            .route
            .fabric
            .as_ref()
            .is_some_and(|s| !required(&format!("fabric_{s}")))
            || !grant.route.staged
                && grant
                    .route
                    .dataset
                    .as_ref()
                    .is_some_and(|s| !required(&format!("data_{s}")))
        {
            return Err(invalid("the required federation features are missing"));
        }
        if spec.kind != JobKind::Batch
            || spec.key.is_some()
            || spec.scope.is_some()
            || spec.tied
            || spec.array.is_some()
            || spec.group.is_some()
            || spec.service.is_some()
            || spec.requeue != Some(false)
            || spec.save_and_yield
            || spec.dependency.is_some()
        {
            return Err(invalid(
                "federation requires one independent, non-requeueable batch job",
            ));
        }
        let current = self.check_binding(who, &grant.route)?;
        if current.is_none() && self.cfg.name == grant.route.home {
            return Err(denied());
        }
        match delivery(
            &grant.route.site,
            &self.cfg.name,
            self.now,
            grant.until,
            current.as_ref().is_some_and(|r| r.cancelled),
            current.and_then(|r| r.job),
        ) {
            Admission::Admit => Ok(None),
            Admission::Known(id) => Ok(Some((id, 0))),
            Admission::Refuse => Err(ApiError::new(
                ErrorCode::Rejected,
                "the federated job was cancelled or its permit is no longer valid",
            )),
        }
    }

    fn fence(&mut self, who: &Caller, route: &Route) -> Result<Record, ApiError> {
        let previous = self.check_binding(who, route)?;
        if previous.as_ref().is_none_or(|r| !r.cancelled) {
            self.emit(Event::Routed {
                uid: who.cred.uid,
                route: Box::new(route.clone()),
                cancel: true,
            });
        }
        if let Some(id) = previous.and_then(|r| r.job)
            && self.st.jobs.get(id).is_some_and(|j| j.end.is_none())
        {
            let reply = self.cancel(who, vec![JobSel::job(id)], None, SignalScope::Steps);
            if let Reply::Failed(errors) = reply
                && let Some((_, e)) = errors.into_iter().next()
            {
                return Err(e);
            }
        }
        self.route_at(who, &route.key)?.ok_or_else(denied)
    }

    pub(super) fn federation(&mut self, who: &Caller, action: Action) -> Result<Reply, ApiError> {
        let policy = self.policy()?;
        let owner = actor(who)?;
        if !matches!(action, Action::Show(_) | Action::Queue | Action::Fence(_))
            && policy.home != self.cfg.name
        {
            return Err(denied());
        }
        let dispatch = |route, cancel, until| {
            Reply::Dispatch(Box::new(Dispatch {
                route,
                cancel,
                until,
                seal: [0; 32],
            }))
        };
        let until = self.now + Span::from_secs(300);
        match action {
            Action::Pin(mut route) => {
                owner.clone_into(&mut route.owner);
                if let Some(prior) = self.check_binding(who, &route)? {
                    if prior.cancelled {
                        return Err(denied());
                    }
                } else {
                    self.emit(Event::Routed {
                        uid: who.cred.uid,
                        route: Box::new(route.clone()),
                        cancel: false,
                    });
                }
                Ok(dispatch(route, false, until))
            }
            Action::Show(key) => Ok(Reply::Federation(
                self.route_at(who, &key)?.into_iter().collect(),
            )),
            Action::Queue => {
                let mut rows = Vec::new();
                for record in self.st.federation.user(owner) {
                    if let Some(row) = self.route_at(who, &record.route.key)? {
                        rows.push(row);
                    }
                }
                Ok(Reply::Federation(rows))
            }
            Action::Permit { key, cancel } => {
                let row = self.route_at(who, &key)?.ok_or(ErrorCode::InvalidJobId)?;
                if cancel {
                    self.fence(who, &row.route)?;
                } else if row.cancelled {
                    return Err(denied());
                }
                Ok(dispatch(row.route, cancel, until))
            }
            Action::Fence(grant) => {
                self.verified_site(&grant, true)?;
                let record = self.fence(who, &grant.route)?;
                Ok(Reply::Federation(vec![record]))
            }
        }
    }
}
