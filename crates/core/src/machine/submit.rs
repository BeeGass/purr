//! Taking in new jobs.

use std::collections::HashSet;
use std::sync::Arc;

use super::{Caller, Core, SHORTEST};
use crate::acct::Grant;
use crate::cluster::{EnforceLimits, PartitionConfig};
use crate::event::Event;
use crate::ids::{JobId, PartIdx};
use crate::job::Reason;
use crate::msg::{ApiError, ErrorCode, Remedy, Reply};
use crate::sched::Impossible;
use crate::spec::{ArraySpec, BUNDLE_LABEL, JobKind, JobSpec, MemReq};
use crate::time::Span;

/// In partitions with more nodes than this nobody looks for changes that would help.
const SEARCHED: usize = 4096;

/// Minimum number of tasks for overlapping placement with the admission commit.
const LARGE: u32 = 256;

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
        Impossible::License(d) => (ErrorCode::License, d),
        Impossible::Prefer(d) => (ErrorCode::PreferFeature, d),
        Impossible::Topology(d) => (ErrorCode::Topology, d),
    };
    ApiError::new(code, detail)
}

/// Applies the effective `DefCpuPerGPU` default when a GPU request specifies
/// neither `--cpus-per-gpu` nor `--cpus-per-task`.
fn effective_gpu_res(
    res: &crate::spec::Resources,
    def_cpu_per_gpu: Option<u32>,
) -> std::borrow::Cow<'_, crate::spec::Resources> {
    let Some(def) = def_cpu_per_gpu.filter(|&n| n > 0) else {
        return std::borrow::Cow::Borrowed(res);
    };
    if res.cpus_per_gpu() > 0
        || res.cpus_per_task.is_some()
        || !res.gres.iter().any(|g| g.kind == "gpu" && g.count > 0)
    {
        return std::borrow::Cow::Borrowed(res);
    }
    let mut updated = res.clone();
    updated.set_extras(|e| e.cpus_per_gpu = Some(def));
    std::borrow::Cow::Owned(updated)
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
        Reason::AccountNotAllowed => return Some(ErrorCode::InvalidAccount.into()),
        Reason::QosNotAllowed => return Some(ErrorCode::InvalidQos.into()),
        Reason::None
        | Reason::Priority
        | Reason::Resources
        | Reason::Dependency
        | Reason::DependencyNeverSatisfied
        | Reason::BeginTime
        | Reason::JobHeldUser
        | Reason::JobHeldAdmin
        | Reason::PartitionDown
        | Reason::PartitionInactive
        | Reason::ReqNodeNotAvail
        | Reason::JobArrayTaskLimit
        | Reason::JobLaunchFailure
        | Reason::JobRequeuedHeld
        | Reason::NonZeroExitCode
        | Reason::RaisedSignal
        | Reason::TimeLimit
        | Reason::OutOfMemory
        | Reason::NodeDown
        | Reason::ClientGone
        | Reason::InactiveLimit
        | Reason::ScopeStopped
        | Reason::ScopeEnded
        | Reason::Reservation
        | Reason::ReservationDeleted
        | Reason::NodesReserved
        | Reason::Limit(_)
        | Reason::QosUsageThreshold
        | Reason::InvalidAccount
        | Reason::InvalidQos
        | Reason::Licenses
        | Reason::Deadline => return None,
    };
    Some(ApiError::new(code, detail))
}

/// What a job that is taken gets.
pub(super) struct Admitted {
    /// The partitions it could run in.
    pub(super) parts: Vec<PartIdx>,
    /// Its time limit.
    pub(super) limit: Span,
    /// Its account, QOS and association, where accounting has a say.
    pub(super) grant: Option<Grant>,
}

