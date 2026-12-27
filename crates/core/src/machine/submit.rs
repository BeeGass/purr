//! Taking in new jobs.

use std::collections::HashSet;
use std::sync::Arc;

use super::{Caller, Core, SHORTEST};
use crate::cluster::{EnforceLimits, PartitionConfig};
use crate::event::Event;
use crate::ids::{JobId, PartIdx};
use crate::job::Reason;
use crate::msg::{ApiError, ErrorCode, Remedy, Reply};
use crate::sched::Impossible;
use crate::spec::{ArraySpec, JobKind, JobSpec};
use crate::time::{Span, Time};

/// Priority of every job as long as no factor has a weight.
const BASE_PRIORITY: i64 = 1_000_000;

/// In partitions with more nodes than this nobody looks for changes that would help.
const SEARCHED: usize = 4096;

/// How many kinds of generic resources a job can ask for.
const GRES: usize = 64;

fn refusal(why: Impossible) -> ApiError {
    let (code, detail) = match why {
        Impossible::Nodes(d) => (ErrorCode::NodeConfig, d),
        Impossible::Memory(d) => (ErrorCode::Memory, d),
        Impossible::Gres(d) => (ErrorCode::Gres, d),
        Impossible::NodeName(d) => (ErrorCode::InvalidNodeName, d),
        Impossible::Feature(d) => (ErrorCode::Feature, d),
        Impossible::Reservation(d) => (ErrorCode::Reservation, d),
    };
    ApiError::new(code, detail)
}

/// The time limit that a job has in a partition.
fn limit_in(spec: &JobSpec, part: &PartitionConfig) -> Span {
    let limit = spec.limit.or(part.default_time).unwrap_or(part.max_time);
    limit.max(SHORTEST)
}

/// `10 days`, `36 hours` or `90 minutes`: in the largest unit that it is a multiple of.
fn in_words(time: Span) -> String {
    let minutes = time.0 / 60_000;
    let (n, unit) = match minutes {
        m if m % 1440 == 0 => (m / 1440, "day"),
        m if m % 60 == 0 => (m / 60, "hour"),
        m => (m, "minute"),
    };
    let s = if n == 1 { "" } else { "s" };
    format!("{n} {unit}{s}")
}

/// What a limit of a partition has against a job, if that is why the job is blocked there.
fn over(part: &PartitionConfig, limit: Span, blocked: Reason) -> Option<ApiError> {
    let name = &part.name;
    let (code, detail) = match blocked {
        Reason::PartitionTimeLimit => {
            let (asked, most) = (in_words(limit), in_words(part.max_time));
            let detail = format!("{asked} requested, partition {name} allows {most}");
            (ErrorCode::TimeLimit, detail)
        }
        Reason::PartitionNodeLimit => {
            let detail = format!("partition {name} does not allow as many nodes, or as few");
            (ErrorCode::NodeCount, detail)
        }
        Reason::MaxMemPerLimit => {
            let detail = format!("partition {name} does not allow as much memory");
            (ErrorCode::Memory, detail)
        }
        _ => return None,
    };
    Some(ApiError::new(code, detail))
}

/// `weight * part / whole`, with the fraction kept between zero and one.
fn share(weight: u32, part: i64, whole: i64) -> i64 {
    let whole = whole.max(1);
    let scaled = i128::from(weight) * i128::from(part.clamp(0, whole)) / i128::from(whole);
    scaled as i64
}

impl Core {
    /// Why a job must be refused, or would wait for ever because it is over the limits of every
    /// partition that it asks for. Unless `EnforcePartLimits` is set the latter is accepted, as
    /// in Slurm: the limits may be changed.
    pub fn never_starts(&self, who: &Caller, mut spec: JobSpec) -> Option<ApiError> {
        spec.scope = spec.scope.or_else(|| who.scope.clone());
        self.admit_within(EnforceLimits::Any, who, &spec).err()
    }

    /// Finds the partitions a job could run in and its time limit, or why it must be refused.
    pub(super) fn admit(
        &self,
        who: &Caller,
        spec: &JobSpec,
    ) -> Result<(Vec<PartIdx>, Span), ApiError> {
        self.admit_within(self.cfg.params.enforce, who, spec)
    }

