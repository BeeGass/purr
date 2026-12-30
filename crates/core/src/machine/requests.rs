//! What clients ask for.

use std::sync::Arc;

use super::{Caller, Core, Effect, SHORTEST};
use crate::acct::Admin;
use crate::cluster::{NodeAdmin, PartitionState};
use crate::event::Event;
use crate::ids::{ConnId, JobId, PartIdx};
use crate::job::{EndCause, Hold, Job, JobState, Reason, SuspendCause};
use crate::msg::{
    ApiError, CtlMsg, ErrorCode, JobChange, JobEvent, JobSel, NodeStatus, NodeTarget, Reply,
    Request, SignalScope,
};
use crate::outcome;
use crate::spec::{JobKind, JobSpec};
use crate::time::Time;

const SIGKILL: i32 = 9;

/// The answer to a request that either works or does not.
fn done(result: Result<(), ApiError>) -> Reply {
    match result {
        Ok(()) => Reply::Failed(Vec::new()),
        Err(e) => Reply::Refused(e),
    }
}

/// True if a change says where a waiting job can run.
const fn moves(change: &JobChange, pending: bool) -> bool {
    matches!(change, JobChange::Partitions(_) | JobChange::Reservation(_))
        || pending
            && matches!(
                change,
                JobChange::Licenses(_) | JobChange::Specialization(_)
            )
}

impl Core {
    /// True for root, the configured operators of this cluster and users with an
    /// `AdminLevel`.
    #[must_use]
    pub fn is_operator(&self, who: &Caller) -> bool {
        self.runs_cluster(who) || self.admin_level(who) >= Admin::Operator
    }

    /// Whether an update from this caller may reach the job, including its scope.
    #[must_use]
    pub fn may_touch(&self, who: &Caller, job: &Job) -> bool {
        let theirs = job.spec.cred.uid == who.cred.uid
            || self.is_operator(who)
            || self.coordinates(who, job.spec.account.as_deref());
        theirs && self.is_in_reach(who, job)
    }

    /// A user can share keyed jobs between their local scopes. A narrow token cannot.
    fn may_watch(&self, who: &Caller, job: &Job) -> bool {
        let shared =
            !who.scoped_token && job.spec.key.is_some() && job.spec.cred.uid == who.cred.uid;
        shared || self.is_in_reach(who, job)
    }

