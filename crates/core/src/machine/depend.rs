//! When a pending job may be considered: holds, begin times and dependencies.

use std::sync::Arc;

use super::{Core, Timer};
use crate::ids::JobId;
use crate::job::{Hold, Job, JobState, Reason};
use crate::msg::{ApiError, ErrorCode};
use crate::spec::{DepJob, DepTerm, Dependency, JobKind};
use crate::time::Time;

/// Whether something stands in the way of a job besides resources.
enum Ready {
    Now,
    Wait(Reason),
    Never,
}

/// The job a condition refers to.
const fn target(term: &DepTerm) -> Option<DepJob> {
    match term {
        DepTerm::After(t, _)
        | DepTerm::AfterAny(t)
        | DepTerm::AfterOk(t)
        | DepTerm::AfterNotOk(t)
        | DepTerm::AfterCorr(t) => Some(*t),
        DepTerm::Singleton => None,
    }
}

/// How far a job has come, as far as dependencies care.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Progress {
    /// Pending, running or being cleaned up.
    Open,
    Succeeded,
    Failed,
    /// Over for so long that nothing is known, or never submitted.
    Unknown,
}

impl Core {
    pub(super) fn check_dependency(&self, job: JobId, dep: &Dependency) -> Result<(), ApiError> {
        // The id of an array is the id of its first task, so a later task could be made to
        // wait for an older id that stands for itself.
        let own = self.st.jobs.get(job).and_then(|j| j.array).map(|a| a.base);
        for term in &dep.terms {
            let Some(t) = target(term) else {
                continue;
            };
            if t.job >= job {
                // Depending only on older jobs also rules out circles.
                let why = format!("job {t} does not exist yet");
                return Err(ApiError::new(ErrorCode::Dependency, why));
            }
            if Some(t.job) == own {
                let why = format!("job {job} is part of array {t} and cannot wait for it");
                return Err(ApiError::new(ErrorCode::Dependency, why));
            }
            // Without knowing the result these could never be decided.
            let needs_result = matches!(term, DepTerm::AfterOk(_) | DepTerm::AfterNotOk(_));
            let known = match t.task {
                Some(_) => !self.members(t).is_empty(),
                None => {
                    self.st.array_ids(t.job).is_some() || self.progress(t.job) != Progress::Unknown
                }
            };
            if !known && (needs_result || t.task.is_some()) {
                let why = format!("nothing is known about job {t}");
                return Err(ApiError::new(ErrorCode::Dependency, why));
            }
        }
        Ok(())
    }

    /// Remembers which jobs to look at again when another one changes.
    pub(super) fn index_dependency(&mut self, job: &Job) {
        for term in job.spec.dependency.iter().flat_map(|d| &d.terms) {
            match target(term) {
                Some(t) => {
                    self.dependents.entry(t.job).or_default().insert(job.id);
                }
                None => {
                    self.singletons.insert(job.id);
                }
            }
        }
    }

    pub(super) fn forget_dependency(&mut self, job: &Job) {
        self.singletons.remove(&job.id);
        for t in job.spec.dependency.iter().flat_map(|d| &d.terms) {
            if let Some(t) = target(t)
                && let Some(list) = self.dependents.get_mut(&t.job)
            {
                list.remove(&job.id);
                if list.is_empty() {
                    self.dependents.remove(&t.job);
                }
            }
        }
    }

    fn progress(&self, id: JobId) -> Progress {
        let state = match self.st.jobs.get(id) {
            Some(j) if j.end.is_none() => return Progress::Open,
            Some(j) => Some(j.state),
            None => self.st.outcome(id).map(|o| o.state),
        };
        match state {
            Some(JobState::Completed) => Progress::Succeeded,
            Some(_) => Progress::Failed,
            None => Progress::Unknown,
        }
    }

