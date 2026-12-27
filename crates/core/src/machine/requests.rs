//! What clients ask for.

use std::sync::Arc;

use super::{Caller, Core, Effect, SHORTEST};
use crate::acct::Admin;
use crate::cluster::{NodeAdmin, PartitionState};
use crate::event::Event;
use crate::ids::{ConnId, JobId, PartIdx};
use crate::job::{EndCause, Hold, Job, JobState, Reason};
use crate::msg::{
    ApiError, CtlMsg, ErrorCode, JobChange, JobEvent, JobSel, NodeStatus, NodeTarget, Reply,
    Request, SignalScope,
};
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

/// True if a change says where a job can run.
const fn moves(change: &JobChange) -> bool {
    matches!(change, JobChange::Partitions(_) | JobChange::Reservation(_))
}

impl Core {
    /// True for root, the configured operators of this cluster and users with an
    /// `AdminLevel`.
    pub fn is_operator(&self, who: &Caller) -> bool {
        self.runs_cluster(who) || self.admin_level(who) >= Admin::Operator
    }

    fn may_touch(&self, who: &Caller, job: &Job) -> bool {
        let theirs = job.spec.cred.uid == who.cred.uid
            || self.is_operator(who)
            || self.coordinates(who, job.spec.account.as_deref());
        theirs && Self::is_in_reach(who, job)
    }

    /// Whether a caller may wait for a job. One that has a key is there for all of its user.
    fn may_watch(who: &Caller, job: &Job) -> bool {
        let shared = job.spec.key.is_some() && job.spec.cred.uid == who.cred.uid;
        shared || Self::is_in_reach(who, job)
    }