    pub(super) fn request(&mut self, conn: ConnId, who: &Caller, request: Request) {
        if who.scoped_token
            && !self.cfg.params.node.tenants.is_empty()
            && who
                .scope
                .as_deref()
                .is_none_or(|p| !self.token_scope_allowed(who.cred.uid, p))
        {
            return self.effect(Effect::Reply(
                conn,
                Reply::Refused(ErrorCode::AccessDenied.into()),
            ));
        }
        let reply = match request {
            Request::Group(specs) => self.submit_group(who, specs),
            Request::Service(id, cmd) => self.service(who, id, cmd).unwrap_or_else(Reply::Refused),
            Request::Submit(ref spec) | Request::TestSubmit(ref spec) if spec.group.is_some() => {
                Reply::Refused(ErrorCode::Invalid.into())
            }
            Request::Submit(spec) => return self.submit_for(conn, who, *spec),
            Request::TestSubmit(spec) => match self.test_submit(who, *spec) {
                Ok(reply) => reply,
                Err(e) => Reply::Refused(e),
            },
            Request::Cancel {
                jobs,
                signal,
                scope,
            } => self.cancel(who, jobs, signal, scope),
            Request::Hold { jobs, as_user } => {
                self.for_each(who, jobs, |core, job| core.hold(who, job, as_user))
            }
            Request::Release(jobs) => self.for_each(who, jobs, |core, job| core.release(who, job)),
            Request::Top(jobs) => done(self.top(who, &jobs)),
            Request::Reboot(nodes, order) => done(self.reboot(who, &nodes, order)),
            Request::SetCrontab(upload) => self.set_crontab(who, *upload),
            Request::RemoveCrontab(target) => self.remove_crontab(who, target),
            Request::SetTrigger(input) => self.set_trigger(who, *input),
            Request::ClearTrigger(clear) => self.clear_trigger(who, clear),
            Request::Requeue {
                jobs,
                hold,
                incomplete,
            } => self.for_each(who, jobs, |core, job| core.requeue(job, hold, incomplete)),
            Request::Suspend { jobs, on } => {
                if self.is_operator(who) {
                    self.for_each(who, jobs, |core, job| core.suspend(job, on))
                } else {
                    Reply::Refused(ErrorCode::AccessDenied.into())
                }
            }
            Request::Update { jobs, changes } => {
                self.for_each(who, vec![jobs], |core, job| core.update(who, job, &changes))
            }
            Request::UpdateNode {
                nodes,
                state,
                reason,
            } => done(self.update_node(who, &nodes, state, reason.as_deref())),
            Request::UpdatePartition { name, state } => {
                done(self.update_partition(who, &name, state))
            }
            Request::UpdatePartitionConfig { name, config } => {
                done(self.update_partition_config(who, &name, &config))
            }
            Request::Reserve(spec) => match self.reserve(who, &spec) {
                Ok(name) => Reply::Reserved(name),
                Err(e) => Reply::Refused(e),
            },
            Request::Unreserve(name) => done(self.unreserve(who, &name)),
            Request::Account { op, commit } => self.account_request(who, &op, commit),
            Request::Undo(jobs) => self.undo(who, jobs),
            Request::Federation(action) => {
                self.federation(who, *action).unwrap_or_else(Reply::Refused)
            }
            Request::Work { run, update } => done(self.update_work(who, run, update)),
            Request::Sweep { run, op } => self
                .sweep(who, run, op)
                .map_or_else(Reply::Refused, Reply::Sweep),
            Request::OpenScope { path, limits } => done(self.open_scope(who, path, *limits)),
            Request::EndScope(path) => done(self.end_scope_for(who, &path)),
            Request::ResumeScope(path) => done(self.resume_scope(who, &path)),
            Request::Watch(id) => match self.job(id).filter(|j| self.may_watch(who, j)) {
                Some(job) => {
                    if job.end.is_none() {
                        self.watch(conn, id);
                    }
                    Reply::Event(self.news(&job))
                }
                None => Reply::Refused(ErrorCode::InvalidJobId.into()),
            },
            Request::Reattach(id) => match self.job(id) {
                Some(job) if self.may_touch(who, &job) => {
                    if job.end.is_none() {
                        // Only an interactive job depends on its client; a batch job must
                        // not end because someone who reattached to it goes away.
                        if job.spec.kind.is_interactive() {
                            self.owners.insert(id, conn);
                        }
                        self.watch(conn, id);
                    }
                    Reply::Event(self.news(&job))
                }
                Some(_) => Reply::Refused(ErrorCode::AccessDenied.into()),
                None => Reply::Refused(ErrorCode::InvalidJobId.into()),
            },
            Request::Relinquish { job, exit } => {
                self.for_each(who, vec![JobSel::job(job)], |core, job| {
                    if job.spec.kind != JobKind::Alloc || job.end.is_some() {
                        return Err(ErrorCode::AlreadyDone);
                    }
                    if !job.holds_resources() {
                        core.finish_pending(job, None, Reason::None);
                    } else if job.ending.is_none() {
                        core.end(job, EndCause::Released(exit));
                    }
                    Ok(())
                })
            }
        };
        self.effect(Effect::Reply(conn, reply));
    }

    fn submit_for(&mut self, conn: ConnId, who: &Caller, mut spec: JobSpec) {
        // Compare canonical recipients before any idempotent hit. Retrying a
        // key can never subscribe a new address to an existing job.
        if (spec.key.is_some() || spec.content_key().is_some())
            && let Err(e) = self.resolve_mail(who, &mut spec)
        {
            return self.effect(Effect::Reply(conn, Reply::Refused(e)));
        }
        spec.res
            .bind_gpu_owner(who.cred.uid, !self.cfg.params.node.gpu_pools.is_empty());
        let (interactive, tied) = (spec.kind.is_interactive(), spec.tied);
        let existing = match &spec.dispatch {
            Some(grant) => self.dispatch(who, &spec, grant),
            None => self.find_by_key(who, &spec),
        };
        let known = match existing {
            Ok(known) => known,
            Err(e) => return self.effect(Effect::Reply(conn, Reply::Refused(e))),
        };
        let submitted = match known {
            Some((job, tasks)) => Ok((job, tasks, true)),
            None => self
                .submit(who, spec)
                .map(|(job, tasks)| (job, tasks, false)),
        };
        match submitted {
            Ok((job, tasks, known)) => {
                self.effect(Effect::Reply(conn, Reply::Submitted { job, tasks, known }));
                if interactive {
                    self.owners.insert(job, conn);
                }
                if (interactive || tied) && !known {
                    self.watch(conn, job);
                    self.announce.push(job);
                }
                // Whoever comes later with the same key asks what has become of it, but the
                // job must not end with the earlier client while the later one is there.
                if tied && known && self.st.jobs.get(job).is_some_and(|j| j.end.is_none()) {
                    self.watch(conn, job);
                }
            }
            Err(e) => self.effect(Effect::Reply(conn, Reply::Refused(e))),
        }
    }