    /// Ids of the jobs a condition is about: all tasks, if it names an array. None if it names
    /// a task that nothing is known about.
    fn members(&self, t: DepJob) -> std::ops::Range<u32> {
        let id = match t.task {
            None => match self.st.array_ids(t.job) {
                Some(ids) => return ids,
                None => Some(t.job),
            },
            Some(task) => {
                let meta = self.st.arrays.get(&t.job);
                meta.and_then(|m| self.st.array_task(t.job, m, task))
            }
        };
        id.map_or(0..0, |id| id.0..id.0 + 1)
    }

    fn check(&self, job: &Job, term: &DepTerm) -> Ready {
        const WAIT: Ready = Ready::Wait(Reason::Dependency);
        let all = |t: DepJob, good: Progress, bad: Progress| {
            let mut open = false;
            for id in self.members(t) {
                let p = self.progress(JobId(id));
                if p == bad {
                    return Ready::Never;
                }
                // Something unknown is long over and does not hold anyone up.
                open |= p != good && p != Progress::Unknown;
            }
            if open { WAIT } else { Ready::Now }
        };
        match term {
            DepTerm::Singleton => {
                let mut jobs = self.st.jobs.iter();
                let busy = jobs.any(|j| {
                    j.id != job.id
                        && j.end.is_none()
                        && (j.state != JobState::Pending || j.id < job.id)
                        && j.spec.cred.uid == job.spec.cred.uid
                        && j.spec.name == job.spec.name
                });
                if busy { WAIT } else { Ready::Now }
            }
            DepTerm::After(t, delay) => {
                for id in self.members(*t) {
                    let Some(j) = self.st.jobs.get(JobId(id)) else {
                        continue;
                    };
                    // A job cancelled before it started has its end as its start.
                    if j.start.is_none_or(|at| at + *delay > self.now) {
                        return WAIT;
                    }
                }
                Ready::Now
            }
            DepTerm::AfterAny(t) => {
                let open = |id| self.progress(JobId(id)) == Progress::Open;
                if self.members(*t).any(open) {
                    WAIT
                } else {
                    Ready::Now
                }
            }
            DepTerm::AfterOk(t) => all(*t, Progress::Succeeded, Progress::Failed),
            DepTerm::AfterNotOk(t) => all(*t, Progress::Failed, Progress::Succeeded),
            DepTerm::AfterCorr(t) => {
                let twin = match job.array {
                    Some(a) if t.task.is_none() && self.st.arrays.contains_key(&t.job) => DepJob {
                        task: Some(a.task),
                        ..*t
                    },
                    _ => *t,
                };
                all(twin, Progress::Succeeded, Progress::Failed)
            }
        }
    }

    fn readiness(&self, job: &Job) -> Ready {
        match job.hold {
            Some(Hold::User) => return Ready::Wait(Reason::JobHeldUser),
            Some(Hold::Admin) => {
                let too_often = job.launch_failures > self.cfg.params.max_requeue;
                return Ready::Wait(if too_often {
                    Reason::JobRequeuedHeld
                } else {
                    Reason::JobHeldAdmin
                });
            }
            None => {}
        }
        if let Some(dep) = job.spec.dependency.as_ref().filter(|d| !d.terms.is_empty()) {
            let (mut met, mut never) = (0, 0);
            for t in &dep.terms {
                match self.check(job, t) {
                    Ready::Now => met += 1,
                    Ready::Never => never += 1,
                    Ready::Wait(_) => {}
                }
            }
            let all = dep.terms.len();
            let (satisfied, hopeless) = if dep.all {
                (met == all, never > 0)
            } else {
                (met > 0, never == all)
            };
            if hopeless {
                return Ready::Never;
            }
            if !satisfied {
                return Ready::Wait(Reason::Dependency);
            }
        }
        if !self.has_reservation(job.spec.res.reservation.as_deref()) {
            return Ready::Wait(Reason::ReservationDeleted);
        }
        let (uid, scope) = (job.spec.cred.uid, job.spec.scope.as_deref());
        if scope.is_some_and(|path| self.st.scopes.stopped(uid, path).is_some()) {
            return Ready::Wait(Reason::ScopeStopped);
        }
        if job.spec.begin.is_some_and(|t| t > self.now) {
            return Ready::Wait(Reason::BeginTime);
        }
        Ready::Now
    }

