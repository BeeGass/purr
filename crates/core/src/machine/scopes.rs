//! What scopes allow, and when they end. See `docs/design/agent-mode.md`.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use super::{Caller, Core, Timer};
use crate::cluster::{NodeConfig, PartitionConfig};
use crate::event::Event;
use crate::ids::{ConnId, JobId, NodeIdx};
use crate::job::{EndCause, Job, JobState, Reason};
use crate::msg::{ApiError, ErrorCode, JobEvent, Remedy};
use crate::outcome;
use crate::sched::Change;
use crate::scope::{self, Cost, End, Limits, ScopeView, is_within, outwards};
use crate::spec::{JobSpec, Per, Resources};
use crate::time::{Span, Time};
use crate::view::ScopeFilter;

/// A scope without a lease ends when it has been empty and quiet for this long.
const QUIET: Span = Span::from_mins(24 * 60);

/// The shortest lease.
const SHORTEST: Span = Span::from_secs(1);

/// What the rate of a scope is counted over.
const MINUTE: Span = Span::from_mins(1);

/// How many scopes a user can have, including those that were over a short while ago.
const MOST: usize = 10_000;

/// A user and the path of a scope of theirs.
type Key = (u32, String);

/// What is known about scopes that nobody has to remember: who is there, and what has happened
/// within the last minute.
#[derive(Clone, Debug, Default)]
pub(super) struct Presence {
    /// The scopes that each connection keeps alive: the user, and the one that it is in with those
    /// around it.
    here: HashMap<ConnId, (u32, Vec<String>)>,
    /// When somebody was last in a scope or below it. Where there is no lease, the end of a job
    /// counts as well.
    seen: HashMap<Key, Time>,
    /// Submissions to scopes with a rate.
    pub(super) recent: HashMap<Key, VecDeque<Time>>,
    /// The jobs of each scope that are not over, without those of scopes below it: whether they
    /// have started, and what they may take at most.
    jobs: BTreeMap<Key, BTreeMap<JobId, (bool, Cost)>>,
    /// When the scopes will be looked at next.
    due: Option<Time>,
}

impl Presence {
    /// The jobs of a scope and all below it that are not over.
    fn jobs(&self, uid: u32, path: &str) -> impl Iterator<Item = (JobId, bool, Cost)> + '_ {
        let own = self.jobs.get(&(uid, path.to_owned()));
        // '0' comes right after '/'.
        let below = (uid, format!("{path}/"))..(uid, format!("{path}0"));
        let below = self.jobs.range(below).map(|(_, jobs)| jobs);
        let all = own.into_iter().chain(below).flatten();
        all.map(|(id, (runs, most))| (*id, *runs, *most))
    }

    fn ids(&self, uid: u32, path: &str) -> Vec<JobId> {
        self.jobs(uid, path).map(|j| j.0).collect()
    }

    /// Jobs of a scope that wait, those that have started, and what all of them may take at most.
    fn load(&self, uid: u32, path: &str, except: Option<JobId>) -> (u32, u32, Cost) {
        let none = (0, 0, Cost::default());
        self.jobs(uid, path)
            .filter(|(id, ..)| Some(*id) != except)
            .fold(none, |(pending, running, all), (_, runs, most)| {
                let (runs, all) = (u32::from(runs), all.plus(most));
                (pending + 1 - runs, running + runs, all)
            })
    }

    /// Scopes in which somebody is.
    fn attended(&self) -> HashSet<(u32, &str)> {
        let here = self.here.values();
        here.flat_map(|(uid, paths)| paths.iter().map(|p| (*uid, p.as_str())))
            .collect()
    }
}

/// How much a job holds: millionths of a GPU, and hardware threads.
#[derive(Clone, Copy, Debug, Default)]
struct Rate {
    gpu: u64,
    cpus: u64,
}

/// One GPU.
const WHOLE: u64 = 1_000_000;

/// What has to be known about all nodes to tell what a request takes.
#[derive(Clone, Debug, Default)]
pub(super) struct Yardstick {
    /// How much of a GPU one unit of a resource is. If cards are divided into different numbers of
    /// shares, a share counts as one of the largest. What is not in here is something else.
    parts: HashMap<String, u64>,
    /// The hardware threads of the largest node.
    largest: u32,
}