    /// The job that was submitted with the same key before, and its number of array tasks.
    fn find_by_key(
        &mut self,
        who: &Caller,
        spec: &JobSpec,
    ) -> Result<Option<(JobId, u32)>, ApiError> {
        if let Some(digest) = spec.content_key() {
            return self.find_content(who, spec, digest);
        }
        let Some(key) = &spec.key else {
            return Ok(None);
        };
        if spec.kind != JobKind::Batch {
            let why = "only batch jobs can have a key";
            return Err(ApiError::new(ErrorCode::BatchOnly, why));
        }
        let uid = who.cred.uid;
        let found = self.st.keys.find(uid, key);
        let Some((id, _)) = found.filter(|(id, at)| self.remembers(*id, *at)) else {
            return Ok(None);
        };
        // Check before comparing requests or returning an id. The retained key alone
        // cannot prove which scope owned a job that has already left memory.
        if who.scoped_token {
            if let Some(scope) = &spec.scope {
                self.may_enter(who, scope)?;
            }
            if !self
                .st
                .jobs
                .get(id)
                .is_some_and(|job| self.is_in_reach(who, job))
            {
                return Err(ErrorCode::AccessDenied.into());
            }
        }
        // Whoever tries again after a timeout must not get what the timeout has cancelled.
        let mut tasks = self.st.array_ids(id).unwrap_or(id.0..id.0 + 1);
        let void = |id: u32| self.st.jobs.get(JobId(id)).is_some_and(|j| j.is_void());
        if tasks.all(void) {
            return Ok(None);
        }
        let what = |s: &JobSpec| {
            (
                s.script,
                s.argv.clone(),
                s.cwd.clone(),
                s.res.clone(),
                s.credit_order(),
                s.mail.clone(),
                s.oci.clone(),
            )
        };
        if self
            .st
            .jobs
            .get(id)
            .is_some_and(|j| what(&j.spec) != what(spec))
        {
            let why =
                format!("job {id} has the key \"{key}\" and another script, directory or request");
            return Err(ApiError::new(ErrorCode::KeyReused, why));
        }
        Ok(Some((id, self.st.arrays.get(&id).map_or(0, |a| a.count))))
    }

    /// True if the key of a job that was submitted at `at` is still good: not only because the job
    /// is remembered, but also its record, which whoever names the key wants to see.
    fn remembers(&self, id: JobId, at: Time) -> bool {
        // It was submitted before it ended, from when on the record is kept.
        let kept = self.cfg.params.keep_history;
        let mut tasks = self.st.array_ids(id).unwrap_or(id.0..id.0 + 1);
        kept.is_none_or(|kept| at + kept > self.now)
            || tasks.any(|id| self.st.jobs.get(JobId(id)).is_some())
    }

    /// Where a job stands, as the event a watcher would have seen last.
    fn news(&self, job: &Arc<Job>) -> JobEvent {
        match &job.alloc {
            _ if job.end.is_some() => JobEvent::Finished(Box::new(Job::clone(job))),
            Some(alloc) if job.holds_resources() => JobEvent::Started(self.run_info(job, alloc)),
            _ => JobEvent::Waiting(job.reason),
        }
    }

    /// Jobs named by a selector that still exist.
    pub(super) fn select(&self, sel: &JobSel) -> Vec<JobId> {
        let Some(ids) = self.st.array_ids(sel.job) else {
            let found = sel.tasks.is_none() && self.st.jobs.get(sel.job).is_some();
            return found.then_some(sel.job).into_iter().collect();
        };
        ids.map(JobId)
            .filter(|id| {
                self.st
                    .jobs
                    .get(*id)
                    .is_some_and(|j| sel.includes(j.array.map(|a| a.task)))
            })
            .collect()
    }

    /// Applies `f` to every selected job and reports the selectors for which nothing worked.
    fn for_each<E: Into<ApiError>>(
        &mut self,
        who: &Caller,
        sels: Vec<JobSel>,
        mut f: impl FnMut(&mut Self, &Arc<Job>) -> Result<(), E>,
    ) -> Reply {
        let mut failed = Vec::new();
        for sel in sels {
            // For an array, one task that cannot be changed is no reason to complain.
            let mut result = Err(ApiError::from(ErrorCode::InvalidJobId));
            for id in self.select(&sel) {
                let Some(job) = self.job(id) else {
                    continue;
                };
                let one = if self.may_touch(who, &job) {
                    f(self, &job).map_err(Into::into)
                } else {
                    Err(ErrorCode::AccessDenied.into())
                };
                if result.is_err() {
                    result = one;
                }
            }
            if let Err(e) = result {
                failed.push((sel, e));
            }
        }
        Reply::Failed(failed)
    }