    /// Puts a pending job into the scheduler's queue if nothing but resources stands in its
    /// way, and takes it out otherwise.
    pub(super) fn refresh(&mut self, id: JobId) {
        let Some(job) = self.job(id) else {
            return;
        };
        if job.state != JobState::Pending {
            return;
        }
        let was_queued = self.sched.dequeue(id);
        match self.readiness(&job) {
            Ready::Now => {
                // It could not have started until now if something else was in its way.
                let waited = matches!(
                    job.reason,
                    Reason::Dependency
                        | Reason::DependencyNeverSatisfied
                        | Reason::BeginTime
                        | Reason::ScopeStopped
                        | Reason::ReservationDeleted
                );
                if waited
                    && !was_queued
                    && let Some(j) = self.st.jobs.get_mut(id)
                {
                    j.eligible = self.now;
                }
                if !job.reason.is_for_nodes() {
                    self.set_reason(id, Reason::None);
                }
                let throttle = self.throttle(&job);
                let profiles = self.profiles(&job.spec, &job.parts);
                let (st, ids) = (&self.st, &self.node_ids);
                self.sched.enqueue_as(
                    id,
                    job.priority,
                    &job.parts,
                    &profiles,
                    &job.spec.res,
                    job.limit,
                    job.spec.kind == JobKind::Run,
                    throttle,
                    &|n| st.gres(n),
                    &|n| ids.get(n).copied(),
                );
            }
            Ready::Wait(reason) => {
                self.set_reason(id, reason);
                let until = match reason {
                    Reason::BeginTime => job.spec.begin,
                    Reason::Dependency => self.after_time(&job),
                    _ => None,
                };
                if let Some(at) = until {
                    self.timer(at, Timer::Eligible(id));
                }
            }
            Ready::Never => {
                let kill = job.spec.kill_on_invalid_dep;
                if kill.unwrap_or(self.cfg.params.kill_invalid_dep) {
                    self.finish_pending(&job, None, Reason::DependencyNeverSatisfied);
                } else {
                    self.set_reason(id, Reason::DependencyNeverSatisfied);
                }
            }
        }
    }

    /// `after:job+minutes` is met by time passing. Returns when to look again.
    fn after_time(&self, job: &Job) -> Option<Time> {
        let mut next: Option<Time> = None;
        for term in job.spec.dependency.iter().flat_map(|d| &d.terms) {
            if let DepTerm::After(t, delay) = term {
                for id in self.members(*t) {
                    let start = self.st.jobs.get(JobId(id)).and_then(|j| j.start);
                    if let Some(at) = start.map(|s| s + *delay).filter(|at| *at > self.now) {
                        next = Some(next.map_or(at, |n| n.min(at)));
                    }
                }
            }
        }
        next
    }

    /// Looks again at the jobs that wait for this one.
    pub(super) fn wake_dependents(&mut self, job: &Arc<Job>) {
        // Looking again may cancel a job, which comes back here. The first call works through
        // them all: a chain of dependencies can be as long as the job table, which is too
        // long for the stack.
        self.changed_jobs.push(Arc::clone(job));
        if self.changed_jobs.len() > 1 {
            return;
        }
        let mut next = 0;
        while let Some(job) = self.changed_jobs.get(next).map(Arc::clone) {
            self.wake(&job);
            next += 1;
        }
        self.changed_jobs.clear();
    }

    fn wake(&mut self, job: &Job) {
        let mut wake = self.dependents.get(&job.id).cloned().unwrap_or_default();
        if let Some(a) = job.array {
            wake.extend(self.dependents.get(&a.base).into_iter().flatten());
        }
        wake.extend(self.singletons.iter().filter(|id| {
            self.st.jobs.get(**id).is_some_and(|j| {
                j.spec.cred.uid == job.spec.cred.uid && j.spec.name == job.spec.name
            })
        }));
        for id in wake {
            // Conditions of a job that is already queued stay met.
            if !self.sched.is_queued(id) {
                self.refresh(id);
            }
        }
    }
}