    fn admit_within(
        &self,
        enforce: EnforceLimits,
        who: &Caller,
        spec: &JobSpec,
    ) -> Result<(Vec<PartIdx>, Span), ApiError> {
        if spec.res.gres.len() > GRES {
            let why = format!("more than {GRES} generic resources are asked for");
            return Err(ApiError::new(ErrorCode::Gres, why));
        }
        let default = self.cfg.partitions.iter().find(|p| p.default);
        let mut names: Vec<&str> = if spec.partitions.is_empty() {
            default.iter().map(|p| p.name.as_str()).collect()
        } else {
            spec.partitions.iter().map(String::as_str).collect()
        };
        // Named twice, it would be queued twice.
        let mut seen = HashSet::new();
        names.retain(|name| seen.insert(*name));
        if names.is_empty() {
            let why = "no partition was given and none is the default";
            return Err(ApiError::new(ErrorCode::InvalidPartition, why));
        }

        let mut good: Vec<(PartIdx, Span, Option<Reason>)> = Vec::new();
        let mut why_not: Option<ApiError> = None;
        for name in names {
            let idx = self.st.part(name);
            let Some((idx, part)) = idx.and_then(|i| Some((i, self.part_config(i)?))) else {
                let error = ApiError::new(ErrorCode::InvalidPartition, name);
                return Err(error.or(self.usable_partitions(who, spec.scope.as_deref())));
            };
            let limit = limit_in(spec, part);
            let scope = spec.scope.as_deref();
            let allowed = self.may_use(who, part);
            let allowed = allowed.and_then(|()| self.may_use_from(who.cred.uid, scope, part));
            let allowed = allowed.and_then(|()| match &spec.res.reservation {
                Some(name) => self.may_use_reservation(who, name),
                None if part.require_reservation => {
                    let why = format!("partition {} needs a --reservation", part.name);
                    Err(ApiError::new(ErrorCode::AccessDenied, why))
                }
                None => Ok(()),
            });
            let checked = allowed.and_then(|()| {
                self.sched
                    .check(
                        idx,
                        &spec.res,
                        limit,
                        spec.kind == JobKind::Run,
                        &|n| self.st.gres(n),
                        &|n| self.node_ids.get(n).copied(),
                    )
                    .map_err(refusal)
            });
            match checked {
                Ok(blocked) => good.push((idx, limit, blocked)),
                Err(e) => why_not = Some(e),
            }
        }

        // Partition limits are policy: by default the job may wait for them to change.
        let broken = |(idx, limit, blocked): &(PartIdx, Span, Option<Reason>)| {
            over(self.part_config(*idx)?, *limit, (*blocked)?)
        };
        let mut broken: Vec<ApiError> = good.iter().filter_map(broken).collect();
        let reject = match enforce {
            EnforceLimits::No => false,
            EnforceLimits::Any => !broken.is_empty() && broken.len() == good.len(),
            EnforceLimits::All => !broken.is_empty(),
        };
        if reject {
            return Err(self.with_remedies(who, spec, broken.swap_remove(0)));
        }
        match (good.first(), why_not) {
            (Some((_, limit, _)), _) => Ok((good.iter().map(|g| g.0).collect(), *limit)),
            (None, Some(e)) => Err(self.with_remedies(who, spec, e)),
            (None, None) => Err(ErrorCode::InvalidPartition.into()),
        }
    }

    /// The partitions that a user can submit to, from a scope or from none.
    fn usable_partitions(&self, who: &Caller, scope: Option<&str>) -> Remedy {
        let all = self.parts.iter().flatten().filter(|p| !p.hidden);
        let open = all.filter(|p| {
            self.may_use(who, p).is_ok() && self.may_use_from(who.cred.uid, scope, p).is_ok()
        });
        Remedy::Partitions(open.map(|p| p.name.clone()).collect())
    }