impl Yardstick {
    pub(super) fn of<'a>(nodes: impl Iterator<Item = &'a NodeConfig>) -> Self {
        let mut all = Self::default();
        all.parts.insert("gpu".into(), WHOLE);
        for node in nodes {
            all.largest = all.largest.max(node.cpus());
            for device in node.devices.iter().filter(|d| d.kind == "gpu") {
                if let Some(share) = &device.shared_as {
                    let part = all.parts.entry(share.clone()).or_default();
                    *part = (*part).max(WHOLE / u64::from(device.units.max(1)));
                }
            }
        }
        all
    }
}

impl Rate {
    fn over(self, time: Span) -> Cost {
        let of = |amount: u64, whole: u64| {
            let ms = i128::from(time.0.max(0)) * i128::from(amount) / i128::from(whole);
            Span(i64::try_from(ms).unwrap_or(i64::MAX))
        };
        Cost {
            gpu: of(self.gpu, WHOLE),
            cpu: of(self.cpus, 1),
        }
    }
}

/// What is left of a budget; less than nothing if it is overdrawn.
fn rest(budget: Option<Span>, spent: Span, promised: Span) -> Option<Span> {
    budget.map(|b| {
        if promised.is_unlimited() {
            Span(0)
        } else {
            Span(b.0.saturating_sub(spent.0).saturating_sub(promised.0))
        }
    })
}

impl Core {
    // --- who may do what ------------------------------------------------------------

    /// True if a job is not hidden from a caller, because the caller is not in a scope, or the job
    /// is in there too.
    pub(super) fn is_in_reach(&self, who: &Caller, job: &Job) -> bool {
        if !crate::tenant::visible(
            self.cfg.params.node.require_tenant && !self.is_operator(who),
            job.spec.tenant.is_some(),
            job.spec.cred.uid,
            who.cred.uid,
        ) {
            return false;
        }
        if who.scoped_token
            && !self.cfg.params.node.tenants.is_empty()
            && (who.scope.is_none() || job.spec.tenant.is_none())
        {
            return false;
        }
        who.scope.as_deref().is_none_or(|outer| {
            let path = job.spec.scope.as_deref();
            // Somebody else's scope of the same name is another one.
            job.spec.cred.uid == who.cred.uid
                && who.scope_opened.is_none_or(|opened| job.submit >= opened)
                && path.is_some_and(|path| is_within(path, outer))
        })
    }

    /// The path of a scope that a caller names, if it may go there.
    fn reach(who: &Caller, path: &str) -> Result<(), ApiError> {
        scope::check(path).map_err(|why| ApiError::new(ErrorCode::Invalid, why))?;
        match &who.scope {
            Some(outer) if !is_within(path, outer) => {
                let why = format!("this connection is confined to scope {outer}");
                Err(ApiError::new(ErrorCode::AccessDenied, why))
            }
            _ => Ok(()), // exhaustive-ok: Option match with guard
        }
    }

    /// Checks that a scope exists and is not over.
    fn is_open(&self, uid: u32, path: &str) -> Result<(), ApiError> {
        if let Some((path, why, _)) = self.st.scopes.ended(uid, path) {
            let why = match why {
                End::Stopped(_) => "somebody ended it".into(),
                End::LeaseExpired => "nobody was there for longer than its lease".into(),
                End::Won(job) => format!("job {job} was the first to meet the winning rule"),
                End::Unused => "nothing had happened there for a day".into(),
            };
            let why = format!("scope {path} is over: {why}");
            return Err(ApiError::new(ErrorCode::ScopeEnded, why));
        }
        match self.st.scopes.get(uid, path) {
            Some(_) => Ok(()),
            None => Err(ApiError::new(ErrorCode::ScopeUnknown, path)),
        }
    }

    /// Checks whether a connection can enter a scope.
    ///
    /// # Errors
    /// If there is no such scope, if it is over, or if the caller is confined to another one.
    pub fn may_enter(&self, who: &Caller, path: &str) -> Result<(), ApiError> {
        Self::reach(who, path)?;
        self.is_open(who.cred.uid, path)
    }

    // --- requests -------------------------------------------------------------------