    pub(super) fn cancel(
        &mut self,
        who: &Caller,
        jobs: Vec<JobSel>,
        signal: Option<i32>,
        scope: SignalScope,
    ) -> Reply {
        let mut cancelled = Vec::new();
        let reply = self.for_each(who, jobs, |core, job| {
            if job.end.is_some() {
                return Err(ErrorCode::AlreadyDone);
            }
            let whole_job = matches!(scope, SignalScope::Steps | SignalScope::Full);
            if whole_job && signal.is_none_or(|s| s == SIGKILL) {
                if !job.holds_resources() {
                    core.finish_pending(job, Some(who.cred.uid), Reason::None);
                    cancelled.push(job.id);
                } else if job.ending.is_none() || core.requeues(job) {
                    core.end(job, EndCause::Cancelled(who.cred.uid));
                    cancelled.push(job.id);
                }
                return Ok(());
            }
            if !job.holds_resources() {
                return Err(ErrorCode::Pending);
            }
            if scope == SignalScope::Batch && job.spec.kind != JobKind::Batch {
                return Err(ErrorCode::BatchOnly);
            }
            let msg = CtlMsg::Signal {
                run: job.run(),
                signal: signal.unwrap_or(SIGKILL),
                scope,
            };
            core.signal_nodes(job.id, &msg);
            Ok(())
        });
        // What `purr undo` without ids brings back.
        if !cancelled.is_empty() {
            self.cancelled.insert(who.cred.uid, cancelled);
        }
        reply
    }

    fn hold(&mut self, who: &Caller, job: &Job, as_user: bool) -> Result<(), ErrorCode> {
        if job.end.is_some() {
            return Err(ErrorCode::AlreadyDone);
        }
        let operator = self.is_operator(who);
        if job.hold == Some(Hold::Admin) && !operator {
            return Err(ErrorCode::AccessDenied);
        }
        // A hold by the owner is the owner's, even if the owner is also an operator.
        let hold = if as_user || !operator || job.spec.cred.uid == who.cred.uid {
            Hold::User
        } else {
            Hold::Admin
        };
        self.emit(Event::Held {
            job: job.id,
            hold: Some(hold),
            at: Some(self.now),
        });
        self.refresh(job.id);
        Ok(())
    }

    fn release(&mut self, who: &Caller, job: &Job) -> Result<(), ErrorCode> {
        if job.end.is_some() {
            return Err(ErrorCode::AlreadyDone);
        }
        if job.hold == Some(Hold::Admin) && !self.is_operator(who) {
            return Err(ErrorCode::AccessDenied);
        }
        if job.hold.is_some() {
            self.emit(Event::Held {
                job: job.id,
                hold: None,
                at: Some(self.now),
            });
            self.refresh(job.id);
        }
        Ok(())
    }

    fn requeue(&mut self, job: &Job, hold: bool, incomplete: bool) -> Result<(), ErrorCode> {
        if job.spec.service.is_some() && (job.end.is_some() || self.parked(job)) {
            return Err(ErrorCode::JobState);
        }
        if job.spec.group.is_some() && job.attempt == 0 && job.alloc.is_none() {
            return Err(ErrorCode::JobState);
        }
        if job.spec.kind != JobKind::Batch {
            return Err(ErrorCode::BatchOnly);
        }
        if job.end.is_some() {
            if incomplete {
                return Err(ErrorCode::AlreadyDone);
            }
            self.may_repeat(job)?;
            self.back_to_queue(job, hold.then_some(Hold::User), Reason::None, 0);
            return Ok(());
        }
        if !job.holds_resources() {
            return Err(ErrorCode::Pending);
        }
        if job.ending.is_some() {
            return Err(ErrorCode::AlreadyDone);
        }
        if !job.spec.requeue.unwrap_or(self.cfg.params.requeue) {
            return Err(ErrorCode::NotRequeueable);
        }
        self.may_repeat(job)?;
        self.end(job, EndCause::Requeue { hold });
        Ok(())
    }

    fn suspend(&mut self, job: &Job, on: bool) -> Result<(), ErrorCode> {
        if job.ending.is_some() || !job.holds_resources() {
            return Err(ErrorCode::NotRunning);
        }
        let (id, at) = (job.id, self.now);
        let event = match (on, job.state) {
            (true, JobState::Running) => Event::Suspended {
                job: id,
                at,
                cause: Some(SuspendCause::Admin),
            },
            (true, JobState::Suspended) => {
                if job.effective_suspend_cause() == Some(SuspendCause::Preempt) {
                    self.emit(Event::SuspendUpdated {
                        job: id,
                        cause: SuspendCause::AdminWhileReleased,
                        at,
                    });
                    return Ok(());
                }
                return Err(ErrorCode::JobState);
            }
            (false, JobState::Suspended) => {
                if matches!(
                    job.effective_suspend_cause(),
                    Some(SuspendCause::Preempt | SuspendCause::AdminWhileReleased)
                ) {
                    let until = self.resumed_expected_end(job);
                    if !self.sched.reclaim_cores_for_resume(id, at, until) {
                        return Err(ErrorCode::JobState);
                    }
                }
                Event::Resumed { job: id, at }
            }
            _ => return Err(ErrorCode::JobState),
        };
        self.forget_progress(job);
        self.forget_clocks(job);
        self.emit(event);
        let run = job.run();
        self.tell_nodes(id, &CtlMsg::Freeze { run, on });
        if !on && let Some(resumed) = self.job(id) {
            self.watch_progress(&resumed);
        }
        self.move_end(id);
        self.reschedule_job_triggers(id);
        Ok(())
    }

