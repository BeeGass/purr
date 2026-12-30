//! What a caller may see of jobs. A confined one sees the jobs of its user that are in its
//! scope. Only a local scope may also ask for that user's keyed jobs by id. The
//! end of a job's output is for its owner and operators, and only comes with a job that is
//! asked for by id: it is private, and large.

use std::sync::Arc;

use purr_core::job::Job;
use purr_core::machine::Caller;
use purr_core::msg::{JobEvent, Reply};
use purr_core::scope::is_within;
use purr_core::view::{ME, Query};

// GUARDRAIL-ALLOW(DA-SECRET-DEBUG): owner=API-AUDIT reason=scoped_token is a bool flag, no secret bytes held
// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal flags (guest, operator, scoped_token, tenant_only)
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Viewer {
    /// Cached frames are specific to the requester's protocol.
    pub(crate) protocol: u32,
    pub(crate) uid: u32,
    /// They are on a host of another cluster.
    pub(crate) guest: bool,
    operator: bool,
    scope: Option<String>,
    scoped_token: bool,
    pub(crate) tenant_only: bool,
    scope_opened: Option<purr_core::time::Time>,
}

impl Viewer {
    /// `operator`: the caller has the rights of one, which a confined one never has.
    pub(crate) fn new(caller: &Caller, operator: bool) -> Self {
        Self {
            uid: caller.cred.uid,
            protocol: purr_core::msg::PROTOCOL,
            guest: caller.guest,
            operator,
            scope: caller.scope.clone(),
            scoped_token: caller.scoped_token,
            tenant_only: false,
            scope_opened: caller.scope_opened,
        }
    }

    /// True if the environment of the job is for this caller: its owner and root alone, as it
    /// holds secrets.
    pub(crate) fn may_rerun(&self, job: &Job) -> bool {
        (self.uid == job.spec.cred.uid || self.uid == 0) && self.sees(job, true)
    }

    /// `named`: the question asks for this job by id.
    pub(crate) fn sees(&self, job: &Job, named: bool) -> bool {
        if !purr_core::tenant::visible(
            self.tenant_only,
            job.spec.tenant.is_some(),
            job.spec.cred.uid,
            self.uid,
        ) {
            return false;
        }
        let Some(outer) = &self.scope else {
            return true;
        };
        let path = job.spec.scope.as_deref();
        let inside = path.is_some_and(|path| is_within(path, outer));
        let shared = !self.scoped_token && named && job.spec.key.is_some();
        job.spec.cred.uid == self.uid
            && self.scope_opened.is_none_or(|opened| job.submit >= opened)
            && (inside || shared)
    }

    /// The job as it goes into an answer about jobs; `named` as for [`Self::sees`].
    pub(crate) fn shown(&self, job: &Arc<Job>, named: bool) -> Arc<Job> {
        if (job.spec.dispatch.is_some() || job.spec.mail.is_some()) && self.uid != job.spec.cred.uid
        {
            let mut job = Job::clone(job);
            let spec = Arc::make_mut(&mut job.spec);
            spec.dispatch = None;
            if spec.mail.take().is_some() {
                spec.submit_line.clear();
            }
            if !named || !self.owns(&job) {
                job.tail = None;
            }
            return Arc::new(job);
        }
        if job.tail.is_none() || named && self.owns(job) {
            return Arc::clone(job);
        }
        let mut job = Job::clone(job);
        job.tail = None;
        Arc::new(job)
    }

    /// True if the caller is not confined to a scope.
    pub(crate) const fn is_unconfined(&self) -> bool {
        self.scope.is_none()
    }

    /// True if the end of the job's output is for this caller.
    pub(crate) fn owns(&self, job: &Job) -> bool {
        self.operator || job.spec.cred.uid == self.uid
    }
}

/// Takes out of an event what is not for the one who gets it: the end of a job's output is
/// for its owner and operators, and anyone may wait for any job.
pub(crate) fn censor(reply: &mut Reply, caller: &Caller, operator: bool) {
    if let Reply::Event(JobEvent::Started(info)) = reply
        && caller.cred.uid != info.spec.cred.uid
        && info.spec.dispatch.is_some()
    {
        Arc::make_mut(&mut Arc::make_mut(info).spec).dispatch = None;
    }
    if let Reply::Event(JobEvent::Finished(job)) = reply
        && caller.cred.uid != job.spec.cred.uid
        && (job.spec.dispatch.is_some() || job.spec.mail.is_some())
    {
        let spec = Arc::make_mut(&mut job.spec);
        spec.dispatch = None;
        if spec.mail.take().is_some() {
            spec.submit_line.clear();
        }
    }
    if let Reply::Event(JobEvent::Finished(job)) = reply
        && job.tail.is_some()
        && !Viewer::new(caller, operator).owns(job)
    {
        job.tail = None;
    }
}

