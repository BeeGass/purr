//! What the configuration files say about the cluster.
//!
//! Everything here refers to nodes, partitions and resources by name. The state
//! machine maps names to stable indices, so reordering a configuration file does
//! not disturb running jobs.

use serde::{Deserialize, Serialize};

use crate::acct::Policy;
use crate::plugin::Plugin;
use crate::spec::{MemReq, Resources};
use crate::time::Span;
use crate::topology::Topology;

/// A complete cluster configuration.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
// EXHAUSTIVE-CLOSED-DOMAIN: workspace-internal config struct constructed via struct literals
pub struct ClusterConfig {
    /// `ClusterName`.
    pub name: String,
    /// Every configured node.
    pub nodes: Vec<NodeConfig>,
    /// Every configured partition, in file order.
    pub partitions: Vec<PartitionConfig>,
    /// `GresTypes`.
    pub gres_types: Vec<String>,
    /// Scheduling and policy settings.
    pub params: Params,
    /// The network, as `topology.conf` describes it.
    #[serde(skip_serializing_if = "crate::format::before_3")]
    pub topology: Topology,
}

/// One node.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
// EXHAUSTIVE-CLOSED-DOMAIN: workspace-internal config struct constructed via struct literals
pub struct NodeConfig {
    /// `NodeName`.
    pub name: String,
    /// `NodeHostname`; the node name unless configured.
    pub hostname: String,
    /// `NodeAddr`; the host name unless configured.
    pub addr: String,
    /// `Port`.
    pub port: u16,
    /// Physical sockets.
    pub sockets: u16,
    /// Cores in each socket.
    pub cores_per_socket: u16,
    /// Hardware threads in each core.
    pub threads_per_core: u16,
    /// `RealMemory` in MB.
    pub mem_mb: u64,
    /// `TmpDisk` in MB.
    pub tmp_mb: u64,
    /// GPUs and other devices that are handed out one by one.
    pub devices: Vec<DeviceConfig>,
    /// Resources that are only counted.
    pub counts: Vec<CountConfig>,
    /// `Features`.
    pub features: Vec<String>,
    /// `Weight`; lighter nodes are used first.
    pub weight: u32,
    /// Take the node out of service from the start (`State=DOWN` or `DRAIN`).
    pub initial: NodeAdmin,
    /// `Reason`.
    pub reason: Option<String>,
    /// Physical cores kept for system use, in reservation priority order.
    #[serde(
        deserialize_with = "crate::format::since_5",
        skip_serializing_if = "crate::format::before_5"
    )]
    pub specialized: Vec<u32>,
}

/// The allocatable MiB of a node whose complete CPU layout fits the scheduler's
/// counter, agrees with any declared count and leaves memory after the OS reserve.
/// The same predicate is checked independently in `UnifiedConfig.lean`.
pub fn node_capacity(
    layout: [u16; 3],
    declared: Option<u32>,
    memory: u64,
    reserve: u64,
) -> Option<u64> {
    let cpus = layout
        .into_iter()
        .map(u32::from)
        .try_fold(1_u32, u32::checked_mul)?;
    (cpus > 0 && declared.is_none_or(|n| n == cpus) && memory > reserve).then(|| memory - reserve)
}

impl NodeConfig {
    /// A node with the given size and no special resources.
    #[must_use]
    pub fn simple(name: &str, cores: u16, threads_per_core: u16, mem_mb: u64) -> Self {
        Self {
            name: name.to_owned(),
            hostname: name.to_owned(),
            addr: name.to_owned(),
            port: 6818,
            sockets: 1,
            cores_per_socket: cores,
            threads_per_core,
            mem_mb,
            tmp_mb: 0,
            devices: Vec::new(),
            counts: Vec::new(),
            features: Vec::new(),
            weight: 1,
            initial: NodeAdmin::Up,
            reason: None,
            specialized: Vec::new(),
        }
    }

    /// Physical cores in the node.
    #[must_use]
    pub fn cores(&self) -> u32 {
        u32::from(self.sockets) * u32::from(self.cores_per_socket)
    }

    /// Hardware threads in the node, which is what Slurm calls CPUs.
    #[must_use]
    pub fn cpus(&self) -> u32 {
        self.cores() * u32::from(self.threads_per_core)
    }

    /// Normal schedulable processors, after the site's system reservation.
    #[must_use]
    pub fn usable_cpus(&self) -> u32 {
        self.cores()
            .saturating_sub(self.specialized.len() as u32)
            .saturating_mul(u32::from(self.threads_per_core))
    }

    /// Says what the positions in a [`crate::job::NodeAlloc`] mean on this node. An allocation
    /// that was made under another layout makes no sense here.
    #[must_use]
    pub fn layout(&self, select: SelectBy) -> String {
        use std::fmt::Write;
        let by = match select {
            SelectBy::Core => "core",
            SelectBy::Cpu => "cpu",
        };
        let mut out = format!("{}x{} by {by}", self.cores(), self.threads_per_core);
        if !self.specialized.is_empty() {
            let _ = write!(out, " sys{}:{:?}", self.sockets, self.specialized);
        }
        let or_none = |s: &Option<String>| s.clone().unwrap_or_default();
        for d in &self.devices {
            let (model, file, shared) =
                (or_none(&d.model), or_none(&d.file), or_none(&d.shared_as));
            let _ = write!(out, " {}:{model}:{file}:{}:{shared}", d.kind, d.units);
        }
        for c in &self.counts {
            let _ = write!(out, " {}:{}", c.kind, or_none(&c.model));
        }
        out
    }
}