    pub(super) fn open_scope(
        &mut self,
        who: &Caller,
        path: String,
        mut limits: Limits,
    ) -> Result<(), ApiError> {
        Self::reach(who, &path)?;
        // Or whoever has used up a scope could end it and begin anew without its limits.
        if who.scope.as_ref() == Some(&path) {
            let why = "a scope can only be opened from outside of it";
            return Err(ApiError::new(ErrorCode::AccessDenied, why));
        }
        let uid = who.cred.uid;
        let around = path.rsplit_once('/').map(|(outer, _)| outer);
        if let Some(outer) = around {
            self.is_open(uid, outer)?;
        }
        limits
            .race
            .check()
            .map_err(|why| ApiError::new(ErrorCode::Invalid, why))?;
        if let Some(existing) = self.st.scopes.get(uid, &path) {
            self.is_open(uid, &path)?;
            // An idempotent retry cannot silently join a pass-only race when
            // the caller asked for a threshold, or change an existing rule.
            let old = &existing.limits.race;
            if (old.conditional() || limits.race.conditional()) && old != &limits.race {
                return Err(ApiError::new(
                    ErrorCode::Invalid,
                    "the scope has a different winning rule",
                ));
            }
            return Ok(());
        }
        if self.st.scopes.count(uid) >= MOST {
            let why = format!("a user can have {MOST} scopes");
            return Err(ApiError::new(ErrorCode::Invalid, why));
        }
        if let Some(name) = (limits.partitions.iter()).find(|p| self.st.part(p).is_none()) {
            return Err(ApiError::new(ErrorCode::InvalidPartition, name));
        }
        for budget in [&mut limits.gpu, &mut limits.cpu] {
            *budget = budget.map(|b| b.max(Span(0)));
        }
        limits.lease = limits.lease.map(|l| l.max(SHORTEST));
        limits.rate = limits.rate.map(|n| n.max(1));
        limits.failures = limits.failures.map(|n| n.max(1));
        let lease = limits.lease;
        self.emit(Event::ScopeOpened {
            uid,
            path,
            limits: Box::new(limits),
            at: self.now,
        });
        self.look_after_scopes(self.now + lease.unwrap_or(QUIET));
        Ok(())
    }

    pub(super) fn end_scope_for(&mut self, who: &Caller, path: &str) -> Result<(), ApiError> {
        self.may_enter(who, path)?;
        let uid = who.cred.uid;
        self.end_scope(uid, path, End::Stopped(uid));
        Ok(())
    }

    pub(super) fn resume_scope(&mut self, who: &Caller, path: &str) -> Result<(), ApiError> {
        self.may_enter(who, path)?;
        // Whoever cannot stop failing does not get to decide that this is fine.
        if who.scope.as_deref() == Some(path) {
            let why = "a scope can only be resumed from outside of it";
            return Err(ApiError::new(ErrorCode::AccessDenied, why));
        }
        let uid = who.cred.uid;
        let path = path.to_owned();
        self.emit(Event::ScopeResumed {
            uid,
            path: path.clone(),
        });
        self.refresh_scope(uid, &path);
        Ok(())
    }

    /// Notes that a connection is in a scope, for as long as it is open.
    pub(super) fn enter(&mut self, conn: ConnId, uid: u32, path: String, job: Option<JobId>) {
        self.leave(conn);
        let job = job.and_then(|id| self.st.jobs.get(id));
        let own = job.filter(|j| j.spec.cred.uid == uid);
        let own = own.and_then(|j| j.spec.scope.as_deref());
        let others = outwards(&path).filter(|p| own.is_none_or(|own| !is_within(own, p)));
        let others = others.map(str::to_owned).collect();
        self.presence.here.insert(conn, (uid, others));
    }

    /// Notes that a connection is gone.
    pub(super) fn leave(&mut self, conn: ConnId) {
        let (uid, paths) = self.presence.here.remove(&conn).unwrap_or_default();
        for path in paths {
            if let Some(scope) = self.st.scopes.get(uid, &path) {
                let most = scope.limits.lease.unwrap_or(QUIET);
                self.presence.seen.insert((uid, path), self.now);
                self.look_after_scopes(self.now + most);
            }
        }
    }

    // --- submissions ----------------------------------------------------------------

    /// On an opted-in cluster a scoped credential must belong to a branch
    /// restricted to protected partitions, including inherited restrictions.
    /// Ending the branch must not stop any ordinary work left by an earlier policy.
    #[must_use]
    pub fn token_scope_allowed(&self, uid: u32, path: &str) -> bool {
        let tenants = &self.cfg.params.node.tenants;
        if tenants.is_empty() {
            return true;
        }
        let mut protected = false;
        for part in &self.cfg.partitions {
            if self.may_use_from(uid, Some(path), part).is_ok() {
                if !tenants.iter().any(|t| t.partition == part.name) {
                    return false;
                }
                protected = true;
            }
        }
        protected
            && self.presence.jobs(uid, path).all(|(id, _, _)| {
                self.st
                    .jobs
                    .get(id)
                    .is_some_and(|j| j.spec.tenant.is_some())
            })
    }