    /// Tells the scheduler about a new expected end of a running job.
    pub(super) fn move_end(&mut self, id: JobId) {
        if let Some(job) = self.job(id) {
            let until = self.expected_end(&job);
            self.sched.set_end(id, self.now, until);
        }
    }

    fn update(&mut self, who: &Caller, job: &Job, changes: &[JobChange]) -> Result<(), ApiError> {
        if job.end.is_some() {
            return Err(ErrorCode::AlreadyDone.into());
        }
        // A changed request would no longer describe the execution being shared.
        if job.spec.content_key().is_some() {
            return Err(ErrorCode::JobState.into());
        }
        let operator = self.is_operator(who);
        let pending = !job.holds_resources();
        let mut changes = changes.to_vec();
        let special = changes
            .iter()
            .filter(|c| matches!(c, JobChange::Specialization(_)))
            .count();
        if special > 1 || special == 1 && (job.spec.price().is_some() || job.spec.scope.is_some()) {
            return Err(ApiError::new(
                ErrorCode::Invalid,
                "submit a single core or thread request outside priced and scoped updates",
            ));
        }
        for change in &mut changes {
            if let JobChange::Limit(limit) = change {
                *limit = (*limit).max(SHORTEST);
                if !pending && job.spec.tenant.is_some() && *limit > job.limit {
                    return Err(ApiError::new(
                        ErrorCode::TimeLimit,
                        "an active tenant certificate cannot be extended",
                    ));
                }
                if let Some(tag) = &job.spec.tenant
                    && self
                        .cfg
                        .params
                        .node
                        .tenants
                        .iter()
                        .find(|p| p.name == *tag)
                        .is_none_or(|p| *limit > crate::time::Span::from_secs(i64::from(p.seconds)))
                {
                    return Err(ErrorCode::TimeLimit.into());
                }
                if job.spec.res.time_min().is_some_and(|m| *limit < m) {
                    return Err(ErrorCode::TimeLimit.into());
                }
            }
        }
        for change in &mut changes {
            *change = self.accounted_change(who, job, change)?;
        }
        // What a running job is to hold, if its licences change.
        let mut relicensed = None;
        let mut resize_plan = None;
        // Check everything before changing anything.
        for change in &changes {
            if job.spec.group.is_some()
                && job.attempt == 0
                && pending
                && matches!(
                    change,
                    JobChange::Partitions(_)
                        | JobChange::Specialization(_)
                        | JobChange::Dependency(_)
                        | JobChange::Reservation(_)
                        | JobChange::Name(_)
                )
            {
                return Err(ApiError::new(
                    ErrorCode::Invalid,
                    "resubmit the group to change placement or dependencies",
                ));
            }
            self.credit_change(job, change)?;
            let allowed = match change {
                // Owners may only ask for less.
                JobChange::Limit(l) => operator || *l <= job.limit,
                JobChange::Nice(n) => operator || *n >= job.spec.nice,
                JobChange::Priority(_) => operator,
                JobChange::Name(_)
                | JobChange::Comment(_)
                | JobChange::Begin(_)
                | JobChange::Dependency(_)
                | JobChange::Partitions(_)
                | JobChange::Requeue(_)
                | JobChange::Throttle(_)
                | JobChange::Reservation(_)
                | JobChange::Account { .. }
                | JobChange::Qos(_)
                | JobChange::Licenses(_)
                | JobChange::Switches(_)
                | JobChange::Outcome(_)
                | JobChange::Deadline(_)
                | JobChange::Specialization(_)
                | JobChange::NumNodes { .. } => true,
            };
            if let JobChange::Outcome(entries) = change {
                if entries
                    .iter()
                    .any(|(key, _)| key.starts_with(crate::artifact::PREFIX))
                {
                    return Err(ApiError::new(
                        ErrorCode::Invalid,
                        "artifact outcomes are read-only",
                    ));
                }
                if job
                    .spec
                    .scope
                    .as_deref()
                    .is_some_and(|path| self.needs_outcome(job.spec.cred.uid, path))
                {
                    // Coordination and operator rights to a job do not confer the
                    // right to decide another user's race by writing its metrics.
                    if who.cred.uid != job.spec.cred.uid {
                        return Err(ErrorCode::AccessDenied.into());
                    }
                    if pending || job.ending.is_some() {
                        return Err(ErrorCode::JobState.into());
                    }
                }
                if !outcome::fits(&job.spec.labels, entries) {
                    return Err(ErrorCode::Invalid.into());
                }
            }
            if !allowed {
                return Err(ErrorCode::AccessDenied.into());
            }
            let needs_pending = matches!(
                change,
                JobChange::Begin(_)
                    | JobChange::Specialization(_)
                    | JobChange::Deadline(_)
                    | JobChange::Dependency(_)
                    | JobChange::Partitions(_)
                    | JobChange::Reservation(_)
                    | JobChange::Account { .. }
                    | JobChange::Qos(_)
                    | JobChange::Switches(_)
            );
            if needs_pending && !pending {
                return Err(ErrorCode::JobState.into());
            }
            if let JobChange::NumNodes { min, max } = change {
                if resize_plan.is_some() {
                    return Err(ApiError::new(
                        ErrorCode::Invalid,
                        "specify NumNodes only once per update request",
                    ));
                }
                resize_plan = Some(self.plan_resize(who, job, *min, *max)?);
            }
            if let JobChange::Dependency(Some(d)) = change {
                self.check_dependency(job.id, d)?;
            }
            if let JobChange::Licenses(text) = change
                && !pending
            {
                let reservation = job.spec.res.reservation.as_deref();
                let until = self.expected_end(job);
                let held = self.sched.relicensed(
                    job.id,
                    reservation,
                    text.as_deref(),
                    self.now,
                    until,
                    operator,
                );
                relicensed = Some(held.ok().flatten().ok_or(ErrorCode::License)?);
            }
        }
        if pending
            && job
                .spec
                .deadline
                .is_some_and(|end| self.now > end - job.spec.res.time_min().unwrap_or(job.limit))
        {
            return Err(ErrorCode::AlreadyDone.into());
        }
        if pending {
            let (mut begin, mut deadline, mut limit) =
                (job.spec.begin, job.spec.deadline, job.limit);
            let mut reservation = job.spec.res.reservation.as_deref();
            for change in &changes {
                match change {
                    JobChange::Begin(t) => begin = Some(*t),
                    JobChange::Deadline(t) => deadline = *t,
                    JobChange::Limit(span) => limit = *span,
                    JobChange::Reservation(name) => reservation = name.as_deref(),
                    JobChange::Priority(_)
                    | JobChange::Nice(_)
                    | JobChange::Name(_)
                    | JobChange::Comment(_)
                    | JobChange::Dependency(_)
                    | JobChange::Partitions(_)
                    | JobChange::Requeue(_)
                    | JobChange::Throttle(_)
                    | JobChange::Account { .. }
                    | JobChange::Qos(_)
                    | JobChange::Licenses(_)
                    | JobChange::Switches(_)
                    | JobChange::Outcome(_)
                    | JobChange::Specialization(_)
                    | JobChange::NumNodes { .. } => {}
                }
            }
            self.check_deadline(
                deadline,
                begin,
                reservation,
                job.spec.res.time_min().unwrap_or(limit),
            )?;
        }
        let mut parts = self.parts_after(who, job, &changes, pending)?;

        if pending {
            self.disarm_deadline(job);
            self.forget_dependency(job);
        }
        // A reservation can change the first partition and hence the QOS that counts the job.
        let recounted = parts.is_some()
            || changes
                .iter()
                .any(|c| matches!(c, JobChange::Account { .. } | JobChange::Qos(_)));
        if recounted {
            self.count_job(job, -1);
        }
        for change in &changes {
            if matches!(change, JobChange::NumNodes { .. }) {
                continue;
            }
            self.emit(Event::Changed {
                job: job.id,
                change: change.clone(),
                parts: parts.take_if(|_| moves(change, pending)),
            });
            if let JobChange::Throttle(n) = change {
                let base = job.array.map_or(job.id, |a| a.base);
                let max = if *n == 0 { u32::MAX } else { *n };
                self.sched.set_throttle(base, max);
                // Tasks that have a place but have not started have to do without it, whichever
                // task was named.
                let tasks = self.st.array_ids(base).into_iter().flatten().map(JobId);
                let placed = tasks.filter(|t| self.sched.is_arriving(*t));
                for task in placed.collect::<Vec<_>>() {
                    self.refresh(task);
                }
            }
        }
        if let Some(licenses) = relicensed {
            let until = self.expected_end(job);
            self.sched.hold_licenses(job.id, &licenses, self.now, until);
            self.emit(Event::Relicensed {
                job: job.id,
                licenses,
            });
        }
        if let Some(plan) = resize_plan {
            let was_running = plan.alloc.is_some();
            self.commit_resize(who, plan);
            if was_running {
                return Ok(());
            }
        }
        // Jobs that waited for the old name may not have to any more.
        if changes.iter().any(|c| matches!(c, JobChange::Name(_))) {
            self.wake_dependents(&Arc::new(job.clone()));
        }
        let Some(new) = self.job(job.id) else {
            return Ok(());
        };
        if recounted {
            self.count_job(&new, 1);
        }
        if pending {
            if !new.priority_fixed {
                let since = self.age_from(&new);
                let p = self.priority(&new.spec, &new.parts, new.limit, since);
                if p != new.priority {
                    self.emit(Event::Reprioritized(vec![(new.id, p)]));
                }
            }
            self.index_dependency(&new);
            self.refresh(new.id);
        } else if new.limit != job.limit {
            self.move_end(new.id);
            self.reschedule_job_triggers(new.id);
            let (run, limit) = (new.run(), new.limit);
            self.tell_nodes(new.id, &CtlMsg::Limit { run, limit });
        }
        Ok(())
    }