/// A device that jobs hold individually, such as one GPU.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
// EXHAUSTIVE-CLOSED-DOMAIN: workspace-internal config struct constructed via struct literals
pub struct DeviceConfig {
    /// Resource name, for example "gpu".
    pub kind: String,
    /// Model name from `gpu:a100:4`.
    pub model: Option<String>,
    /// Device file from `gres.conf`. A slice of a GPU has one of its own.
    pub file: Option<String>,
    /// How many shares the device is divided into for a sharing resource such as
    /// "shard". One if it can only be used whole.
    pub units: u32,
    /// Name of the sharing resource, for example "shard".
    pub shared_as: Option<String>,
}

/// A resource with a count and nothing else.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
// EXHAUSTIVE-CLOSED-DOMAIN: workspace-internal config struct constructed via struct literals
pub struct CountConfig {
    /// Resource name.
    pub kind: String,
    /// Optional model name.
    pub model: Option<String>,
    /// How many the node has.
    pub count: u32,
}

/// What the administrator wants of a node.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum NodeAdmin {
    /// In service.
    #[default]
    Up,
    /// Running jobs may finish; no new ones start.
    Drain,
    /// Out of service.
    Down,
    /// Awaiting successful completion of the entire probe ladder.
    Soak,
    /// Failed or administratively isolated. Only an explicit soak may clear it.
    Quarantine,
}

/// Which jobs may make room for another job.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PreemptType {
    /// Ordinary jobs run to completion.
    #[default]
    None,
    /// A strictly higher partition tier can displace a lower tier.
    Partition,
    /// A job needs permission from its QOS and higher scheduling priority.
    Qos,
}

impl PreemptType {
    /// The spelling used by the configuration files.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "preempt/none",
            Self::Partition => "preempt/partition_prio",
            Self::Qos => "preempt/qos",
        }
    }
}

/// What may happen to a job displaced by policy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Disposition {
    /// The job is protected.
    #[default]
    Off,
    /// Stop without automatic restart.
    Cancel,
    /// Return a repeatable batch job to the queue.
    Requeue,
    /// Stop processes in place so higher-priority work can share the time slice.
    Suspend,
}

impl Disposition {
    /// The spelling used by the configuration files.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Off => "OFF",
            Self::Cancel => "CANCEL",
            Self::Requeue => "REQUEUE",
            Self::Suspend => "SUSPEND",
        }
    }
}

/// One partition.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
// EXHAUSTIVE-CLOSED-DOMAIN: workspace-internal config struct constructed via struct literals
// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal flags (default, exclusive, hidden, root_only, require_scope, require_reservation, lln, compact, gpu_pairing, preempt_gang)
pub struct PartitionConfig {
    /// `PartitionName`.
    pub name: String,
    /// Node names, already expanded.
    pub nodes: Vec<String>,
    /// `Default=YES`.
    pub default: bool,
    /// `MaxTime`.
    pub max_time: Span,
    /// `DefaultTime`; the maximum applies when absent.
    pub default_time: Option<Span>,
    /// `State`.
    pub state: PartitionState,
    /// `DefMemPerCPU` or `DefMemPerNode`.
    pub def_mem: Option<MemReq>,
    /// `MaxMemPerCPU` or `MaxMemPerNode`.
    pub max_mem: Option<MemReq>,
    /// `MinNodes`.
    pub min_nodes: u32,
    /// `MaxNodes`.
    pub max_nodes: Option<u32>,
    /// `PriorityTier`; higher tiers are always considered first.
    pub priority_tier: u16,
    /// Resolved partition policy, including the cluster default.
    #[serde(skip_serializing_if = "crate::format::before_3")]
    pub preempt: Disposition,
    /// GraceTime for ordinary policy preemption. Spare jobs use Sharing instead.
    #[serde(skip_serializing_if = "crate::format::before_3")]
    pub preempt_grace: Span,
    /// `PriorityJobFactor`, 0 to 65533.
    pub priority_factor: u16,
    /// `OverSubscribe=EXCLUSIVE`: jobs get whole nodes.
    pub exclusive: bool,
    /// `Hidden=YES`.
    pub hidden: bool,
    /// `RootOnly=YES`.
    pub root_only: bool,
    /// `AllowGroups`, resolved to group ids. Empty means everyone.
    pub allow_gids: Vec<u32>,
    /// `Partition=` line in `purr.conf`.
    pub sharing: Sharing,
    /// `RequireScope=yes` there: only jobs that belong to a scope.
    pub require_scope: bool,
    /// `ReqResv`: only jobs that name a reservation.
    pub require_reservation: bool,
    /// `AllowAccounts`: only these accounts and those below them; empty means all.
    #[serde(skip_serializing_if = "crate::format::before_2")]
    pub allow_accounts: Vec<String>,
    /// `DenyAccounts`, which `AllowAccounts` silences.
    #[serde(skip_serializing_if = "crate::format::before_2")]
    pub deny_accounts: Vec<String>,
    /// `AllowQos`; empty means all.
    #[serde(skip_serializing_if = "crate::format::before_2")]
    pub allow_qos: Vec<String>,
    /// `DenyQos`, which `AllowQos` silences.
    #[serde(skip_serializing_if = "crate::format::before_2")]
    pub deny_qos: Vec<String>,
    /// `QOS`, whose limits hold for every job of the partition.
    #[serde(skip_serializing_if = "crate::format::before_2")]
    pub qos: Option<String>,
    /// `TRESBillingWeights`: what a unit of each resource is billed, in units of 2^-32, so
    /// that the usual weights such as 0.25 for a GiB of memory are exact. Memory is in MB.
    /// If there are none, processors are billed.
    #[serde(skip_serializing_if = "crate::format::before_2")]
    pub billing_weights: Vec<(String, u64)>,
    /// `LLN`: the least loaded nodes first.
    #[serde(skip_serializing_if = "crate::format::before_3")]
    pub lln: bool,
    /// Permit opt-in checkpoint moves to coalesce capacity.
    #[serde(skip_serializing_if = "crate::format::before_4")]
    pub compact: bool,
    /// Use measurements to rank feasible shared GPU placements.
    #[serde(deserialize_with = "crate::format::since_4")]
    #[serde(skip_serializing_if = "crate::format::before_4")]
    pub gpu_pairing: bool,
    /// GPU packing is opt-in and never inferred from a partition name.
    #[serde(deserialize_with = "crate::format::since_4")]
    #[serde(skip_serializing_if = "crate::format::before_4")]
    pub gpu_mode: crate::gpu_mode::Rule,
    /// `DefCpuPerGPU`: default CPUs allocated per requested GPU in this partition.
    #[serde(
        deserialize_with = "crate::format::since_6",
        skip_serializing_if = "crate::format::before_6"
    )]
    pub def_cpu_per_gpu: Option<u32>,
    /// Partition-specific `OverTimeLimit` override.
    #[serde(
        deserialize_with = "crate::format::since_6",
        skip_serializing_if = "crate::format::before_6"
    )]
    pub over_time: Option<Span>,
    /// Enable gang time-slicing alongside preemption in this partition.
    #[serde(
        deserialize_with = "crate::format::since_6",
        skip_serializing_if = "crate::format::before_6"
    )]
    pub preempt_gang: bool,
}