    pub(super) fn request(&mut self, conn: ConnId, who: &Caller, request: Request) {
        let reply = match request {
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
            Request::Reserve(spec) => match self.reserve(who, &spec) {
                Ok(name) => Reply::Reserved(name),
                Err(e) => Reply::Refused(e),
            },
            Request::Unreserve(name) => done(self.unreserve(who, &name)),
            Request::Account { op, commit } => self.account_request(who, &op, commit),
            Request::OpenScope { path, limits } => done(self.open_scope(who, path, *limits)),
            Request::EndScope(path) => done(self.end_scope_for(who, &path)),
            Request::ResumeScope(path) => done(self.resume_scope(who, &path)),
            Request::Watch(id) => match self.job(id).filter(|j| Self::may_watch(who, j)) {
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

    fn submit_for(&mut self, conn: ConnId, who: &Caller, spec: JobSpec) {
        let (interactive, tied) = (spec.kind.is_interactive(), spec.tied);
        let known = match self.find_by_key(who, &spec) {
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
    fn find_by_key(&self, who: &Caller, spec: &JobSpec) -> Result<Option<(JobId, u32)>, ApiError> {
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
        // Whoever tries again after a timeout must not get what the timeout has cancelled.
        let mut tasks = self.st.array_ids(id).unwrap_or(id.0..id.0 + 1);
        let void = |id: u32| self.st.jobs.get(JobId(id)).is_some_and(|j| j.is_void());
        if tasks.all(void) {
            return Ok(None);
        }
        let what = |s: &JobSpec| (s.script, s.argv.clone(), s.cwd.clone(), s.res.clone());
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
    fn select(&self, sel: &JobSel) -> Vec<JobId> {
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
    fn for_each(
        &mut self,
        who: &Caller,
        sels: Vec<JobSel>,
        mut f: impl FnMut(&mut Self, &Arc<Job>) -> Result<(), ErrorCode>,
    ) -> Reply {
        let mut failed = Vec::new();
        for sel in sels {
            // For an array, one task that cannot be changed is no reason to complain.
            let mut result = Err(ErrorCode::InvalidJobId);
            for id in self.select(&sel) {
                let Some(job) = self.job(id) else {
                    continue;
                };
                let one = if self.may_touch(who, &job) {
                    f(self, &job)
                } else {
                    Err(ErrorCode::AccessDenied)
                };
                if result.is_err() {
                    result = one;
                }
            }
            if let Err(e) = result {
                failed.push((sel, e.into()));
            }
        }
        Reply::Failed(failed)
    }

    fn cancel(
        &mut self,
        who: &Caller,
        jobs: Vec<JobSel>,
        signal: Option<i32>,
        scope: SignalScope,
    ) -> Reply {
        self.for_each(who, jobs, |core, job| {
            if job.end.is_some() {
                return Err(ErrorCode::AlreadyDone);
            }
            let whole_job = matches!(scope, SignalScope::Steps | SignalScope::Full);
            if whole_job && signal.is_none_or(|s| s == SIGKILL) {
                if !job.holds_resources() {
                    core.finish_pending(job, Some(who.cred.uid), Reason::None);
                } else if job.ending.is_none() || Self::requeues(job) {
                    core.end(job, EndCause::Cancelled(who.cred.uid));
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
        })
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
            });
            // It could not have started while it was held.
            if let Some(j) = self.st.jobs.get_mut(job.id) {
                j.eligible = self.now;
            }
            self.refresh(job.id);
        }
        Ok(())
    }

    fn requeue(&mut self, job: &Job, hold: bool, incomplete: bool) -> Result<(), ErrorCode> {
        if job.spec.kind != JobKind::Batch {
            return Err(ErrorCode::BatchOnly);
        }
        if job.end.is_some() {
            if incomplete {
                return Err(ErrorCode::AlreadyDone);
            }
            // An association created later under the same name has a different identity.
            if job.spec.assoc != 0 && self.st.accounts.assoc(job.spec.assoc).is_none() {
                return Err(ErrorCode::InvalidAccount);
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
        self.emit(match (on, job.state) {
            (true, JobState::Running) => Event::Suspended { job: id, at },
            (false, JobState::Suspended) => Event::Resumed { job: id, at },
            _ => return Err(ErrorCode::JobState),
        });
        let run = job.run();
        self.tell_nodes(id, &CtlMsg::Freeze { run, on });
        self.move_end(id);
        Ok(())
    }

    /// Tells the scheduler about a new expected end of a running job.
    pub(super) fn move_end(&mut self, id: JobId) {
        if let Some(job) = self.job(id) {
            let until = self.expected_end(&job);
            self.sched.set_end(id, self.now, until);
        }
    }

    fn update(&mut self, who: &Caller, job: &Job, changes: &[JobChange]) -> Result<(), ErrorCode> {
        if job.end.is_some() {
            return Err(ErrorCode::AlreadyDone);
        }
        let operator = self.is_operator(who);
        let pending = !job.holds_resources();
        let mut changes = changes.to_vec();
        for change in &mut changes {
            if let JobChange::Limit(limit) = change {
                *limit = (*limit).max(SHORTEST);
            }
        }
        for change in &mut changes {
            *change = self.accounted_change(who, job, change)?;
        }
        // Check everything before changing anything.
        for change in &changes {
            let allowed = match change {
                // Owners may only ask for less.
                JobChange::Limit(l) => operator || *l <= job.limit,
                JobChange::Nice(n) => operator || *n >= job.spec.nice,
                JobChange::Priority(_) => operator,
                _ => true,
            };
            if !allowed {
                return Err(ErrorCode::AccessDenied);
            }
            let needs_pending = matches!(
                change,
                JobChange::Begin(_)
                    | JobChange::Dependency(_)
                    | JobChange::Partitions(_)
                    | JobChange::Reservation(_)
                    | JobChange::Account { .. }
                    | JobChange::Qos(_)
            );
            if needs_pending && !pending {
                return Err(ErrorCode::JobState);
            }
            if let JobChange::Dependency(Some(d)) = change {
                self.check_dependency(job.id, d).map_err(|e| e.code)?;
            }
        }
        let mut parts = self.parts_after(who, job, &changes)?;

        if pending {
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
            self.emit(Event::Changed {
                job: job.id,
                change: change.clone(),
                parts: parts.take_if(|_| moves(change)),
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
    ) -> Result<Option<Vec<PartIdx>>, ErrorCode> {
        if !changes.iter().any(moves) {
            return Ok(None);
        }
        let mut spec = JobSpec {
            limit: Some(job.limit),
            ..JobSpec::clone(&job.spec)
        };
        for change in changes {
            match change {
                JobChange::Limit(limit) => spec.limit = Some(*limit),
                JobChange::Partitions(names) => spec.partitions.clone_from(names),
                JobChange::Reservation(name) => spec.res.reservation.clone_from(name),
                _ => {}
            }
        }
        // As if its owner did it, but with no more rights than the caller has.
        let owner = Caller {
            cred: job.spec.cred.clone(),
            name: self.owner_name(who, job),
            ..who.clone()
        };
        let admitted = self.admit(&owner, &spec).map_err(|e| e.code)?;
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
        if state == Some(NodeTarget::Resume)
            && nodes.iter().any(|n| current(self, *n) == NodeAdmin::Up)
        {
            return Err(ErrorCode::NodeTransition.into());
        }
        if matches!(state, Some(NodeTarget::Drain | NodeTarget::Down)) && reason.is_none() {
            return Err(ApiError::new(ErrorCode::NodeState, "a reason is required"));
        }
        for node in nodes {
            let admin = match state {
                Some(NodeTarget::Resume) => {
                    let status = NodeStatus::default();
                    self.emit(Event::NodeSet { node, status });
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
}