    /// The partitions a job can run in after changes that say where, if there are any.
    fn parts_after(
        &mut self,
        who: &Caller,
        job: &Job,
        changes: &[JobChange],
        pending: bool,
    ) -> Result<Option<Vec<PartIdx>>, ErrorCode> {
        if !changes.iter().any(|c| moves(c, pending)) {
            return Ok(None);
        }
        let mut spec = JobSpec {
            limit: Some(job.limit),
            ..JobSpec::clone(&job.spec)
        };
        for change in changes {
            match change {
                JobChange::Limit(limit) => spec.limit = Some(*limit),
                JobChange::Begin(t) => spec.begin = Some(*t),
                JobChange::Deadline(t) => spec.deadline = *t,
                JobChange::Specialization(request) => {
                    spec.res.exclusive = true;
                    spec.res.set_extras(|e| e.specialization = Some(*request));
                }
                JobChange::Partitions(names) => spec.partitions.clone_from(names),
                JobChange::Reservation(name) => spec.res.reservation.clone_from(name),
                JobChange::Licenses(text) => spec
                    .res
                    .set_extras(|extras| extras.licenses.clone_from(text)),
                JobChange::Priority(_)
                | JobChange::Nice(_)
                | JobChange::Name(_)
                | JobChange::Comment(_)
                | JobChange::Dependency(_)
                | JobChange::Requeue(_)
                | JobChange::Throttle(_)
                | JobChange::Account { .. }
                | JobChange::Qos(_)
                | JobChange::Switches(_)
                | JobChange::Outcome(_)
                | JobChange::NumNodes { .. } => {}
            }
        }
        // As if its owner did it, but with no more rights than the caller has.
        let owner = Caller {
            cred: job.spec.cred.clone(),
            name: self.owner_name(who, job),
            ..who.clone()
        };
        let admitted = self.admit(&owner, &spec).map_err(|e| e.code)?;
        for &idx in &admitted.parts {
            let part = self.part_config(idx).ok_or(ErrorCode::InvalidPartition)?;
            crate::tenant::selected(
                &self.cfg.params.node.tenants,
                &part.name,
                job.spec.tenant.as_deref(),
            )
            .map_err(|_| ErrorCode::PartitionAccess)?;
        }
        Ok(Some(admitted.parts))
    }