/// How the jobs of a partition share what is reserved but idle; see
/// `docs/design/spare-capacity.md`. By default they do not.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sharing {
    /// `Spare`: its jobs are guests. They run on what nobody else uses, and leave when it is
    /// needed.
    pub spare: bool,
    /// `Lend`: guests may use the cores and the GPU memory that its jobs hold but do not use.
    pub lend: bool,
    /// `GraceTime`: how long a guest that was told to leave may take.
    pub grace: Span,
    /// `IdleGpuWarn`: warn jobs that have not used their GPUs for this long.
    pub idle_warn: Option<Span>,
    /// `IdleGpuEnd`: end them after this long.
    pub idle_end: Option<Span>,
}

impl Sharing {
    /// True if a job that asked for these resources lends what it does not use. One that wants
    /// its nodes for itself never does.
    #[must_use]
    pub const fn lends(&self, res: &Resources) -> bool {
        self.lend && !res.exclusive
    }
}

impl PartitionConfig {
    /// The partition can require exclusivity even if the job did not.
    #[must_use]
    pub const fn lends(&self, res: &Resources) -> bool {
        !self.exclusive && self.sharing.lends(res)
    }

    /// A partition with Slurm's defaults.
    #[must_use]
    pub fn simple(name: &str, nodes: Vec<String>) -> Self {
        Self {
            name: name.to_owned(),
            nodes,
            default: true,
            max_time: Span::UNLIMITED,
            default_time: None,
            state: PartitionState::Up,
            def_mem: None,
            max_mem: None,
            min_nodes: 0,
            max_nodes: None,
            priority_tier: 1,
            preempt: Disposition::Off,
            preempt_grace: Span(0),
            priority_factor: 1,
            exclusive: false,
            hidden: false,
            root_only: false,
            allow_gids: Vec::new(),
            sharing: Sharing::default(),
            require_scope: false,
            require_reservation: false,
            allow_accounts: Vec::new(),
            deny_accounts: Vec::new(),
            allow_qos: Vec::new(),
            deny_qos: Vec::new(),
            qos: None,
            billing_weights: Vec::new(),
            lln: false,
            compact: false,
            gpu_pairing: false,
            gpu_mode: crate::gpu_mode::Rule::Legacy,
            def_cpu_per_gpu: None,
            over_time: None,
            preempt_gang: false,
        }
    }
}

/// `State` of a partition.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PartitionState {
    /// Accepts and starts jobs.
    #[default]
    Up,
    /// Accepts jobs but does not start them.
    Down,
    /// Starts queued jobs but accepts no new ones.
    Drain,
    /// Neither accepts nor starts jobs.
    Inactive,
}

impl PartitionState {
    /// True if new jobs may be submitted.
    #[must_use]
    pub const fn accepts(self) -> bool {
        matches!(self, Self::Up | Self::Down)
    }

    /// True if queued jobs may start.
    #[must_use]
    pub const fn starts(self) -> bool {
        matches!(self, Self::Up | Self::Drain)
    }
}

/// Live mutable partition configuration overrides applied by `scontrol update PartitionName=...`
/// and persisted in `State::part_overrides` (Format 7). Keeps `PartitionConfig` layout intact.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartitionOverride {
    /// `State=UP|DOWN|DRAIN|INACTIVE`.
    pub state: Option<PartitionState>,
    /// `MaxTime=<dur|INFINITE>`.
    pub max_time: Option<Span>,
    /// `DefaultTime=<dur|NONE>` (`Some(None)` clears it).
    pub default_time: Option<Option<Span>>,
    /// `MaxNodes=<u32|UNLIMITED>` (`Some(None)` clears it).
    pub max_nodes: Option<Option<u32>>,
    /// `MinNodes=<u32>`.
    pub min_nodes: Option<u32>,
    /// `Default=YES|NO`.
    pub default: Option<bool>,
    /// `Hidden=YES|NO`.
    pub hidden: Option<bool>,
    /// `PriorityTier=<u16>`.
    pub priority_tier: Option<u16>,
    /// `PriorityJobFactor=<u16>`.
    pub priority_factor: Option<u16>,
    /// `DefMemPerCPU` / `DefMemPerNode` (`Some(None)` clears it).
    pub def_mem: Option<Option<MemReq>>,
    /// `MaxMemPerCPU` / `MaxMemPerNode` (`Some(None)` clears it).
    pub max_mem: Option<Option<MemReq>>,
    /// `GraceTime=<u32>` seconds.
    pub grace_time: Option<Span>,
    /// `AllowAccounts=<csv|ALL>` (`Some([])` means `ALL`).
    pub allow_accounts: Option<Vec<String>>,
    /// `DenyAccounts=<csv>`.
    pub deny_accounts: Option<Vec<String>>,
    /// `AllowQos=<csv|ALL>` (`Some([])` means `ALL`).
    pub allow_qos: Option<Vec<String>>,
    /// `DenyQos=<csv>`.
    pub deny_qos: Option<Vec<String>>,
    /// `QOS=<name>` (`Some(None)` clears it).
    pub qos: Option<Option<String>>,
    /// `Nodes=<hostlist|ALL>` (`["ALL"]` expands to all configured nodes).
    pub nodes: Option<Vec<String>>,
    /// `OverSubscribe=YES|NO|EXCLUSIVE|FORCE[:N]`.
    pub exclusive: Option<bool>,
    /// `PreemptMode=OFF|CANCEL|REQUEUE|SUSPEND`.
    pub preempt: Option<Disposition>,
    /// `GANG` modifier in `PreemptMode`.
    pub preempt_gang: Option<bool>,
}