    /// Checks that jobs of a scope, or of none, can use a partition.
    pub(super) fn may_use_from(
        &self,
        uid: u32,
        path: Option<&str>,
        part: &PartitionConfig,
    ) -> Result<(), ApiError> {
        let Some(path) = path else {
            if part.require_scope {
                return Err(ApiError::new(ErrorCode::ScopeRequired, &*part.name));
            }
            return Ok(());
        };
        for path in outwards(path) {
            let scope = self.st.scopes.get(uid, path);
            let only = scope.map_or(&[][..], |s| &s.limits.partitions);
            if !only.is_empty() && !only.contains(&part.name) {
                let why = format!("jobs of scope {path} cannot use partition {}", part.name);
                return Err(ApiError::new(ErrorCode::PartitionAccess, why));
            }
        }
        Ok(())
    }

    /// Only direct members of this user's race can report a winning outcome.
    pub(super) fn needs_outcome(&self, uid: u32, path: &str) -> bool {
        self.st
            .scopes
            .get(uid, path)
            .is_some_and(|s| s.limits.race.conditional())
    }

    /// Checks that `count` more jobs like this fit into the scope they are for.
    pub(super) fn admit_to_scope(
        &self,
        who: &Caller,
        spec: &JobSpec,
        limit: Span,
        count: usize,
    ) -> Result<(), ApiError> {
        // The client may have crossed a wait, a filter or an asynchronous
        // policy hook since inspecting this race. Compare in the same
        // controller turn as admission, before consuming rate or job quota.
        if let Some(join) = &spec.race_join {
            self.may_enter(who, &join.path)?;
            if spec.scope.as_ref() != Some(&join.path)
                || join.rule == crate::scope::Race::None
                || !self
                    .st
                    .scopes
                    .get(who.cred.uid, &join.path)
                    .is_some_and(|s| s.opened == join.opened && s.limits.race == join.rule)
            {
                return Err(ApiError::new(
                    ErrorCode::Invalid,
                    "race scope or winning rule changed before admission",
                ));
            }
        }
        let Some(path) = &spec.scope else {
            return Ok(());
        };
        self.may_enter(who, path)?;
        let uid = who.cred.uid;
        if self.needs_outcome(uid, path) && outcome::of(&spec.labels).next().is_some() {
            return Err(ApiError::new(
                ErrorCode::Invalid,
                "a race outcome must be reported by a running job",
            ));
        }
        self.may_start(uid, path)?;
        for path in outwards(path) {
            let Some(scope) = self.st.scopes.get(uid, path) else {
                continue;
            };
            if let Some(most) = scope.limits.rate {
                let recent = self.presence.recent.get(&(uid, path.to_owned()));
                let recent = recent.into_iter().flatten().copied();
                let recent: Vec<Time> = recent.filter(|at| *at + MINUTE > self.now).collect();
                if recent.len() >= most as usize {
                    let why = format!("scope {path} may submit {most} times a minute");
                    let later = Remedy::Later(recent[0] + MINUTE - self.now);
                    return Err(ApiError::new(ErrorCode::Rate, why).or(later));
                }
            }
            if let Some(most) = scope.limits.jobs {
                let here = self.presence.jobs(uid, path).count();
                if here + count > most as usize {
                    let why = format!(
                        "scope {path} has {here} jobs that are not over, and may have {most}"
                    );
                    return Err(ApiError::new(ErrorCode::ScopeJobs, why));
                }
            }
        }
        self.can_afford(uid, path, spec, limit, count as u64, None)
    }

    /// Checks that a scope has not been stopped after too many failures.
    fn may_start(&self, uid: u32, path: &str) -> Result<(), ApiError> {
        if let Some((path, scope)) = self.st.scopes.stopped(uid, path) {
            let mut why = format!("nothing starts in scope {path} until somebody resumes it");
            if let Some(f) = &scope.last_failure {
                let (count, state, exit) = (scope.in_a_row, f.state.name(), f.exit);
                why = format!(
                    "{why}: {count} jobs in a row ended as {state} with exit code {}:{}, \
                     the last one was job {}",
                    exit.code, exit.signal, f.job
                );
            }
            return Err(ApiError::new(ErrorCode::ScopeStopped, why));
        }
        Ok(())
    }