    /// Adds to an error what would help. Only for programs, since it takes many tries to find
    /// out; people see what is wrong.
    fn with_remedies(&self, who: &Caller, spec: &JobSpec, mut error: ApiError) -> ApiError {
        if spec.scope.is_none() {
            return error;
        }
        match error.code {
            ErrorCode::PartitionAccess | ErrorCode::PartitionUnavailable => {
                return error.or(self.usable_partitions(who, spec.scope.as_deref()));
            }
            ErrorCode::NodeConfig
            | ErrorCode::NodeCount
            | ErrorCode::Memory
            | ErrorCode::Gres
            | ErrorCode::TimeLimit => {}
            // Another amount of something is no help.
            _ => return error,
        }
        let mut names = spec.partitions.iter().map(String::as_str);
        let default = self.cfg.partitions.iter().find(|p| p.default);
        let name = names.next().or(default.map(|p| p.name.as_str()));
        let part = name.and_then(|n| self.st.part(n));
        let Some((idx, part)) = part.and_then(|i| Some((i, self.part_config(i)?))) else {
            return error;
        };
        if part.nodes.len() > SEARCHED {
            return error;
        }
        let gres = |n: &str| self.st.gres(n);
        let node = |n: &str| self.node_ids.get(n).copied();
        let limit = limit_in(spec, part);
        let one_client = spec.kind == JobKind::Run;
        let found = (self.sched).remedies(idx, &spec.res, limit, one_client, (&gres, &node));
        error.remedies.extend(found.into_iter().map(Remedy::Change));
        error
    }

    fn may_use(&self, who: &Caller, part: &PartitionConfig) -> Result<(), ApiError> {
        if !part.state.accepts() {
            return Err(ErrorCode::PartitionUnavailable.into());
        }
        let member = |g: &u32| *g == who.cred.gid || who.cred.groups.contains(g);
        let allowed = part.allow_gids.is_empty() || part.allow_gids.iter().any(member);
        if (part.root_only && (who.guest || who.cred.uid != 0))
            || !(allowed || self.is_operator(who))
        {
            return Err(ErrorCode::PartitionAccess.into());
        }
        Ok(())
    }

    fn array_tasks(&self, spec: &JobSpec, array: &ArraySpec) -> Result<Vec<u32>, ApiError> {
        if spec.kind != JobKind::Batch {
            return Err(ApiError::new(
                ErrorCode::Array,
                "only batch jobs can be arrays",
            ));
        }
        let max = self.cfg.params.max_array;
        array
            .tasks(max as usize + 1)
            .filter(|t| !t.is_empty() && t.iter().all(|i| *i < max))
            .ok_or_else(|| {
                let last = max.saturating_sub(1);
                let why = format!("task indices must be between 0 and {last}");
                ApiError::new(ErrorCode::Array, why)
            })
    }

    /// Queues a job. Returns its id and the number of array tasks.
    pub(super) fn submit(
        &mut self,
        who: &Caller,
        mut spec: JobSpec,
    ) -> Result<(JobId, u32), ApiError> {
        spec.cred = who.cred.clone();
        // A negative nice value raises priority above the default; `scontrol update` already
        // keeps this to operators (`may_touch`'s `JobChange::Nice` check), so submission must
        // too, or any user could queue-jump ahead of everybody else's default-priority jobs.
        if !self.is_operator(who) {
            spec.nice = spec.nice.max(0);
        }
        spec.scope = spec.scope.or_else(|| who.scope.clone());
        if spec.tied && (spec.kind != JobKind::Batch || spec.array.is_some()) {
            let why = "only a single batch job can end with those who wait for it";
            return Err(ApiError::new(ErrorCode::BatchOnly, why));
        }
        let (parts, limit) = self.admit(who, &spec)?;
        let first = JobId(self.st.next_job);
        if let Some(dep) = &spec.dependency {
            self.check_dependency(first, dep)?;
        }
        let tasks = match &spec.array {
            Some(a) => self.array_tasks(&spec, a)?,
            None => Vec::new(),
        };
        let count = tasks.len().max(1);
        if self.st.jobs.len() + count > self.cfg.params.max_jobs as usize {
            return Err(ErrorCode::TooManyJobs.into());
        }
        self.admit_to_scope(who, &spec, limit, count)?;
        let uid = spec.cred.uid;
        if let Some(path) = &spec.scope {
            self.count_submission(uid, path);
        }

        let priority = self.priority(&spec, &parts, self.now);
        let array = tasks.len() as u32;
        self.emit(Event::Submitted {
            first,
            spec: Arc::new(spec),
            tasks,
            parts,
            limit,
            priority,
            at: self.now,
        });
        for id in (first.0..first.0 + count as u32).map(JobId) {
            if let Some(job) = self.job(id) {
                self.index_dependency(&job);
                self.refresh(id);
            }
        }
        Ok((first, array))
    }