impl PartitionOverride {
    /// True if no mutable field is set.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.state.is_none()
            && self.max_time.is_none()
            && self.default_time.is_none()
            && self.max_nodes.is_none()
            && self.min_nodes.is_none()
            && self.default.is_none()
            && self.hidden.is_none()
            && self.priority_tier.is_none()
            && self.priority_factor.is_none()
            && self.def_mem.is_none()
            && self.max_mem.is_none()
            && self.grace_time.is_none()
            && self.allow_accounts.is_none()
            && self.deny_accounts.is_none()
            && self.allow_qos.is_none()
            && self.deny_qos.is_none()
            && self.qos.is_none()
            && self.nodes.is_none()
            && self.exclusive.is_none()
            && self.preempt.is_none()
            && self.preempt_gang.is_none()
    }

    /// Merges every populated field from `patch` into `self`.
    pub fn merge_from(&mut self, patch: &Self) {
        if let Some(v) = patch.state {
            self.state = Some(v);
        }
        if let Some(v) = patch.max_time {
            self.max_time = Some(v);
        }
        if let Some(v) = patch.default_time {
            self.default_time = Some(v);
        }
        if let Some(v) = patch.max_nodes {
            self.max_nodes = Some(v);
        }
        if let Some(v) = patch.min_nodes {
            self.min_nodes = Some(v);
        }
        if let Some(v) = patch.default {
            self.default = Some(v);
        }
        if let Some(v) = patch.hidden {
            self.hidden = Some(v);
        }
        if let Some(v) = patch.priority_tier {
            self.priority_tier = Some(v);
        }
        if let Some(v) = patch.priority_factor {
            self.priority_factor = Some(v);
        }
        if let Some(v) = patch.def_mem {
            self.def_mem = Some(v);
        }
        if let Some(v) = patch.max_mem {
            self.max_mem = Some(v);
        }
        if let Some(v) = patch.grace_time {
            self.grace_time = Some(v);
        }
        if let Some(v) = &patch.allow_accounts {
            self.allow_accounts = Some(v.clone());
        }
        if let Some(v) = &patch.deny_accounts {
            self.deny_accounts = Some(v.clone());
        }
        if let Some(v) = &patch.allow_qos {
            self.allow_qos = Some(v.clone());
        }
        if let Some(v) = &patch.deny_qos {
            self.deny_qos = Some(v.clone());
        }
        if let Some(v) = &patch.qos {
            self.qos = Some(v.clone());
        }
        if let Some(v) = &patch.nodes {
            self.nodes = Some(v.clone());
        }
        if let Some(v) = patch.exclusive {
            self.exclusive = Some(v);
        }
        if let Some(v) = patch.preempt {
            self.preempt = Some(v);
        }
        if let Some(v) = patch.preempt_gang {
            self.preempt_gang = Some(v);
        }
    }

    /// Applies every populated override field to `cfg`, resolving `["ALL"]` node lists against
    /// `all_nodes`.
    pub fn apply_to(&self, cfg: &mut PartitionConfig, all_nodes: &[String]) {
        let lower_nonempty = |raw: &str| -> Option<String> {
            match raw.trim().as_bytes() {
                [] => None,
                _ => Some(raw.trim().to_ascii_lowercase()),
            }
        };
        let lower_vec = |items: &[String]| -> Vec<String> {
            items.iter().filter_map(|s| lower_nonempty(s)).collect()
        };
        if let Some(v) = self.state {
            cfg.state = v;
        }
        if let Some(v) = self.max_time {
            cfg.max_time = v;
        }
        if let Some(v) = self.default_time {
            cfg.default_time = v;
        }
        if let Some(v) = self.max_nodes {
            cfg.max_nodes = v;
        }
        if let Some(v) = self.min_nodes {
            cfg.min_nodes = v;
        }
        if let Some(v) = self.default {
            cfg.default = v;
        }
        if let Some(v) = self.hidden {
            cfg.hidden = v;
        }
        if let Some(v) = self.priority_tier {
            cfg.priority_tier = v;
        }
        if let Some(v) = self.priority_factor {
            cfg.priority_factor = v;
        }
        if let Some(v) = self.def_mem {
            cfg.def_mem = v;
        }
        if let Some(v) = self.max_mem {
            cfg.max_mem = v;
        }
        if let Some(v) = self.grace_time {
            if cfg.sharing.spare {
                cfg.sharing.grace = v;
            } else {
                cfg.preempt_grace = v;
            }
        }
        if let Some(v) = &self.allow_accounts {
            cfg.allow_accounts = lower_vec(v);
        }
        if let Some(v) = &self.deny_accounts {
            cfg.allow_accounts.shrink_to_fit();
            cfg.deny_accounts = lower_vec(v);
        }
        if let Some(v) = &self.allow_qos {
            cfg.allow_qos = lower_vec(v);
        }
        if let Some(v) = &self.deny_qos {
            cfg.deny_qos = lower_vec(v);
        }
        if let Some(v) = &self.qos {
            cfg.qos = v.as_deref().and_then(lower_nonempty);
        }
        if let Some(v) = &self.nodes {
            if v.len() == 1 && v[0].eq_ignore_ascii_case("ALL") {
                cfg.nodes = all_nodes.to_vec();
            } else {
                cfg.nodes.clone_from(v);
            }
        }
        if let Some(v) = self.exclusive {
            cfg.exclusive = v;
        }
        if let Some(v) = self.preempt {
            cfg.preempt = v;
        }
        if let Some(v) = self.preempt_gang {
            cfg.preempt_gang = v;
        }
    }
}

