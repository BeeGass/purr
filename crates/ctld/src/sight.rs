//! What a caller may see of jobs. A confined one sees the jobs of its user that are in its
//! scope, and those with a key when it asks for them by id, since it may wait for these. The
//! end of a job's output is for its owner and operators, and only comes with a job that is
//! asked for by id: it is private, and large.

use std::sync::Arc;

use purr_core::job::Job;
use purr_core::machine::Caller;
use purr_core::msg::{JobEvent, Reply};
use purr_core::scope::is_within;
use purr_core::view::{ME, Query};

#[derive(Clone, Debug)]
pub(crate) struct Viewer {
    pub(crate) uid: u32,
    /// They are on a host of another cluster.
    pub(crate) guest: bool,
    operator: bool,
    scope: Option<String>,
}

impl Viewer {
    /// `operator`: the caller has the rights of one, which a confined one never has.
    pub(crate) fn new(caller: &Caller, operator: bool) -> Self {
        Self {
            uid: caller.cred.uid,
            guest: caller.guest,
            operator,
            scope: caller.scope.clone(),
        }
    }

    /// `named`: the question asks for this job by id.
    pub(crate) fn sees(&self, job: &Job, named: bool) -> bool {
        let Some(outer) = &self.scope else {
            return true;
        };
        let path = job.spec.scope.as_deref();
        let inside = path.is_some_and(|path| is_within(path, outer));
        job.spec.cred.uid == self.uid && (inside || named && job.spec.key.is_some())
    }

    /// The job as it goes into an answer about jobs; `named` as for [`Self::sees`].
    pub(crate) fn shown(&self, job: &Arc<Job>, named: bool) -> Arc<Job> {
        if job.tail.is_none() || named && self.owns(job) {
            return Arc::clone(job);
        }
        let mut job = Job::clone(job);
        job.tail = None;
        Arc::new(job)
    }

    /// True if the end of the job's output is for this caller.
    pub(crate) fn owns(&self, job: &Job) -> bool {
        self.operator || job.spec.cred.uid == self.uid
    }
}

/// Takes out of an event what is not for the one who gets it: the end of a job's output is
/// for its owner and operators, and anyone may wait for any job.
pub(crate) fn censor(reply: &mut Reply, caller: &Caller, operator: bool) {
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
        Query::History(f) => &mut f.uids[..],
        Query::News(f) => &mut f.uids[..],
        Query::Scopes(f) => f.uid.as_mut_slice(),
        _ => &mut [],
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
        | Query::Accounts
        | Query::Priorities
        | Query::Report(_)
        | Query::Accounting
        | Query::Explain(_)
        | Query::Script(_)
        | Query::Cluster
        | Query::Config
        | Query::Stats
        | Query::Ping => {}
    }
}

/// The users of a confined caller's question: the caller alone, or nobody if it asks for others.
fn only(uids: &mut Vec<u32>, uid: u32) {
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