    /// Checks that `count` jobs like this fit into the budgets of a scope and all around it.
    fn can_afford(
        &self,
        uid: u32,
        path: &str,
        spec: &JobSpec,
        limit: Span,
        count: u64,
        replacing: Option<JobId>,
    ) -> Result<(), ApiError> {
        let one = self.rate_of_request(&spec.res);
        let unpriced = self.has_unpriced_gpu_shares(&spec.res);
        let all = Rate {
            gpu: one.gpu.saturating_mul(count),
            cpus: one.cpus.saturating_mul(count),
        };
        let wanted = all.over(limit);
        for path in outwards(path) {
            let Some(scope) = self.st.scopes.get(uid, path) else {
                continue;
            };
            let (most, spent) = (&scope.limits, scope.spent);
            if most.gpu.is_none() && most.cpu.is_none() {
                continue;
            }
            if most.gpu.is_some() && unpriced {
                return Err(ApiError::new(
                    ErrorCode::Gres,
                    "no positive GPU share rate is configured for this request",
                ));
            }
            let (_, _, promised) = self.presence.load(uid, path, replacing);
            for (what, left, wanted, held, whole) in [
                (
                    "GPU",
                    rest(most.gpu, spent.gpu, promised.gpu),
                    wanted.gpu,
                    all.gpu,
                    WHOLE,
                ),
                (
                    "CPU",
                    rest(most.cpu, spent.cpu, promised.cpu),
                    wanted.cpu,
                    all.cpus,
                    1,
                ),
            ] {
                // What a job does not use may be overdrawn.
                let Some(left) = left.filter(|left| wanted > *left && wanted > Span(0)) else {
                    continue;
                };
                let left = left.0.max(0);
                let why = format!(
                    "scope {path} has {} {what} seconds left, and this could take {}",
                    left / 1000,
                    wanted.0 / 1000
                );
                let error = ApiError::new(ErrorCode::Budget, why);
                // With less time each, they would fit.
                let shorter = i128::from(left) * i128::from(whole) / i128::from(held);
                let shorter = Span::from_secs((shorter / 1000) as i64);
                if shorter < SHORTEST {
                    return Err(error);
                }
                return Err(error.or(Remedy::Change(Change::Limit(shorter))));
            }
        }
        Ok(())
    }

    /// Checks whether somebody can have a job run once more.
    pub(super) fn may_repeat(&mut self, job: &Job) -> Result<(), ErrorCode> {
        self.can_fund_retry(job)?;
        // An explicit retry of a cached failure is a new submission with fresh inputs.
        if job.spec.dispatch.is_some()
            || job.spec.content_key().is_some()
            || job.attempt == u32::MAX
        {
            return Err(ErrorCode::NotRequeueable);
        }
        // Undo, restoration of a dependent and explicit requeue must all pass the same
        // admission rules. A recreated association with the same name has a new id.
        if job.spec.assoc != 0 && self.st.accounts.assoc(job.spec.assoc).is_none() {
            return Err(ErrorCode::InvalidAccount);
        }
        if job.end.is_some() {
            self.check_submit(&job.spec, &job.parts, job.uncut.unwrap_or(job.limit), 1)
                .map_err(|e| e.code)?;
        }
        let uid = job.spec.cred.uid;
        let Some(path) = &job.spec.scope else {
            return Ok(());
        };
        // A name that is used again names another scope, which this job was never in.
        let later = |p: &str| {
            self.st
                .scopes
                .get(uid, p)
                .is_some_and(|s| s.opened > job.submit)
        };
        if outwards(path).any(later) {
            return Err(ErrorCode::ScopeEnded);
        }
        // A job that is over becomes one more of those that are not.
        let room = |path: &str| {
            let most = self.st.scopes.get(uid, path).and_then(|s| s.limits.jobs);
            most.is_none_or(|most| self.presence.jobs(uid, path).count() < most as usize)
        };
        if job.end.is_some() && !outwards(path).all(room) {
            return Err(ErrorCode::ScopeJobs);
        }
        // What the run before took has been paid for, or is still promised.
        self.is_open(uid, path)
            .and_then(|()| self.may_start(uid, path))
            .and_then(|()| {
                // Whatever a reservation left of this run, the next one has all of its limit.
                let limit = job.uncut.unwrap_or(job.limit);
                // At the end of a run the old attempt has just been charged. The
                // next one replaces the same job's reservation in the scope.
                let replacing = (job.end.is_none() && !job.holds_resources()).then_some(job.id);
                self.can_afford(uid, path, &job.spec, limit, 1, replacing)
            })
            .map_err(|e| e.code)
    }