/// The unit in which processors are handed out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SelectBy {
    /// Whole cores (`CR_Core`).
    #[default]
    Core,
    /// Hardware threads (`CR_CPU`).
    Cpu,
}

/// `EnforcePartLimits`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum EnforceLimits {
    /// Accept jobs over a partition limit and leave them pending.
    #[default]
    No,
    /// Reject a job that violates the limits of every requested partition.
    Any,
    /// Reject a job that violates the limits of any requested partition.
    All,
}

/// Weights of the priority factors. All zero means first come, first served.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PriorityWeights {
    /// `PriorityWeightAge`.
    pub age: u32,
    /// `PriorityWeightJobSize`.
    pub job_size: u32,
    /// `PriorityWeightPartition`.
    pub partition: u32,
    /// `PriorityWeightFairshare`.
    #[serde(skip_serializing_if = "crate::format::before_2")]
    pub fairshare: u32,
    /// `PriorityWeightQOS`.
    #[serde(skip_serializing_if = "crate::format::before_2")]
    pub qos: u32,
    /// `PriorityWeightAssoc`.
    #[serde(skip_serializing_if = "crate::format::before_2")]
    pub assoc: u32,
    /// `PriorityMaxAge`: waiting longer than this earns nothing more.
    pub max_age: Span,
    /// `PriorityFavorSmall`.
    pub favor_small: bool,
}

impl Default for PriorityWeights {
    fn default() -> Self {
        Self {
            age: 0,
            job_size: 0,
            partition: 0,
            fairshare: 0,
            qos: 0,
            assoc: 0,
            max_age: Span::from_mins(7 * 24 * 60),
            favor_small: false,
        }
    }
}

impl PriorityWeights {
    /// True if priorities never change with time.
    #[must_use]
    pub const fn is_fifo(&self) -> bool {
        self.age == 0 && self.fairshare == 0
    }
}

/// `CommitMode` in `purr.conf`: what the controller waits for before it speaks.
///
/// A crash of the controller loses nothing that anybody was told in any of them. They differ in
/// what a power cut can take, which is at most what was decided in the last few milliseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CommitMode {
    /// Answers and orders wait for the disk. A power cut loses nothing that anybody was told.
    #[default]
    Disk,
    /// Answers wait until the kernel has what they say, orders to nodes for the disk. A power
    /// cut can take the newest submissions with it, but never one that a node has started.
    Crash,
    /// The launch of a job does not wait for the disk either. After a power cut of the
    /// controller, a job that had just been started can be started once more, as a new attempt.
    Fast,
}

impl CommitMode {
    /// Its name in the configuration.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Disk => "disk",
            Self::Crash => "crash",
            Self::Fast => "fast",
        }
    }

    /// The mode of this name.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        let modes = [Self::Disk, Self::Crash, Self::Fast];
        (modes.into_iter()).find(|mode| mode.name().eq_ignore_ascii_case(name))
    }
}

