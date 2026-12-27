//! What the configuration files say about the cluster.
//!
//! Everything here refers to nodes, partitions and resources by name. The state
//! machine maps names to stable indices, so reordering a configuration file does
//! not disturb running jobs.

use serde::{Deserialize, Serialize};

use crate::acct::Policy;
use crate::spec::{MemReq, Resources};
use crate::time::Span;

/// A complete cluster configuration.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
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
}

/// One node.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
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
}

impl NodeConfig {
    /// A node with the given size and no special resources.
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
        }
    }

    /// Physical cores in the node.
    pub fn cores(&self) -> u32 {
        u32::from(self.sockets) * u32::from(self.cores_per_socket)
    }

    /// Hardware threads in the node, which is what Slurm calls CPUs.
    pub fn cpus(&self) -> u32 {
        self.cores() * u32::from(self.threads_per_core)
    }

    /// Says what the positions in a [`crate::job::NodeAlloc`] mean on this node. An allocation
    /// that was made under another layout makes no sense here.
    pub fn layout(&self, select: SelectBy) -> String {
        use std::fmt::Write;
        let by = match select {
            SelectBy::Core => "core",
            SelectBy::Cpu => "cpu",
        };
        let mut out = format!("{}x{} by {by}", self.cores(), self.threads_per_core);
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
}

/// One partition.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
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
    pub allow_accounts: Vec<String>,
    /// `DenyAccounts`, which `AllowAccounts` silences.
    pub deny_accounts: Vec<String>,
    /// `AllowQos`; empty means all.
    pub allow_qos: Vec<String>,
    /// `DenyQos`, which `AllowQos` silences.
    pub deny_qos: Vec<String>,
    /// `QOS`, whose limits hold for every job of the partition.
    pub qos: Option<String>,
    /// `TRESBillingWeights`: what a unit of each resource is billed, in units of 2^-32, so
    /// that the usual weights such as 0.25 for a GiB of memory are exact. Memory is in MB.
    /// If there are none, processors are billed.
    pub billing_weights: Vec<(String, u64)>,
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
    pub const fn lends(&self, res: &Resources) -> bool {
        self.lend && !res.exclusive
    }
}

impl PartitionConfig {
    /// A partition with Slurm's defaults.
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
    pub const fn accepts(self) -> bool {
        matches!(self, Self::Up | Self::Down)
    }

    /// True if queued jobs may start.
    pub const fn starts(self) -> bool {
        matches!(self, Self::Up | Self::Drain)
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
    pub fairshare: u32,
    /// `PriorityWeightQOS`.
    pub qos: u32,
    /// `PriorityWeightAssoc`.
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
    pub const fn is_fifo(&self) -> bool {
        self.age == 0 && self.fairshare == 0
    }
}

/// Cluster-wide settings.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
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
    /// `MaxBatchRequeue`: failed launches before a job is held.
    pub max_requeue: u32,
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
    pub accounting: Policy,
}

impl Default for Params {
    fn default() -> Self {
        Self {
            first_job: 1,
            max_jobs: 10_000,
            max_array: 1001,
            min_job_age: Span::from_secs(300),
            keep_history: None,
            kill_wait: Span::from_secs(30),
            over_time: Span(0),
            node_timeout: Span::from_secs(300),
            return_to_service: 0,
            requeue: true,
            max_requeue: 5,
            enforce: EnforceLimits::No,
            select: SelectBy::Core,
            select_memory: true,
            def_mem: None,
            max_mem: None,
            reserve_depth: 100,
            weights: PriorityWeights::default(),
            kill_invalid_dep: false,
            operators: Vec::new(),
            node: NodeParams::default(),
            lend_after: Span::from_mins(5),
            ctld_prolog: Vec::new(),
            ctld_epilog: Vec::new(),
            accounting: Policy::default(),
        }
    }
}

/// Settings the controller passes to every node daemon when it registers.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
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
        }
    }
}