    /// What a request takes at most, and what is left of the budgets around it.
    pub(super) fn quote(
        &self,
        uid: u32,
        spec: &JobSpec,
        limit: Span,
    ) -> (Cost, (Option<Span>, Option<Span>)) {
        let cost = self.rate_of_request(&spec.res).over(limit);
        let around = spec.scope.iter().flat_map(|p| outwards(p));
        let rests = around.filter_map(|path| {
            let scope = self.st.scopes.get(uid, path)?;
            let (_, _, promised) = self.presence.load(uid, path, None);
            Some((
                rest(scope.limits.gpu, scope.spent.gpu, promised.gpu),
                rest(scope.limits.cpu, scope.spent.cpu, promised.cpu),
            ))
        });
        let least = |a: Option<Span>, b: Option<Span>| a.into_iter().chain(b).min();
        let left = rests.fold((None, None), |(gpu, cpu), (g, c)| {
            (least(gpu, g), least(cpu, c))
        });
        (cost, left)
    }

    /// Notes a submission that was accepted.
    pub(super) fn count_submission(&mut self, uid: u32, path: &str) {
        for path in outwards(path) {
            let scope = self.st.scopes.get(uid, path);
            if scope.is_some_and(|s| s.limits.rate.is_some()) {
                let key = (uid, path.to_owned());
                let recent = self.presence.recent.entry(key).or_default();
                while recent.pop_front_if(|at| *at + MINUTE <= self.now).is_some() {}
                recent.push_back(self.now);
            }
        }
    }

    // --- what jobs cost -------------------------------------------------------------

    pub(super) fn credit_units(&self, res: &Resources) -> (u64, u64) {
        let rate = self.rate_of_request(res);
        (rate.cpus, rate.gpu)
    }

    fn has_unpriced_gpu_shares(&self, res: &Resources) -> bool {
        res.gres.iter().any(|g| {
            g.count > 0
                && matches!(g.kind.as_str(), "shard" | "mps")
                && self
                    .yardstick
                    .parts
                    .get(&g.kind)
                    .is_none_or(|&rate| rate == 0)
        })
    }

    fn rate_of_request(&self, res: &Resources) -> Rate {
        let nodes = u64::from(res.min_nodes.max(1));
        let tasks = match (res.ntasks, res.ntasks_per_node) {
            (Some(n), _) => u64::from(n.max(1)),
            (None, Some(per)) => u64::from(per.max(1)).saturating_mul(nodes),
            (None, None) => nodes,
        };
        let tasks = tasks.max(nodes);
        let mut cpus = tasks.saturating_mul(res.cpus_per_task.unwrap_or(1).max(1).into());
        cpus = cpus
            .max(res.gpu_cpus(nodes, tasks))
            .max(nodes * u64::from(res.min_cpus()));
        if res.exclusive {
            cpus = cpus.max(nodes.saturating_mul(self.yardstick.largest.into()));
        }
        let gpus = res.gres.iter().map(|g| {
            let times = match g.per {
                Per::Node => nodes,
                Per::Task => tasks,
                Per::Job => 1,
            };
            let part = self.yardstick.parts.get(&g.kind).copied().unwrap_or(0);
            part.saturating_mul(g.count.into()).saturating_mul(times)
        });
        Rate {
            gpu: gpus.fold(0, u64::saturating_add),
            cpus,
        }
    }

    /// What a job holds, or would hold.
    fn rate_of(&self, job: &Job) -> Rate {
        let Some(alloc) = job.alloc.as_ref().filter(|_| job.start.is_some()) else {
            return self.rate_of_request(&job.spec.res);
        };
        let held = alloc.nodes.iter().flat_map(|a| {
            let devices = a.devices.iter();
            devices.map(|d| {
                let units = self.gpu_units(a.node, d.device);
                (u64::from(d.units) * WHOLE).checked_div(units).unwrap_or(0)
            })
        });
        Rate {
            gpu: held.sum(),
            cpus: u64::from(alloc.cpus()),
        }
    }