/// Cluster-wide settings.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal flags (keep_events, requeue, select_memory, kill_invalid_dep, allow_zero_lic, lln, pack_nodes, one_task_per_core, enable_user_top, allow_spec_resources_usage, spec_cores_first, scron_enabled, reclaim_licenses, preempt_gang)
pub struct Params {
    /// `FirstJobId`.
    pub first_job: u32,
    /// `MaxJobCount`.
    pub max_jobs: u32,
    /// `MaxArraySize`: one more than the largest task index.
    pub max_array: u32,
    /// `MinJobAge`: how long finished jobs stay visible to `squeue` and `scontrol`.
    pub min_job_age: Span,
    /// `KeepHistory` in `purr.conf`: for how long the records of finished jobs are kept, for
    /// ever if absent.
    pub keep_history: Option<Span>,
    /// Retain retired event segments in a separate private replay archive.
    #[serde(skip_serializing_if = "crate::format::before_4")]
    pub keep_events: bool,
    /// Number of children per launch relay, zero for direct delivery.
    #[serde(skip_serializing_if = "crate::format::before_4")]
    pub launch_tree: u8,
    /// `KillWait`: time between SIGTERM and SIGKILL.
    pub kill_wait: Span,
    /// `OverTimeLimit`.
    pub over_time: Span,
    /// `SlurmdTimeout`: how long a silent node is given before it is `DOWN`.
    pub node_timeout: Span,
    /// `ReturnToService`.
    pub return_to_service: u8,
    /// `JobRequeue`.
    pub requeue: bool,
    /// Preemption is opt-in, independently of spare partitions.
    #[serde(skip_serializing_if = "crate::format::before_3")]
    pub preempt_type: PreemptType,
    /// Default action for a partition or QOS.
    #[serde(skip_serializing_if = "crate::format::before_3")]
    pub preempt_mode: Disposition,
    /// How long an attempt is protected after launch.
    #[serde(skip_serializing_if = "crate::format::before_3")]
    pub preempt_exempt: Span,
    /// `MaxBatchRequeue`: consecutive automatic retries before an administrator must release it.
    pub max_requeue: u32,
    /// `RequeueExit`: batch exit codes to try again.
    #[serde(skip_serializing_if = "crate::format::before_3")]
    pub requeue_exit: Vec<u8>,
    /// `RequeueExitHold`: batch exit codes requiring the user's release.
    #[serde(skip_serializing_if = "crate::format::before_3")]
    pub requeue_exit_hold: Vec<u8>,
    /// `EnforcePartLimits`.
    pub enforce: EnforceLimits,
    /// `SelectTypeParameters`: cores or threads.
    pub select: SelectBy,
    /// `SelectTypeParameters`: whether memory is a scheduled resource.
    pub select_memory: bool,
    /// Cluster-wide `DefMemPerCPU` or `DefMemPerNode`.
    pub def_mem: Option<MemReq>,
    /// Cluster-wide `MaxMemPerCPU` or `MaxMemPerNode`.
    pub max_mem: Option<MemReq>,
    /// How many blocked jobs get a planned start (`bf_max_job_test`).
    pub reserve_depth: u32,
    /// Priority factors.
    pub weights: PriorityWeights,
    /// `kill_invalid_depend`: cancel jobs whose dependency can never be met.
    pub kill_invalid_dep: bool,
    /// Extra user ids with operator rights (`SlurmUser`).
    pub operators: Vec<u32>,
    /// Settings the node daemon needs.
    pub node: NodeParams,
    /// `LendAfter`: a job lends GPU memory only once it has run for this long. Before that, what
    /// it has used says little about what it is going to use.
    pub lend_after: Span,
    /// `PrologSlurmctld`.
    pub ctld_prolog: Vec<String>,
    /// `EpilogSlurmctld`.
    pub ctld_epilog: Vec<String>,
    /// Accounts, priority and fair share.
    #[serde(skip_serializing_if = "crate::format::before_2")]
    pub accounting: Policy,
    /// `Licenses`: names and how many of each.
    #[serde(skip_serializing_if = "crate::format::before_3")]
    pub licenses: Vec<(String, u32)>,
    /// `SchedulerParameters=allow_zero_lic`: a job may ask for more licences than there are,
    /// and waits.
    #[serde(skip_serializing_if = "crate::format::before_3")]
    pub allow_zero_lic: bool,
    /// `SchedulerParameters=max_switch_wait`: the longest a job waits for few switches.
    #[serde(skip_serializing_if = "crate::format::before_3")]
    pub max_switch_wait: Span,
    /// `SelectTypeParameters=CR_LLN`: the least loaded nodes first, in every partition.
    #[serde(skip_serializing_if = "crate::format::before_3")]
    pub lln: bool,
    /// `SelectTypeParameters=CR_Pack_Nodes`: tasks fill one node before the next.
    #[serde(skip_serializing_if = "crate::format::before_3")]
    pub pack_nodes: bool,
    /// `SelectTypeParameters=CR_ONE_TASK_PER_CORE`: a task takes whole cores.
    #[serde(skip_serializing_if = "crate::format::before_3")]
    pub one_task_per_core: bool,
    /// The plugins of the site, in the order in which they are asked.
    #[serde(skip_serializing_if = "crate::format::before_3")]
    pub plugins: Vec<Plugin>,
    /// Shared power, storage and fabric capacity by site domain.
    #[serde(skip_serializing_if = "crate::format::before_3")]
    pub budgets: Vec<crate::budget::Domain>,
    /// Optional internal scheduling credit prices and per-user allowance.
    #[serde(skip_serializing_if = "crate::format::before_4")]
    pub market: Option<crate::credits::Market>,
    /// Optional federated queue membership, never the signing key.
    #[serde(skip_serializing_if = "crate::format::before_4")]
    pub federation: Option<crate::federation::Policy>,
    /// `UndoWindow` in `purr.conf`. Without one, retention alone limits undo.
    #[serde(deserialize_with = "crate::format::since_3")]
    #[serde(skip_serializing_if = "crate::format::before_3")]
    pub undo_window: Option<Span>,
    /// Allow job owners to reorder their own pending jobs with scontrol top.
    #[serde(
        deserialize_with = "crate::format::since_4",
        skip_serializing_if = "crate::format::before_4"
    )]
    pub enable_user_top: bool,
    /// Permit a job to override each allocated node's site reservation.
    #[serde(
        deserialize_with = "crate::format::since_5",
        skip_serializing_if = "crate::format::before_5"
    )]
    pub allow_spec_resources_usage: bool,
    /// Pick the lowest numbered cores first when no explicit list applies.
    #[serde(
        deserialize_with = "crate::format::since_5",
        skip_serializing_if = "crate::format::before_5"
    )]
    pub spec_cores_first: bool,
    /// Trusted controller-local notification program. Unset disables job mail.
    #[serde(
        deserialize_with = "crate::format::since_5",
        skip_serializing_if = "crate::format::before_5"
    )]
    pub mail_program: Option<String>,
    /// Domain appended to local recipients at submission.
    #[serde(
        deserialize_with = "crate::format::since_5",
        skip_serializing_if = "crate::format::before_5"
    )]
    pub mail_domain: Option<String>,
    /// Cluster-wide `DefCpuPerGPU`.
    #[serde(
        deserialize_with = "crate::format::since_6",
        skip_serializing_if = "crate::format::before_6"
    )]
    pub def_cpu_per_gpu: Option<u32>,
    /// Enable `scrontab` recurring job scheduling.
    #[serde(
        deserialize_with = "crate::format::since_6",
        skip_serializing_if = "crate::format::before_6"
    )]
    pub scron_enabled: bool,
    /// Reclaim unused dynamic license counts from accounting resources.
    #[serde(
        deserialize_with = "crate::format::since_6",
        skip_serializing_if = "crate::format::before_6"
    )]
    pub reclaim_licenses: bool,
    /// Enable gang time-slicing alongside preemption cluster-wide.
    #[serde(
        deserialize_with = "crate::format::since_6",
        skip_serializing_if = "crate::format::before_6"
    )]
    pub preempt_gang: bool,
    /// Duration of each gang-scheduler time slice (`SchedulerTimeSlice`).
    #[serde(
        deserialize_with = "crate::format::since_6",
        skip_serializing_if = "crate::format::before_6"
    )]
    pub scheduler_time_slice: Span,
}