    fn update_node(
        &mut self,
        who: &Caller,
        names: &[String],
        state: Option<NodeTarget>,
        reason: Option<&str>,
    ) -> Result<(), ApiError> {
        if !self.is_operator(who) {
            return Err(ErrorCode::AccessDenied.into());
        }
        let mut nodes = Vec::with_capacity(names.len());
        for name in names {
            let node = self.node_ids.get(name).copied();
            let node = node.filter(|n| self.nodes[n.idx()].is_some());
            nodes.push(node.ok_or_else(|| ApiError::new(ErrorCode::InvalidNodeName, name))?);
        }
        let current = |core: &Self, n: crate::ids::NodeIdx| core.st.nodes[n.idx()].status.admin;
        if nodes.iter().any(|n| {
            self.st.reboots.get(n).is_some_and(|r| {
                r.phase != crate::reboot::Phase::Blocked
                    || !matches!(state, Some(NodeTarget::Resume | NodeTarget::Soak))
            })
        }) {
            return Err(ApiError::new(
                ErrorCode::NodeTransition,
                "cancel the pending reboot first or wait for verification",
            ));
        }
        if state == Some(NodeTarget::Resume)
            && nodes
                .iter()
                .any(|n| !matches!(current(self, *n), NodeAdmin::Drain | NodeAdmin::Down))
        {
            return Err(ErrorCode::NodeTransition.into());
        }
        if state == Some(NodeTarget::Soak) && self.cfg.params.node.soak.is_none() {
            return Err(ApiError::new(
                ErrorCode::NodeTransition,
                "configure Soak in purr.conf first",
            ));
        }
        if (matches!(state, Some(NodeTarget::Drain | NodeTarget::Down)) && reason.is_none())
            || (state == Some(NodeTarget::Quarantine) && reason.is_none_or(|r| r.trim().is_empty()))
        {
            return Err(ApiError::new(ErrorCode::NodeState, "a reason is required"));
        }
        for node in nodes {
            if self.st.reboots.contains_key(&node) {
                self.emit(Event::Reboot(node, None));
            }
            let admin = match state {
                Some(NodeTarget::Soak | NodeTarget::Resume)
                    if self.cfg.params.node.soak.is_some() =>
                {
                    self.enter_soak(node, who.cred.uid);
                    continue;
                }
                Some(NodeTarget::Soak) => return Err(ErrorCode::NodeTransition.into()),
                Some(NodeTarget::Quarantine) => NodeAdmin::Quarantine,
                Some(NodeTarget::Resume) => {
                    self.set_node_status(node, NodeStatus::default());
                    self.update_usable(node);
                    continue;
                }
                Some(NodeTarget::Drain) => NodeAdmin::Drain,
                Some(NodeTarget::Down) => NodeAdmin::Down,
                None => current(self, node),
            };
            if let Some(text) = reason {
                self.take_out(node, admin, text.into(), who.cred.uid, false);
            }
            if admin == NodeAdmin::Down {
                self.fail_node(node, "the node was set down");
            }
        }
        Ok(())
    }