    /// How many units a GPU has; zero if it is no GPU.
    fn gpu_units(&self, node: NodeIdx, device: u16) -> u64 {
        let cfg = self.node_config(node);
        let device = cfg.and_then(|c| c.devices.get(usize::from(device)));
        let gpu = device.filter(|d| d.kind == "gpu");
        gpu.map_or(0, |d| u64::from(d.units.max(1)))
    }

    /// Notes what the attempt of a job has cost that is over now.
    pub(super) fn charge(&mut self, job: &Job) {
        if job.spec.scope.is_some() && job.start.is_some() {
            let cost = self.rate_of(job).over(job.elapsed(self.now));
            self.emit(Event::ScopeSpent { job: job.id, cost });
        }
    }

    // --- the end --------------------------------------------------------------------

    /// Keeps track of the jobs that are not over, and of what they may take.
    pub(super) fn track_scope(&mut self, id: JobId) {
        let Some(job) = self.st.jobs.get(id) else {
            return;
        };
        let Some(path) = &job.spec.scope else {
            return;
        };
        let key = (job.spec.cred.uid, path.clone());
        if job.end.is_none() {
            let mut most = self.rate_of(job).over(job.limit);
            if self.has_unpriced_gpu_shares(&job.spec.res) {
                // A reload can remove the only share definition while a
                // promise is outstanding. Reserve all remaining GPU budget
                // until its cost can be determined or the job ends.
                most.gpu = Span::UNLIMITED;
            }
            let what = (job.holds_resources(), most);
            self.presence.jobs.entry(key).or_default().insert(id, what);
        } else if let Some(jobs) = self.presence.jobs.get_mut(&key) {
            jobs.remove(&id);
            if jobs.is_empty() {
                self.presence.jobs.remove(&key);
            }
        }
    }

    /// Draws the consequences for its scopes when a job is over.
    pub(super) fn after_job(&mut self, job: &Job) {
        let Some(path) = job.spec.scope.as_deref() else {
            return;
        };
        let uid = job.spec.cred.uid;
        // A scope that is over is forgotten once its last job is over. What the job did still
        // counts for those around it.
        let over = self.st.scopes.ended(uid, path).is_some();
        if over {
            self.look_after_scopes(self.now);
        }
        for path in outwards(path) {
            let scope = self.st.scopes.get(uid, path);
            if scope.is_some_and(|s| s.limits.lease.is_none()) {
                self.presence.seen.insert((uid, path.to_owned()), self.now);
                self.look_after_scopes(self.now + QUIET);
            }
        }
        let won = job.state == JobState::Completed && job.exit.success() && !over;
        if won
            && self
                .st
                .scopes
                .get(uid, path)
                .is_some_and(|s| s.limits.race.accepts(&job.spec.labels))
        {
            return self.end_scope(uid, path, End::Won(job.id));
        }
        // A cancellation leaves an existing streak intact. Reapplying its
        // threshold for every loser would revisit all remaining siblings.
        if !crate::scope::Failure::counts(job.state) {
            return;
        }
        for path in outwards(path) {
            let scope = self.st.scopes.get(uid, path);
            // Only the failure that was one too many has consequences.
            if scope.is_some_and(|s| s.limits.failures == Some(s.in_a_row)) {
                self.refresh_scope(uid, path);
            }
        }
    }

    /// Looks again at the jobs of a scope that wait, since it has stopped or goes on.
    pub(super) fn refresh_scope(&mut self, uid: u32, path: &str) {
        for id in self.presence.ids(uid, path) {
            self.refresh(id);
            let stopped = |j: &std::sync::Arc<Job>| j.reason == Reason::ScopeStopped;
            if self.st.jobs.get(id).is_some_and(stopped) {
                self.notify(id, &JobEvent::Waiting(Reason::ScopeStopped));
            }
        }
    }