impl Params {
    /// Named pools for normal licences and configured admission budgets.
    #[must_use]
    pub fn pools(&self) -> Vec<(String, u32)> {
        let extra = self
            .budgets
            .iter()
            .flat_map(crate::budget::Domain::capacities);
        let memory = self
            .node
            .memory_pools
            .iter()
            .map(|p| (p.key(), p.capacity_mib));
        self.licenses
            .iter()
            .cloned()
            .chain(extra)
            .chain(memory)
            .collect()
    }
}

impl Default for Params {
    fn default() -> Self {
        Self {
            first_job: 1,
            max_jobs: 10_000,
            max_array: 1001,
            min_job_age: Span::from_secs(300),
            keep_history: None,
            keep_events: false,
            launch_tree: 0,
            kill_wait: Span::from_secs(30),
            over_time: Span(0),
            node_timeout: Span::from_secs(300),
            return_to_service: 0,
            requeue: true,
            max_requeue: 5,
            requeue_exit: Vec::new(),
            requeue_exit_hold: Vec::new(),
            enforce: EnforceLimits::No,
            select: SelectBy::Core,
            select_memory: true,
            def_mem: None,
            max_mem: None,
            preempt_type: PreemptType::None,
            preempt_mode: Disposition::Off,
            preempt_exempt: Span(0),
            reserve_depth: 100,
            weights: PriorityWeights::default(),
            kill_invalid_dep: false,
            operators: Vec::new(),
            node: NodeParams::default(),
            lend_after: Span::from_mins(5),
            ctld_prolog: Vec::new(),
            ctld_epilog: Vec::new(),
            accounting: Policy::default(),
            licenses: Vec::new(),
            allow_zero_lic: false,
            max_switch_wait: Span::from_secs(300),
            lln: false,
            pack_nodes: false,
            one_task_per_core: false,
            plugins: Vec::new(),
            budgets: Vec::new(),
            market: None,
            federation: None,
            undo_window: None,
            enable_user_top: false,
            allow_spec_resources_usage: false,
            spec_cores_first: false,
            mail_program: None,
            mail_domain: None,
            def_cpu_per_gpu: None,
            scron_enabled: false,
            reclaim_licenses: false,
            preempt_gang: false,
            scheduler_time_slice: Span(0),
        }
    }
}

/// Private temporary directories shared by a job's steps on one node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal flags (auto_base, shm, var_tmp)
pub struct PrivateTmp {
    /// Where to construct the private tmpfs. Defaults to the run's spool directory.
    pub base: Option<String>,
    /// Create a missing configured base directory on the node.
    pub auto_base: bool,
    /// Mount a private /dev/shm alongside /tmp.
    pub shm: bool,
    /// Also mount a private /var/tmp.
    pub var_tmp: bool,
}

impl Default for PrivateTmp {
    fn default() -> Self {
        Self {
            base: None,
            auto_base: false,
            shm: true,
            var_tmp: false,
        }
    }
}