/// A user that no job has: a question narrowed to them finds nothing.
const NOBODY: u32 = u32::MAX;

/// Puts the asker in the place of [`ME`], and narrows a question to what they may see. The
/// scopes of others are for operators, and a confined caller is shown only what is their own and
/// in their scope. Jobs asked for by id are left to the [`Viewer`], which knows which of them they
/// may see from outside of it.
pub(crate) fn restrict(query: &mut Query, caller: &Caller, operator: bool) {
    let uid = caller.cred.uid;
    let uids = match query {
        Query::Jobs(f) => &mut f.uids[..],
        Query::Queue(f) => &mut f.uids[..],
        Query::History(f) => &mut f.uids[..],
        Query::News(f) => &mut f.uids[..],
        Query::Scopes(f) => f.uid.as_mut_slice(),
        Query::Cluster
        | Query::Config
        | Query::Stats
        | Query::Script(_)
        | Query::Ping
        | Query::Explain(_)
        | Query::Accounts
        | Query::Priorities
        | Query::Report(_)
        | Query::Accounting
        | Query::Bundle(_)
        | Query::ExportConfig
        | Query::Crontab(_)
        | Query::Triggers(_)
        | Query::Ecosystem => &mut [],
    };
    for asked in uids.iter_mut().filter(|asked| **asked == ME) {
        *asked = uid;
    }
    let Some(own) = caller.scope.as_deref() else {
        if let Query::Scopes(filter) = query
            && !operator
        {
            filter.uid = Some(uid);
        }
        return;
    };
    match query {
        Query::History(f) => {
            only(&mut f.uids, uid);
            if f.jobs.is_empty() {
                narrowed(&mut f.scope, &mut f.uids, own);
            }
        }
        Query::News(f) => {
            only(&mut f.uids, uid);
            narrowed(&mut f.scope, &mut f.uids, own);
        }
        Query::Scopes(f) => {
            let others = f.uid.is_some_and(|other| other != uid);
            let both = narrow(f.within.as_deref(), own).map(str::to_owned);
            f.uid = Some(if others || both.is_none() {
                NOBODY
            } else {
                uid
            });
            f.within = both;
        }
        // Of jobs, the viewer decides job by job, also about those that use a GPU. The rest
        // says what the machine and the controller do, not anybody's work: a program needs it
        // to ask for what it can get. The accounts are everybody's to look at.
        Query::Jobs(_)
        | Query::Queue(_)
        | Query::Accounts
        | Query::Priorities
        | Query::Report(_)
        | Query::Accounting
        | Query::Explain(_)
        | Query::Script(_)
        | Query::Bundle(_)
        | Query::Cluster
        | Query::Config
        // Administrative export has a separate local-connection check at dispatch.
        | Query::ExportConfig
        | Query::Stats
        | Query::Ping
        | Query::Crontab(_)
        | Query::Triggers(_)
        | Query::Ecosystem => {}
    }
}

/// The users of a confined caller's question: the caller alone, or nobody if it asks for others.
pub(crate) fn only(uids: &mut Vec<u32>, uid: u32) {
    let asked = uids.is_empty() || uids.contains(&uid);
    *uids = vec![if asked { uid } else { NOBODY }];
}

/// Narrows the scope of a question to what is within `own`.
fn narrowed(scope: &mut Option<String>, uids: &mut Vec<u32>, own: &str) {
    match narrow(scope.as_deref(), own).map(str::to_owned) {
        Some(both) => *scope = Some(both),
        None => *uids = vec![NOBODY],
    }
}

/// `asked` narrowed to what is within `own`: the scope that both name. None if they have
/// nothing in common.
pub(crate) fn narrow<'a>(asked: Option<&'a str>, own: &'a str) -> Option<&'a str> {
    match asked {
        None => Some(own),
        Some(asked) if is_within(asked, own) => Some(asked),
        Some(asked) => is_within(own, asked).then_some(own),
    }
}

#[cfg(test)]
mod tests;