    pub(super) fn end_scope(&mut self, uid: u32, path: &str, why: End) {
        self.emit(Event::ScopeEnded {
            uid,
            path: path.to_owned(),
            why,
            at: self.now,
        });
        for id in self.presence.ids(uid, path) {
            let Some(job) = self.job(id).filter(|j| j.end.is_none()) else {
                continue;
            };
            let cause = job.ending.as_ref().map(|e| e.cause);
            // With these it could still succeed, if it is over before it hears that it has to go.
            let may_succeed = matches!(cause, None | Some(EndCause::ClientGone | EndCause::Yield));
            if !job.holds_resources() {
                self.finish_pending(&job, None, Reason::ScopeEnded);
            } else if may_succeed || self.requeues(&job) {
                self.end(&job, EndCause::ScopeEnded);
            }
        }
        self.look_after_scopes(self.now + self.cfg.params.min_job_age);
    }

    /// Makes sure that scopes are looked at by then. One look decides about all of them, and
    /// says when the next one is due.
    pub(super) fn look_after_scopes(&mut self, by: Time) {
        if self.presence.due.is_none_or(|due| due > by) {
            self.presence.due = Some(by);
            self.timer(by, Timer::Scopes);
        }
    }

    /// Ends the scopes that nobody has been in for too long, and drops those from memory that
    /// have been over for a while.
    pub(super) fn attend_scopes(&mut self) {
        self.presence.due = None;
        let keep = self.cfg.params.min_job_age;
        let attended = self.presence.attended();
        let (mut next, mut over, mut old) = (None, Vec::new(), BTreeMap::new());
        for (uid, path, scope) in self.st.scopes.iter() {
            let busy = || self.presence.jobs(uid, path).next().is_some();
            let ended = self.st.scopes.ended(uid, path);
            let due = if let Some((_, _, at)) = ended {
                if busy() {
                    // The last of its jobs will come back here.
                    continue;
                }
                // Token issue times have second precision. Reusing a name
                // within the same second would make two lifetimes indistinguishable.
                (at + keep).max(Time::from_secs(at.secs() + 1))
            } else if attended.contains(&(uid, path)) || (scope.limits.lease.is_none() && busy()) {
                continue;
            } else {
                let seen = self.presence.seen.get(&(uid, path.to_owned()));
                let seen = seen.copied().unwrap_or(self.started).max(scope.opened);
                seen + scope.limits.lease.unwrap_or(QUIET)
            };
            if due > self.now {
                next = Some(next.map_or(due, |n: Time| n.min(due)));
            } else if ended.is_some() {
                old.entry(uid)
                    .or_insert_with(Vec::new)
                    .push(path.to_owned());
            } else {
                over.push((uid, path.to_owned(), scope.limits.lease.is_some()));
            }
        }
        for (uid, paths) in old {
            for path in &paths {
                self.presence.seen.remove(&(uid, path.clone()));
                self.presence.recent.remove(&(uid, path.clone()));
            }
            self.emit(Event::ScopesForgotten { uid, paths });
        }
        for (uid, path, lease) in over {
            // One around it may have taken it along.
            if self.st.scopes.ended(uid, &path).is_none() {
                let why = if lease {
                    End::LeaseExpired
                } else {
                    End::Unused
                };
                self.end_scope(uid, &path, why);
            }
        }
        if let Some(at) = next {
            self.look_after_scopes(at);
        }
    }

    // --- looking --------------------------------------------------------------------

    /// Scopes as they are now.
    #[must_use]
    pub fn scopes(&self, filter: &ScopeFilter) -> Vec<ScopeView> {
        let attended = self.presence.attended();
        let wanted = |(uid, path, _): &(u32, &str, &scope::Scope)| {
            filter.uid.is_none_or(|u| u == *uid)
                && (filter.within.as_deref()).is_none_or(|outer| is_within(path, outer))
        };
        let scopes = self.st.scopes.iter().filter(wanted);
        let view = |(uid, path, scope): (u32, &str, &scope::Scope)| {
            let (pending, running, promised) = self.presence.load(uid, path, None);
            let here = attended.contains(&(uid, path));
            let seen = self.presence.seen.get(&(uid, path.to_owned()));
            let seen = seen.copied().unwrap_or(self.started).max(scope.opened);
            let over = self.st.scopes.ended(uid, path);
            let lease = scope.limits.lease.filter(|_| !here && over.is_none());
            ScopeView {
                uid,
                path: path.to_owned(),
                scope: scope::Scope {
                    ended: over.map(|(_, why, at)| (why, at)),
                    ..scope.clone()
                },
                promised,
                pending,
                running,
                attended: here,
                expires: lease.map(|l| seen + l),
            }
        };
        scopes.map(view).collect()
    }
}