impl Core {
    /// Why a job must be refused, or would wait for ever because it is over the limits of every
    /// partition that it asks for. Unless `EnforcePartLimits` is set the latter is accepted, as
    /// in Slurm: the limits may be changed.
    pub fn never_starts(&mut self, who: &Caller, mut spec: JobSpec) -> Option<ApiError> {
        spec.res
            .bind_gpu_owner(who.cred.uid, !self.cfg.params.node.gpu_pools.is_empty());
        spec.scope = spec.scope.or_else(|| who.scope.clone());
        spec.cred = who.cred.clone();
        self.power_demand(&mut spec);
        self.admit_within(EnforceLimits::Any, who, &spec).err()
    }

    /// Finds the partitions a job could run in and its time limit, or why it must be refused.
    pub(super) fn admit(&mut self, who: &Caller, spec: &JobSpec) -> Result<Admitted, ApiError> {
        self.admit_within(self.cfg.params.enforce, who, spec)
    }

    fn admit_within(
        &mut self,
        enforce: EnforceLimits,
        who: &Caller,
        spec: &JobSpec,
    ) -> Result<Admitted, ApiError> {
        if let Some(bundle) = &spec.oci {
            bundle
                .admit(spec, &self.cfg.params.node)
                .map_err(|why| ApiError::new(ErrorCode::Unsupported, why))?;
        }
        if spec.res.extras.as_ref().is_some_and(|e| e.run_as.is_some()) {
            return Err(ApiError::new(
                ErrorCode::AccessDenied,
                "unresolved batch identity",
            ));
        }
        if crate::outcome::of(&spec.labels).any(|(key, _)| key.starts_with(crate::artifact::PREFIX))
        {
            return Err(ApiError::new(
                ErrorCode::Invalid,
                "artifact outcomes require published bytes",
            ));
        }
        if !crate::domains::valid(spec.res.domains()) {
            return Err(ApiError::new(ErrorCode::Invalid, "invalid domain bounds"));
        }
        if !crate::gpu_mode::compatible(spec) {
            return Err(ApiError::new(
                ErrorCode::Invalid,
                "managed GPU sharing cannot be combined with a service, group, tenant or hardware profile",
            ));
        }
        if let Some(plan) = spec.service
            && (!plan.accepts(spec) || self.st.next_job.checked_add(plan.capacity).is_none())
        {
            return Err(ApiError::new(
                ErrorCode::Invalid,
                "a service needs requeueable single-node slots, a valid replica range and no key, group or yield request",
            ));
        }
        if spec
            .res
            .dataset()
            .is_some_and(|tag| !crate::pressure::dataset(tag))
        {
            return Err(ApiError::new(ErrorCode::Invalid, "invalid dataset tag"));
        }
        if spec.movable && (!spec.save_and_yield || spec.group.is_some() || spec.key.is_some()) {
            return Err(ApiError::new(
                ErrorCode::Invalid,
                "movable jobs require a checkpoint and cannot have a key or group",
            ));
        }
        if spec.kind == JobKind::Run
            && spec.throwaway
            && !self
                .cfg
                .params
                .node
                .private_tmp
                .as_ref()
                .is_some_and(|tmp| tmp.shm)
        {
            return Err(ApiError::new(
                ErrorCode::Unsupported,
                "a pool sandbox needs PrivateTmp with private /dev/shm",
            ));
        }
        if spec.save_and_yield
            && (spec.kind != JobKind::Batch || !spec.requeue.unwrap_or(self.cfg.params.requeue))
        {
            return Err(ApiError::new(
                ErrorCode::NotRequeueable,
                "save-and-yield requires a requeueable batch job",
            ));
        }
        if spec
            .stall_after
            .is_some_and(|after| !spec.save_and_yield || after.0 < 1000 || after.is_unlimited())
        {
            return Err(ApiError::new(
                ErrorCode::Invalid,
                "a stall deadline needs save-and-yield and a finite interval of at least one second",
            ));
        }
        if spec.res.specialization().is_some() {
            if !self.cfg.params.allow_spec_resources_usage || !self.cfg.params.node.constrain_cores
            {
                return Err(ApiError::new(
                    ErrorCode::AccessDenied,
                    "specialization requires AllowSpecResourcesUsage=yes and ConstrainCores=yes",
                ));
            }
            if !spec.res.exclusive || spec.tasks.overcommit || spec.res.gpu_consent().is_some() {
                return Err(ApiError::new(
                    ErrorCode::Invalid,
                    "specialization implies exclusive nodes without overcommit or packing",
                ));
            }
        }
        if spec.res.socket_placement().is_some() && spec.tasks.overcommit {
            return Err(ApiError::new(
                ErrorCode::Invalid,
                "socket placement cannot overcommit CPUs",
            ));
        }
        if spec.res.gres.len() > GRES {
            let why = format!("more than {GRES} generic resources are asked for");
            return Err(ApiError::new(ErrorCode::Gres, why));
        }
        let default = self.cfg.partitions.iter().find(|p| p.default);
        let mut names: Vec<&str> = if spec.partitions.is_empty() && spec.res.gpu_consent().is_some()
        {
            self.cfg
                .partitions
                .iter()
                .filter(|p| p.gpu_mode.permits(spec.res.gpu_consent()))
                .map(|p| p.name.as_str())
                .collect()
        } else if spec.partitions.is_empty() {
            default.iter().map(|p| p.name.as_str()).collect()
        } else {
            spec.partitions.iter().map(String::as_str).collect()
        };
        // Named twice, it would be queued twice.
        let mut seen = HashSet::new();
        names.retain(|name| seen.insert(*name));
        if names.is_empty() {
            if spec.res.gpu_consent().is_some() {
                return Err(ApiError::new(
                    ErrorCode::AccessDenied,
                    "no managed GPU partition accepts this workload and owner",
                ));
            }
            let why = "no partition was given and none is the default";
            return Err(ApiError::new(ErrorCode::InvalidPartition, why));
        }

        let mut open: Vec<(PartIdx, Span)> = Vec::new();
        let tenants = &self.cfg.params.node.tenants;
        if !tenants.is_empty()
            && names.len() > 1
            && names
                .iter()
                .any(|name| tenants.iter().any(|p| p.partition == *name))
        {
            return Err(ApiError::new(
                ErrorCode::PartitionAccess,
                "use one tenant partition per job",
            ));
        }
        let mut why_not: Option<ApiError> = None;
        for name in names {
            let idx = self.st.part(name);
            let Some((idx, part)) = idx.and_then(|i| Some((i, self.part_config(i)?))) else {
                let error = ApiError::new(ErrorCode::InvalidPartition, name);
                return Err(error.or(self.usable_partitions(who, spec.scope.as_deref())));
            };
            let limit = limit_in(spec, part);
            let tenant = tenants.iter().find(|p| p.partition == part.name);
            if spec.oci.is_some()
                && (tenant.is_some()
                    || self
                        .cfg
                        .params
                        .node
                        .hardware
                        .iter()
                        .any(|h| h.partition == part.name))
            {
                return Err(ApiError::new(
                    ErrorCode::PartitionAccess,
                    "OCI cannot enter a tenant or hardware-managed partition",
                ));
            }
            if let Some(required) = spec.res.required_tenant()
                && tenant.is_none_or(|p| p.name != required)
            {
                return Err(ApiError::new(
                    ErrorCode::PartitionAccess,
                    "the requested tenant policy is unavailable in this partition",
                ));
            }
            if self.cfg.params.node.require_tenant && tenant.is_none() {
                return Err(ApiError::new(
                    ErrorCode::PartitionAccess,
                    "this cluster requires a protected tenant partition",
                ));
            }
            if who.scoped_token && !tenants.is_empty() && tenant.is_none() {
                return Err(ApiError::new(
                    ErrorCode::PartitionAccess,
                    "scoped credentials require a protected tenant partition on this cluster",
                ));
            }
            if let Some(p) = tenant {
                if spec.labels.iter().any(|l| l.0 == "purr.inputs.v1")
                    || spec.service.is_some()
                    || spec.dispatch.is_some()
                    || spec.movable
                    || spec.res.hardware_profile().is_some()
                    || self
                        .cfg
                        .params
                        .node
                        .hardware
                        .iter()
                        .any(|h| h.partition == part.name)
                {
                    return Err(ApiError::new(
                        ErrorCode::PartitionAccess,
                        "tenant jobs cannot acquire host control channels or hardware profiles",
                    ));
                }
                if !p.valid() || !part.exclusive || part.sharing.spare || part.sharing.lend {
                    return Err(ApiError::new(
                        ErrorCode::PartitionAccess,
                        "incompatible tenant partition",
                    ));
                }
                if limit > Span::from_secs(i64::from(p.seconds)) {
                    return Err(ApiError::new(
                        ErrorCode::TimeLimit,
                        "job exceeds the tenant lease",
                    ));
                }
                if spec.kind == JobKind::Alloc || spec.throwaway || !spec.res.gres.is_empty() {
                    return Err(ApiError::new(
                        ErrorCode::Invalid,
                        "tenant jobs support batch and direct runs without extra devices or overlays",
                    ));
                }
            }
            if !part.gpu_mode.permits(spec.res.gpu_consent()) {
                why_not = Some(ApiError::new(
                    ErrorCode::AccessDenied,
                    "GPU sharing requires matching consent and partition policy",
                ));
                continue;
            }
            let scope = spec.scope.as_deref();
            let allowed = self.may_use(who, part);
            let allowed = allowed.and_then(|()| self.may_use_from(who.cred.uid, scope, part));
            let allowed = allowed.and_then(|()| {
                let profiles = &self.cfg.params.node.hardware;
                let profile = crate::equipment::select(profiles, &part.name, spec.res.hardware_profile())
                    .map_err(|why| ApiError::new(ErrorCode::Invalid, why))?;
                if profile.is_some_and(|p|p.layout.is_some()) && spec.res.socket_placement().is_some_and(|s|s.gpu_sockets!=0) {
                    return Err(ApiError::new(ErrorCode::Invalid,
                        "per-socket GPU requests require a static measured device layout"));
                }
                if let Some(profile) = profile
                    && (!profile.valid() || !part.exclusive || part.sharing.spare || part.sharing.lend)
                {
                    return Err(ApiError::new(ErrorCode::Invalid,
                        "hardware management requires an exclusive partition without lending or guests"));
                }
                Ok(())
            });
            let allowed = allowed.and_then(|()| match &spec.res.reservation {
                Some(name) if self.acct.on => self.check_reservation_list(
                    who,
                    name,
                    &part.name,
                    spec.account.as_deref(),
                    spec.qos.as_deref(),
                    false,
                ),
                Some(name) => self.check_reservation_list(
                    who,
                    name,
                    &part.name,
                    spec.account.as_deref(),
                    spec.qos.as_deref(),
                    true,
                ),
                None if part.require_reservation => {
                    let why = format!("partition {} needs a --reservation", part.name);
                    Err(ApiError::new(ErrorCode::AccessDenied, why))
                }
                None => Ok(()),
            });
            match allowed {
                Ok(()) => open.push((idx, limit)),
                Err(e) => why_not = Some(e),
            }
        }

        let mut good: Vec<(PartIdx, Span, Option<Reason>)> = Vec::new();
        let mut grant = None;
        let mut checked_partition = None;
        for (idx, mut limit) in open {
            checked_partition = None;
            let mut profile = 0;
            let mut candidate = None;
            if self.acct.on {
                match self.account_in(who, spec, idx) {
                    Ok((granted, known)) => {
                        profile = known;
                        candidate = Some(granted);
                    }
                    Err(e) => {
                        why_not = Some(e);
                        continue;
                    }
                }
                // Without `--time` a job gets no more than it may have.
                if spec.limit.is_none()
                    && let Some(most) = self.sched.ledger().max_wall(profile)
                {
                    limit = limit.min(most).max(SHORTEST);
                }
                if let Some(name) = &spec.res.reservation
                    && let Some(part_name) = self.part_config(idx).map(|p| p.name.as_str())
                {
                    let (account, qos) = match &candidate {
                        Some(g) => (
                            g.account.as_deref().or(spec.account.as_deref()),
                            g.qos
                                .and_then(|id| self.st.accounts.qos(id))
                                .map(|q| q.name.as_str())
                                .or(spec.qos.as_deref()),
                        ),
                        None => (spec.account.as_deref(), spec.qos.as_deref()),
                    };
                    if let Err(e) =
                        self.check_reservation_list(who, name, part_name, account, qos, true)
                    {
                        why_not = Some(e);
                        continue;
                    }
                }
            }
            if spec
                .res
                .time_min()
                .is_some_and(|m| m < SHORTEST || m.is_unlimited() || m > limit)
            {
                why_not = Some(ApiError::new(
                    ErrorCode::TimeLimit,
                    "--time-min must be positive, finite and no longer than the time limit",
                ));
                continue;
            }
            if let Err(why) = self.check_deadline(
                spec.deadline,
                spec.begin,
                spec.res.reservation.as_deref(),
                spec.res.time_min().unwrap_or(limit),
            ) {
                why_not = Some(why);
                continue;
            }
            checked_partition = Some((idx, limit));
            let def_cpu_per_gpu = self
                .part_config(idx)
                .and_then(|p| p.def_cpu_per_gpu)
                .or(self.cfg.params.def_cpu_per_gpu);
            let res = effective_gpu_res(&spec.res, def_cpu_per_gpu);
            let checked = self.sched.check_as(
                (idx, profile),
                &res,
                limit,
                spec.kind == JobKind::Run,
                &|n| self.st.gres(n),
                &|n| self.node_ids.get(n).copied(),
            );
            match checked {
                Ok(blocked) => {
                    let blocked = blocked.or_else(|| self.sched.ledger().blocked(profile));
                    if grant.is_none() {
                        grant = candidate;
                    }
                    good.push((idx, limit, blocked));
                }
                Err(e) => why_not = Some(refusal(e)),
            }
        }

        // Partition limits are policy: by default the job may wait for them to change.
        let broken = |(idx, limit, blocked): &(PartIdx, Span, Option<Reason>)| {
            over(self.part_config(*idx)?, *limit, (*blocked)?)
        };
        let mut broken: Vec<_> = good
            .iter()
            .filter_map(|g| Some(((g.0, g.1), broken(g)?)))
            .collect();
        let reject = match enforce {
            EnforceLimits::No => false,
            EnforceLimits::Any => !broken.is_empty() && broken.len() == good.len(),
            EnforceLimits::All => !broken.is_empty(),
        };
        if reject {
            let (part, error) = broken.swap_remove(0);
            return Err(self.with_remedies(who, spec, Some(part), error));
        }
        match (good.first(), why_not) {
            (Some(&(_, limit, _)), _) => {
                let parts = good.iter().map(|g| g.0).collect();
                Ok(Admitted {
                    parts,
                    limit,
                    grant,
                })
            }
            (None, Some(e)) => Err(self.with_remedies(who, spec, checked_partition, e)),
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

    /// The JSON client can be scoped or unscoped. Only search the partition
    /// actually authorized and checked, never an inaccessible first preference.
    fn with_remedies(
        &self,
        who: &Caller,
        spec: &JobSpec,
        checked: Option<(PartIdx, Span)>,
        mut error: ApiError,
    ) -> ApiError {
        if spec.scope.is_none() && !who.detailed {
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
            ErrorCode::InvalidJobId
            | ErrorCode::AlreadyDone
            | ErrorCode::AccessDenied
            | ErrorCode::InvalidPartition
            | ErrorCode::InvalidNodeName
            | ErrorCode::Dependency
            | ErrorCode::Array
            | ErrorCode::TooManyJobs
            | ErrorCode::Pending
            | ErrorCode::BatchOnly
            | ErrorCode::NotRequeueable
            | ErrorCode::NotRunning
            | ErrorCode::NodeState
            | ErrorCode::NodeTransition
            | ErrorCode::JobState
            | ErrorCode::WrongUser
            | ErrorCode::Unsupported
            | ErrorCode::Invalid
            | ErrorCode::Internal
            | ErrorCode::Feature
            | ErrorCode::ScopeUnknown
            | ErrorCode::ScopeEnded
            | ErrorCode::ScopeStopped
            | ErrorCode::Budget
            | ErrorCode::ScopeJobs
            | ErrorCode::Rate
            | ErrorCode::ScopeRequired
            | ErrorCode::KeyReused
            | ErrorCode::Reservation
            | ErrorCode::ReservationAccess
            | ErrorCode::ReservationBusy
            | ErrorCode::InvalidAccount
            | ErrorCode::InvalidQos
            | ErrorCode::AccountingPolicy
            | ErrorCode::License
            | ErrorCode::PreferFeature
            | ErrorCode::Topology
            | ErrorCode::Rejected
            | ErrorCode::Authentication
            | ErrorCode::InvalidDeadline
            | ErrorCode::Credits => return error,
        }
        let Some((idx, limit)) = checked else {
            return error;
        };
        if self
            .part_config(idx)
            .is_none_or(|p| p.nodes.len() > SEARCHED)
        {
            return error;
        }
        let gres = |n: &str| self.st.gres(n);
        let node = |n: &str| self.node_ids.get(n).copied();
        let one_client = spec.kind == JobKind::Run;
        let found = (self.sched).remedies(idx, &spec.res, limit, one_client, (&gres, &node));
        error.remedies.extend(found.into_iter().map(Remedy::Change));
        error
    }

    fn may_use(&self, who: &Caller, part: &PartitionConfig) -> Result<(), ApiError> {
        if !part.state.accepts() {
            return Err(ErrorCode::PartitionUnavailable.into());
        }
        if who.root_submitter && !who.guest && who.scope.is_none() && !who.scoped_token {
            return Ok(());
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

    /// Both the last member and the next unused ID must be representable.
    fn check_capacity(&self, count: usize) -> Result<(), ApiError> {
        if count > (self.cfg.params.max_jobs as usize).saturating_sub(self.st.jobs.len())
            || count > (u32::MAX - self.st.next_job) as usize
        {
            return Err(ErrorCode::TooManyJobs.into());
        }
        Ok(())
    }

    /// Queues a job. Returns its id and the number of array tasks.
    pub(super) fn submit(
        &mut self,
        who: &Caller,
        mut spec: JobSpec,
    ) -> Result<(JobId, u32), ApiError> {
        // A single timer can submit several scheduled entries in order.
        self.look_at_new();
        spec.cred = who.cred.clone();
        self.resolve_mail(who, &mut spec)?;
        spec.res
            .bind_gpu_owner(who.cred.uid, !self.cfg.params.node.gpu_pools.is_empty());
        // A negative nice value raises priority above the default; `scontrol update` already
        // keeps this to operators (`may_touch`'s `JobChange::Nice` check), so submission must
        // too, or any user could queue-jump ahead of everybody else's default-priority jobs.
        if !self.is_operator(who) {
            spec.nice = spec.nice.max(0);
        }
        spec.scope = spec.scope.or_else(|| who.scope.clone());
        self.price_window(&mut spec)?;
        self.power_demand(&mut spec);
        if spec.tied && (spec.kind != JobKind::Batch || spec.array.is_some()) {
            let why = "only a single batch job can end with those who wait for it";
            return Err(ApiError::new(ErrorCode::BatchOnly, why));
        }
        let Admitted {
            parts,
            limit,
            grant,
        } = self.admit(who, &spec)?;
        let def_cpu_per_gpu = parts
            .first()
            .and_then(|&idx| self.part_config(idx))
            .and_then(|p| p.def_cpu_per_gpu)
            .or(self.cfg.params.def_cpu_per_gpu);
        let updated = match effective_gpu_res(&spec.res, def_cpu_per_gpu) {
            std::borrow::Cow::Owned(updated) => Some(updated),
            std::borrow::Cow::Borrowed(_) => None,
        };
        if let Some(updated) = updated {
            spec.res = updated;
        }
        spec.tenant = parts
            .first()
            .and_then(|&idx| self.part_config(idx))
            .and_then(|part| {
                self.cfg
                    .params
                    .node
                    .tenants
                    .iter()
                    .find(|p| p.partition == part.name)
            })
            .map(|p| p.name.clone());
        self.take_grant(&mut spec, grant);
        if spec.labels.iter().any(|l| l.0 == BUNDLE_LABEL) {
            self.resolve_bundle(&mut spec, &parts, limit)?;
        }
        let first = JobId(self.st.next_job);
        if let Some(dep) = &spec.dependency {
            self.check_dependency(first, dep)?;
        }
        let tasks = match &spec.array {
            Some(a) => self.array_tasks(&spec, a)?,
            None => Vec::new(),
        };
        let count = tasks.len().max(1);
        self.check_capacity(count)?;
        self.admit_to_scope(who, &spec, limit, count)?;
        spec.race_join = None;
        self.check_submit(&spec, &parts, limit, count as u64)?;
        self.credit_quote(who, &mut spec, limit, count)?;
        let uid = spec.cred.uid;
        if let Some(path) = &spec.scope {
            self.count_submission(uid, path);
        }

        let priority = self.priority(&spec, &parts, limit, self.now);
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
        self.register_submission(first, count as u32);
        Ok((first, array))
    }

    /// Drain before another input, a timer or a scheduling pass can observe the submission.
    pub(super) fn look_at_new(&mut self) {
        if let Some((first, count)) = self.unseen.take() {
            self.look_at(first, count);
        }
    }

    /// Whether admission can be committed before the first placement pass.
    #[must_use]
    pub const fn has_unseen(&self) -> bool {
        self.unseen.is_some()
    }

    fn look_at(&mut self, first: JobId, count: u32) {
        for id in first.0..first.0 + count {
            self.refresh(JobId(id));
        }
    }

    /// All members of one Submitted event share a specification and partitions.
    /// Charge the common profile once, but index every dependent before a refresh
    /// can finish a member and wake its siblings.
    pub(super) fn register_submission(&mut self, first: JobId, count: u32) {
        let Some(job) = self.job(first) else {
            return;
        };
        self.count_job(&job, i64::from(count));
        if job.spec.dependency.is_some() {
            self.index_dependency(&job);
            for id in first.0 + 1..first.0 + count {
                if let Some(member) = self.job(JobId(id)) {
                    self.index_dependency(&member);
                }
            }
        }
        // A fresh held job already has its reason and cannot enter the queue.
        // Service slots and jobs with deadlines still need their initial refresh.
        if job.spec.hold && job.spec.deadline.is_none() && job.spec.service.is_none() {
            return;
        }
        drop(job);
        // take() can publish accrual clocks. Resolve eligibility before that boundary.
        if count < LARGE || self.acct.age_tracking {
            self.look_at(first, count);
        } else {
            self.unseen = Some((first, count));
        }
    }

    /// Freeze defaults for a new bundle while their configuration is still
    /// available. Replaying the request still requires current authorization.
    fn resolve_bundle(
        &self,
        spec: &mut JobSpec,
        parts: &[PartIdx],
        limit: Span,
    ) -> Result<(), ApiError> {
        spec.limit = Some(limit);
        spec.requeue.get_or_insert(self.cfg.params.requeue);
        spec.kill_on_invalid_dep
            .get_or_insert(self.cfg.params.kill_invalid_dep);
        spec.partitions = parts
            .iter()
            .map(|i| self.st.part_names[i.idx()].clone())
            .collect();
        if spec.res.mem.is_none() && self.cfg.params.select_memory {
            let mut defaults = parts
                .iter()
                .filter_map(|&i| self.part_config(i))
                .map(|p| p.def_mem.unwrap_or(MemReq::WholeNode));
            if let Some(first) = defaults.next() {
                if defaults.any(|m| m != first) {
                    return Err(ApiError::new(
                        ErrorCode::Invalid,
                        "--bundle requires explicit memory when partitions have different defaults",
                    ));
                }
                spec.res.mem = Some(first);
            }
        }
        Ok(())
    }

    /// Checks a job and works out when it would start.
    pub(super) fn test_submit(
        &mut self,
        who: &Caller,
        mut spec: JobSpec,
    ) -> Result<Reply, ApiError> {
        spec.cred = who.cred.clone();
        self.resolve_mail(who, &mut spec)?;
        spec.res
            .bind_gpu_owner(who.cred.uid, !self.cfg.params.node.gpu_pools.is_empty());
        spec.scope = spec.scope.or_else(|| who.scope.clone());
        self.price_window(&mut spec)?;
        self.power_demand(&mut spec);
        let Admitted {
            parts,
            limit,
            grant,
        } = self.admit(who, &spec)?;
        let def_cpu_per_gpu = parts
            .first()
            .and_then(|&idx| self.part_config(idx))
            .and_then(|p| p.def_cpu_per_gpu)
            .or(self.cfg.params.def_cpu_per_gpu);
        let updated = match effective_gpu_res(&spec.res, def_cpu_per_gpu) {
            std::borrow::Cow::Owned(updated) => Some(updated),
            std::borrow::Cow::Borrowed(_) => None,
        };
        if let Some(updated) = updated {
            spec.res = updated;
        }
        self.take_grant(&mut spec, grant);
        if spec.labels.iter().any(|l| l.0 == BUNDLE_LABEL) {
            self.resolve_bundle(&mut spec, &parts, limit)?;
        }
        if let Some(dep) = &spec.dependency {
            self.check_dependency(JobId(self.st.next_job), dep)?;
        }
        let count = match &spec.array {
            Some(array) => self.array_tasks(&spec, array)?.len(),
            None => 1,
        };
        self.check_capacity(count)?;
        self.admit_to_scope(who, &spec, limit, count)?;
        self.check_submit(&spec, &parts, limit, count as u64)?;
        let credits = self.credit_quote(who, &mut spec, limit, count)?;
        let (cost, left) = self.quote(who.cred.uid, &spec, limit);
        let profiles = self.profiles(&spec, &parts);
        let (st, ids) = (&self.st, &self.node_ids);
        let from = self.now.max(spec.begin.unwrap_or(self.now));
        if from.is_far() {
            return Err(ErrorCode::NodeConfig.into());
        }
        // Quoting at a future begin time must not extend the real scheduler's
        // accounting of jobs whose limits would then be past.
        let mut future = (from > self.now || credits.is_some()).then(|| self.sched.clone());
        let sched = future.as_mut().unwrap_or(&mut self.sched);
        let mut misses = false;
        for (i, part) in parts.into_iter().enumerate() {
            let found = sched.estimate(
                (part, profiles.get(i).copied().unwrap_or(0)),
                &spec.res,
                limit,
                spec.kind == JobKind::Run,
                &|n| st.gres(n),
                &|n| ids.get(n).copied(),
                from,
            );
            if let Some((start, nodes, cpus)) = found {
                if spec
                    .deadline
                    .is_some_and(|end| start > end - spec.res.time_min().unwrap_or(limit))
                {
                    misses = true;
                    continue;
                }
                let name = |n: &crate::ids::NodeIdx| st.node_names[n.idx()].clone();
                return Ok(Reply::Estimate {
                    start,
                    partition: st.part_names[part.idx()].clone(),
                    nodes: nodes.iter().map(name).collect(),
                    cpus,
                    cost,
                    left,
                    credits,
                });
            }
        }
        if misses {
            return Err(ApiError::new(
                ErrorCode::InvalidDeadline,
                "the estimated start is too late to meet the deadline",
            ));
        }
        Err(ErrorCode::NodeConfig.into())
    }
}