    fn update_partition(
        &mut self,
        who: &Caller,
        name: &str,
        state: PartitionState,
    ) -> Result<(), ApiError> {
        if !self.is_operator(who) {
            return Err(ErrorCode::AccessDenied.into());
        }
        let part = self
            .st
            .part(name)
            .filter(|p| self.part_config(*p).is_some());
        let part = part.ok_or(ErrorCode::InvalidPartition)?;
        self.emit(Event::PartitionSet { part, state });
        if let Some(p) = &mut self.parts[part.idx()] {
            p.state = state;
        }
        self.rebuild();
        Ok(())
    }

    fn update_partition_config(
        &mut self,
        who: &Caller,
        name: &str,
        patch: &crate::cluster::PartitionOverride,
    ) -> Result<(), ApiError> {
        if !self.is_operator(who) {
            return Err(ErrorCode::AccessDenied.into());
        }
        let part = self
            .st
            .part(name)
            .filter(|p| self.part_config(*p).is_some())
            .ok_or(ErrorCode::InvalidPartition)?;
        if patch.is_empty() {
            return Err(ApiError::new(
                ErrorCode::Invalid,
                "no partition changes specified",
            ));
        }
        let Some(current) = self.part_config(part) else {
            return Err(ErrorCode::InvalidPartition.into());
        };
        if let Some(factor) = patch.priority_factor
            && factor > 65_533
        {
            return Err(ApiError::new(
                ErrorCode::Invalid,
                "PriorityJobFactor must be between 0 and 65533",
            ));
        }
        let eff_min = patch.min_nodes.unwrap_or(current.min_nodes);
        let eff_max = patch.max_nodes.unwrap_or(current.max_nodes);
        if let Some(max_nodes) = eff_max
            && (max_nodes == 0 || eff_min > max_nodes)
        {
            return Err(ApiError::new(
                ErrorCode::NodeCount,
                "MinNodes cannot exceed MaxNodes and MaxNodes must be positive",
            ));
        }
        if let Some(nodes) = &patch.nodes
            && !(nodes.len() == 1 && nodes[0].eq_ignore_ascii_case("ALL"))
        {
            for node_name in nodes {
                let known = self
                    .node_ids
                    .get(node_name)
                    .is_some_and(|idx| self.node_config(*idx).is_some());
                if !known {
                    return Err(ApiError::new(ErrorCode::InvalidNodeName, node_name.clone()));
                }
            }
        }
        if patch.default == Some(true) {
            let others: Vec<PartIdx> = self
                .parts
                .iter()
                .enumerate()
                .filter_map(|(idx, p)| {
                    let p = p.as_ref()?;
                    (idx != part.idx() && p.default).then_some(PartIdx(idx as u16))
                })
                .collect();
            for other in others {
                let clear = crate::cluster::PartitionOverride {
                    default: Some(false),
                    ..crate::cluster::PartitionOverride::default()
                };
                self.emit(Event::PartitionConfigUpdated {
                    part: other,
                    override_patch: Box::new(clear),
                });
                if let Some(p) = &mut self.parts[other.idx()] {
                    p.default = false;
                }
            }
        }
        let all_nodes: Vec<String> = self.cfg.nodes.iter().map(|n| n.name.clone()).collect();
        self.emit(Event::PartitionConfigUpdated {
            part,
            override_patch: Box::new(patch.clone()),
        });
        if let Some(p) = &mut self.parts[part.idx()] {
            patch.apply_to(p, &all_nodes);
        }
        self.rebuild();
        self.reprioritize();
        Ok(())
    }
}