    /// Checks a job and works out when it would start.
    pub(super) fn test_submit(
        &mut self,
        who: &Caller,
        mut spec: JobSpec,
    ) -> Result<Reply, ApiError> {
        spec.cred = who.cred.clone();
        spec.scope = spec.scope.or_else(|| who.scope.clone());
        let (parts, limit) = self.admit(who, &spec)?;
        self.admit_to_scope(who, &spec, limit, 1)?;
        let (cost, left) = self.quote(who.cred.uid, &spec, limit);
        let (st, ids) = (&self.st, &self.node_ids);
        for part in parts {
            let found = self.sched.estimate(
                part,
                &spec.res,
                limit,
                spec.kind == JobKind::Run,
                &|n| st.gres(n),
                &|n| ids.get(n).copied(),
                self.now,
            );
            if let Some((start, nodes, cpus)) = found {
                let name = |n: &crate::ids::NodeIdx| st.node_names[n.idx()].clone();
                return Ok(Reply::Estimate {
                    start,
                    partition: st.part_names[part.idx()].clone(),
                    nodes: nodes.iter().map(name).collect(),
                    cpus,
                    cost,
                    left,
                });
            }
        }
        Err(ErrorCode::NodeConfig.into())
    }

    pub(super) fn priority(&self, spec: &JobSpec, parts: &[PartIdx], submit: Time) -> u32 {
        let w = &self.cfg.params.weights;
        let mut p = BASE_PRIORITY - i64::from(spec.nice);
        p += share(w.age, (self.now - submit).0, w.max_age.0);
        if w.job_size > 0 {
            let total: u32 = self.nodes.iter().flatten().map(|n| n.cpus()).sum();
            let tasks = spec.res.ntasks.unwrap_or(1).max(spec.res.min_nodes).max(1);
            let want = i64::from(tasks) * i64::from(spec.res.cpus_per_task.unwrap_or(1));
            let size = share(w.job_size, want, i64::from(total));
            p += if w.favor_small {
                i64::from(w.job_size) - size
            } else {
                size
            };
        }
        if w.partition > 0 {
            let factor = |p: &PartitionConfig| i64::from(p.priority_factor);
            let most = self.parts.iter().flatten().map(factor).max();
            let mine = parts
                .iter()
                .filter_map(|i| self.part_config(*i).map(factor));
            p += share(w.partition, mine.max().unwrap_or(0), most.unwrap_or(1));
        }
        p.clamp(1, i64::from(u32::MAX) - 1) as u32
    }

    /// Brings priorities that depend on waiting time up to date.
    pub(super) fn reprioritize(&mut self) {
        let mut changed = Vec::new();
        for j in self.st.jobs.iter() {
            if j.state == crate::job::JobState::Pending && !j.priority_fixed {
                let p = self.priority(&j.spec, &j.parts, j.submit);
                if p != j.priority {
                    changed.push((j.id, p));
                }
            }
        }
        if changed.is_empty() {
            return;
        }
        let ids: Vec<JobId> = changed.iter().map(|c| c.0).collect();
        self.emit(Event::Reprioritized(changed));
        for id in ids {
            // One that has its place does not have to compete for it again.
            if self.sched.is_queued(id) && !self.sched.is_arriving(id) {
                self.refresh(id);
            }
        }
    }
}