/// Settings the controller passes to every node daemon when it registers.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal flags (constrain_cores, constrain_ram, constrain_swap, constrain_devices, enforce_shards, gpu_pairing, balance_fabric, learn_power, trace_phases, require_tenant)
pub struct NodeParams {
    /// `ConstrainCores`.
    pub constrain_cores: bool,
    /// `ConstrainRAMSpace`.
    pub constrain_ram: bool,
    /// `ConstrainSwapSpace`.
    pub constrain_swap: bool,
    /// `ConstrainDevices`.
    pub constrain_devices: bool,
    /// `AllowedRAMSpace`, percent.
    pub allowed_ram_percent: f32,
    /// `AllowedSwapSpace`, percent.
    pub allowed_swap_percent: f32,
    /// `KillWait`. Copied from [`Params`] by the controller.
    pub kill_wait: Span,
    /// `OverTimeLimit`: how far a job may exceed its limit. Copied from [`Params`] as well.
    pub over_time: Span,
    /// `JobAcctGatherFrequency`.
    pub sample_every: Span,
    /// `Prolog`, run as root on the node before the job.
    pub prolog: Vec<String>,
    /// `Epilog`, run as root on the node after the job.
    pub epilog: Vec<String>,
    /// `TaskProlog`.
    pub task_prolog: Option<String>,
    /// `TaskEpilog`.
    pub task_epilog: Option<String>,
    /// `HealthCheckProgram`, run as root on each node when it joins and from then on every
    /// `HealthCheckInterval`, if that is not zero.
    pub health_check: Option<String>,
    /// See `health_check`.
    pub health_every: Span,
    /// `UnkillableStepTimeout`.
    pub unkillable_after: Span,
    /// End jobs that use more GPU memory than their shards allow.
    pub enforce_shards: bool,
    /// `SpareBelow`: a guest computes on a GPU only while its owners use less than this percentage
    /// of it.
    pub spare_below: u8,
    /// `SpareMargin`: memory in MB that stays free on a GPU whose memory is lent.
    pub spare_margin_mb: u64,
    /// `GpuMeter`: a program of the site's own that measures the GPUs instead of ours.
    pub gpu_meter: Option<String>,
    /// The plugins that are asked on the nodes. Copied from [`Params`] by the configuration.
    #[serde(skip_serializing_if = "crate::format::before_3")]
    pub plugins: Vec<Plugin>,
    /// Job-specific mount namespace, if enabled by the administrator.
    #[serde(deserialize_with = "crate::format::since_3")]
    #[serde(skip_serializing_if = "crate::format::before_3")]
    pub private_tmp: Option<PrivateTmp>,
    /// Native node qualification and runtime probes.
    #[serde(deserialize_with = "crate::format::since_4")]
    #[serde(skip_serializing_if = "crate::format::before_4")]
    pub soak: Option<Box<crate::soak::Policy>>,
    /// Send attributable GPU pressure to a controller that uses it.
    #[serde(deserialize_with = "crate::format::since_4")]
    #[serde(skip_serializing_if = "crate::format::before_4")]
    pub gpu_pairing: bool,
    /// Site-controlled hardware profiles, available only on exclusive partitions.
    #[serde(deserialize_with = "crate::format::since_4")]
    #[serde(skip_serializing_if = "crate::format::before_4")]
    pub hardware: Vec<crate::equipment::Profile>,
    /// Site-supplied live measurements for placement.
    #[serde(deserialize_with = "crate::format::since_4")]
    #[serde(skip_serializing_if = "crate::format::before_4")]
    pub placement_meter: Option<String>,
    /// Rank nodes by active link reservations, even without a live meter.
    #[serde(deserialize_with = "crate::format::since_4")]
    #[serde(skip_serializing_if = "crate::format::before_4")]
    pub balance_fabric: bool,
    /// Fit exclusive requests using completed workloads' peak node power.
    #[serde(deserialize_with = "crate::format::since_4")]
    #[serde(skip_serializing_if = "crate::format::before_4")]
    pub learn_power: bool,
    /// Opt-in partition confinement. Public views omit local paths.
    #[serde(deserialize_with = "crate::format::since_4")]
    #[serde(skip_serializing_if = "crate::format::before_4")]
    pub tenants: Vec<crate::tenant::Policy>,
    /// Collect bounded phase measurements for each attempt.
    #[serde(deserialize_with = "crate::format::since_4")]
    #[serde(skip_serializing_if = "crate::format::before_4")]
    pub trace_phases: bool,
    /// Optional thresholds for live straggler warnings.
    #[serde(deserialize_with = "crate::format::since_4")]
    #[serde(skip_serializing_if = "crate::format::before_4")]
    pub slow: crate::work::Thresholds,
    /// Managed pools for independent node-side admission.
    #[serde(deserialize_with = "crate::format::since_4")]
    #[serde(skip_serializing_if = "crate::format::before_4")]
    pub gpu_pools: std::collections::BTreeMap<String, crate::gpu_mode::Pool>,
    /// Every partition requires a protected workload identity.
    #[serde(
        deserialize_with = "crate::format::since_4",
        skip_serializing_if = "crate::format::before_4"
    )]
    pub require_tenant: bool,
    /// Memory fabrics shared by exclusive hardware profiles.
    #[serde(
        deserialize_with = "crate::format::since_5",
        skip_serializing_if = "crate::format::before_5"
    )]
    pub memory_pools: Vec<crate::equipment::MemoryPool>,
    /// Resolved per-node specialization policy for independent launch checks.
    #[serde(
        deserialize_with = "crate::format::since_5",
        skip_serializing_if = "crate::format::before_5"
    )]
    pub specialization: Option<crate::specialization::Policy>,
    /// Explicit operator-installed program on the compute host.
    #[serde(
        deserialize_with = "crate::format::since_5",
        skip_serializing_if = "crate::format::before_5"
    )]
    pub reboot_program: Option<String>,
    /// Seconds to allow for a changed boot and its health check.
    #[serde(
        deserialize_with = "crate::format::since_5",
        skip_serializing_if = "crate::format::before_5"
    )]
    pub resume_timeout: Option<u32>,
    /// Whole-node cleanup policies indexed by physical node name.
    #[serde(
        deserialize_with = "crate::format::since_5",
        skip_serializing_if = "crate::format::before_5"
    )]
    pub gpu_scrub: std::collections::BTreeMap<String, crate::gpu_scrub::Policy>,
    /// Absolute path of the trusted, site-enabled rootless OCI runtime.
    #[serde(
        deserialize_with = "crate::format::since_5",
        skip_serializing_if = "crate::format::before_5"
    )]
    pub oci_runtime: Option<String>,
    /// Per-partition `OverTimeLimit` overrides passed to nodes.
    #[serde(
        deserialize_with = "crate::format::since_6",
        skip_serializing_if = "crate::format::before_6"
    )]
    pub part_over_time: std::collections::BTreeMap<String, Span>,
    /// Optional minimum delay between SIGTERM and SIGKILL in the shepherd.
    /// `None` preserves the historical 5-second floor.
    #[serde(
        deserialize_with = "crate::format::since_7",
        skip_serializing_if = "crate::format::before_7"
    )]
    pub shepherd_grace_floor: Option<Span>,
}

impl Default for NodeParams {
    fn default() -> Self {
        Self {
            constrain_cores: false,
            constrain_ram: false,
            constrain_swap: false,
            constrain_devices: false,
            allowed_ram_percent: 100.0,
            allowed_swap_percent: 0.0,
            kill_wait: Span::from_secs(30),
            over_time: Span(0),
            sample_every: Span::from_secs(30),
            prolog: Vec::new(),
            epilog: Vec::new(),
            task_prolog: None,
            task_epilog: None,
            health_check: None,
            health_every: Span(0),
            unkillable_after: Span::from_secs(60),
            enforce_shards: false,
            spare_below: 20,
            spare_margin_mb: 4096,
            gpu_meter: None,
            plugins: Vec::new(),
            private_tmp: None,
            soak: None,
            gpu_pairing: false,
            hardware: Vec::new(),
            placement_meter: None,
            balance_fabric: false,
            learn_power: false,
            tenants: Vec::new(),
            trace_phases: false,
            slow: crate::work::Thresholds::default(),
            gpu_pools: std::collections::BTreeMap::new(),
            require_tenant: false,
            memory_pools: Vec::new(),
            specialization: None,
            reboot_program: None,
            resume_timeout: None,
            gpu_scrub: std::collections::BTreeMap::new(),
            oci_runtime: None,
            part_over_time: std::collections::BTreeMap::new(),
            shepherd_grace_floor: None,
        }
    }
}
