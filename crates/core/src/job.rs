//! The controller's record of a job.
// GUARDRAIL-ALLOW(DESIGN-PARSE-DONT-VALIDATE): owner=API-DESIGN reason=distinct types check emptiness of unrelated slices and bitsets

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::acct::Exceeded;
use crate::bits::BitSet;
use crate::ids::{GresIdx, JobId, NodeIdx, PartIdx, Run};
use crate::spec::JobSpec;
use crate::time::{Span, Time};

/// Slurm's base job states.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub enum JobState {
    /// Waiting.
    #[default]
    Pending,
    /// Holding an allocation.
    Running,
    /// Holding an allocation with its processes stopped.
    Suspended,
    /// Ended with exit code zero.
    Completed,
    /// Ended by a user or an administrator.
    Cancelled,
    /// Ended with a non-zero exit code.
    Failed,
    /// Ended by its time limit.
    Timeout,
    /// Ended because a node failed.
    NodeFail,
    /// Ended to make room for another job.
    Preempted,
    /// Ended because a node could not be prepared.
    BootFail,
    /// Ended because its deadline passed.
    Deadline,
    /// Ended by the kernel for using too much memory.
    OutOfMemory,
}

impl JobState {
    /// Every state, in the order Slurm numbers them.
    pub const ALL: [Self; 12] = [
        Self::Pending,
        Self::Running,
        Self::Suspended,
        Self::Completed,
        Self::Cancelled,
        Self::Failed,
        Self::Timeout,
        Self::NodeFail,
        Self::Preempted,
        Self::BootFail,
        Self::Deadline,
        Self::OutOfMemory,
    ];

    /// True once the job can no longer run.
    #[must_use]
    pub const fn is_final(self) -> bool {
        !matches!(self, Self::Pending | Self::Running | Self::Suspended)
    }

    /// True if a job that ended like this ran to an end of its own, good or bad. Others were
    /// cancelled or lost, and the same job is worth another try.
    #[must_use]
    pub const fn is_result(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Timeout | Self::OutOfMemory | Self::Deadline
        )
    }

    /// The long name, for example `RUNNING`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Pending => "PENDING",
            Self::Running => "RUNNING",
            Self::Suspended => "SUSPENDED",
            Self::Completed => "COMPLETED",
            Self::Cancelled => "CANCELLED",
            Self::Failed => "FAILED",
            Self::Timeout => "TIMEOUT",
            Self::NodeFail => "NODE_FAIL",
            Self::Preempted => "PREEMPTED",
            Self::BootFail => "BOOT_FAIL",
            Self::Deadline => "DEADLINE",
            Self::OutOfMemory => "OUT_OF_MEMORY",
        }
    }

    /// The short code, for example `R`.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Pending => "PD",
            Self::Running => "R",
            Self::Suspended => "S",
            Self::Completed => "CD",
            Self::Cancelled => "CA",
            Self::Failed => "F",
            Self::Timeout => "TO",
            Self::NodeFail => "NF",
            Self::Preempted => "PR",
            Self::BootFail => "BF",
            Self::Deadline => "DL",
            Self::OutOfMemory => "OOM",
        }
    }
}

/// Why a job is waiting, or why it ended.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Reason {
    /// Nothing to report.
    #[default]
    None,
    /// Jobs ahead of it are waiting too.
    Priority,
    /// Waiting for resources.
    Resources,
    /// Waiting for another job.
    Dependency,
    /// The job it depends on can no longer satisfy the dependency.
    DependencyNeverSatisfied,
    /// Waiting for its begin time.
    BeginTime,
    /// Held by its owner.
    JobHeldUser,
    /// Held by an administrator.
    JobHeldAdmin,
    /// Its partition is down.
    PartitionDown,
    /// Its partition is inactive.
    PartitionInactive,
    /// Its time limit is above the partition's.
    PartitionTimeLimit,
    /// It asks for more or fewer nodes than the partition allows.
    PartitionNodeLimit,
    /// Too many of the nodes that could run it are down, drained or not responding.
    ReqNodeNotAvail,
    /// Its array already runs as many tasks as it may.
    JobArrayTaskLimit,
    /// It was requeued after failing to launch too often.
    JobLaunchFailure,
    /// It reached the limit on automatic retries.
    JobRequeuedHeld,
    /// Exit code other than zero.
    NonZeroExitCode,
    /// Killed by a signal.
    RaisedSignal,
    /// Reached its time limit.
    TimeLimit,
    /// Exceeded its memory limit.
    OutOfMemory,
    /// Its node failed.
    NodeDown,
    /// The client that owned it went away.
    ClientGone,
    /// It asks for more memory per node than the partition allows.
    MaxMemPerLimit,
    /// It left its GPUs unused for longer than its partition allows.
    InactiveLimit,
    /// Too many jobs of its scope have failed in the same way.
    ScopeStopped,
    /// Its scope is over.
    ScopeEnded,
    /// Its reservation has not begun yet, or there is not enough left of it.
    Reservation,
    /// Its reservation no longer exists.
    ReservationDeleted,
    /// Nodes that it needs are kept for a reservation that it is not in.
    NodesReserved,
    /// A limit of an association or a QOS.
    Limit(Exceeded),
    /// Its partition does not take jobs of its account.
    AccountNotAllowed,
    /// Its partition does not take jobs of its QOS.
    QosNotAllowed,
    /// Its fair share is below `UsageThreshold` of its QOS.
    QosUsageThreshold,
    /// Its association no longer exists.
    InvalidAccount,
    /// Its QOS no longer exists.
    InvalidQos,
    /// Other jobs hold the licences that it needs, or are going to before it could have them.
    Licenses,
    /// No time remains to run the job for its requested duration.
    Deadline,
}

impl Reason {
    /// True for what the scheduler says about the jobs in its queue: nothing but room on nodes,
    /// or licences, is missing.
    #[must_use]
    pub const fn is_for_nodes(self) -> bool {
        matches!(self, Self::Priority | Self::Resources | Self::Licenses)
            || self.is_for_absent_nodes()
    }

    /// How far a job is from its start that waits for this, compared with other reasons. One
    /// that could run in several partitions waits for what is the least.
    pub(crate) const fn distance(self) -> u8 {
        match self {
            Self::Resources => 0,
            Self::Priority | Self::Licenses => 1,
            Self::JobArrayTaskLimit | Self::Limit(_) | Self::QosUsageThreshold => 2,
            Self::Reservation => 3,
            Self::NodesReserved => 4,
            Self::ReqNodeNotAvail => 5,
            // Something about the partition itself or non-scheduling state.
            Self::None
            | Self::Dependency
            | Self::DependencyNeverSatisfied
            | Self::BeginTime
            | Self::JobHeldUser
            | Self::JobHeldAdmin
            | Self::PartitionDown
            | Self::PartitionInactive
            | Self::PartitionTimeLimit
            | Self::PartitionNodeLimit
            | Self::JobLaunchFailure
            | Self::JobRequeuedHeld
            | Self::NonZeroExitCode
            | Self::RaisedSignal
            | Self::TimeLimit
            | Self::OutOfMemory
            | Self::NodeDown
            | Self::ClientGone
            | Self::MaxMemPerLimit
            | Self::InactiveLimit
            | Self::ScopeStopped
            | Self::ScopeEnded
            | Self::ReservationDeleted
            | Self::AccountNotAllowed
            | Self::QosNotAllowed
            | Self::InvalidAccount
            | Self::InvalidQos
            | Self::Deadline => 6,
        }
    }

    /// True if there would be no room even if nothing ran: nodes are out of service, or kept
    /// for others.
    #[must_use]
    pub const fn is_for_absent_nodes(self) -> bool {
        matches!(self, Self::ReqNodeNotAvail | Self::NodesReserved)
    }

    /// The name Slurm prints.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "None",
            Self::Priority => "Priority",
            Self::Resources => "Resources",
            Self::Dependency => "Dependency",
            Self::DependencyNeverSatisfied => "DependencyNeverSatisfied",
            Self::BeginTime => "BeginTime",
            Self::JobHeldUser => "JobHeldUser",
            Self::JobHeldAdmin => "JobHeldAdmin",
            Self::PartitionDown => "PartitionDown",
            Self::PartitionInactive => "PartitionInactive",
            Self::PartitionTimeLimit => "PartitionTimeLimit",
            Self::PartitionNodeLimit => "PartitionNodeLimit",
            Self::ReqNodeNotAvail | Self::NodesReserved => "ReqNodeNotAvail",
            Self::JobArrayTaskLimit => "JobArrayTaskLimit",
            Self::JobLaunchFailure => "JobLaunchFailure",
            Self::JobRequeuedHeld => "JobHoldMaxRequeue",
            Self::NonZeroExitCode => "NonZeroExitCode",
            Self::RaisedSignal => "RaisedSignal",
            Self::TimeLimit => "TimeLimit",
            Self::OutOfMemory => "OutOfMemory",
            Self::NodeDown => "NodeDown",
            Self::ClientGone => "ClientGone",
            Self::MaxMemPerLimit => "MaxMemPerLimit",
            Self::InactiveLimit => "InactiveLimit",
            Self::ScopeStopped => "ScopeStopped",
            Self::ScopeEnded => "ScopeEnded",
            Self::Reservation => "Reservation",
            Self::ReservationDeleted => "ReservationDeleted",
            Self::Limit(limit) => limit.name(),
            // What Slurm says where a partition refuses an account.
            Self::AccountNotAllowed => "PartitionConfig",
            Self::QosNotAllowed => "QOSNotAllowed",
            Self::QosUsageThreshold => "QOSUsageThreshold",
            Self::InvalidAccount => "InvalidAccount",
            Self::InvalidQos => "InvalidQOS",
            Self::Licenses => "Licenses",
            Self::Deadline => "DeadLine",
        }
    }
}

/// Who put a job on hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Hold {
    /// The owner, who may also release it.
    User,
    /// An administrator; only an administrator may release it.
    Admin,
    /// The batch script matched `RequeueExitHold`. Its owner may release it.
    SpecialExit,
}

/// How a process ended.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Exit {
    /// Exit code, 0 to 255.
    pub code: u8,
    /// Terminating signal, or zero.
    pub signal: u8,
}

impl Exit {
    /// True for exit code zero and no signal.
    #[must_use]
    pub const fn success(self) -> bool {
        self.code == 0 && self.signal == 0
    }

    /// The worse of two results, as Slurm combines tasks: the higher signal, then the
    /// higher code.
    #[must_use]
    pub fn worst(self, other: Self) -> Self {
        if (other.signal, other.code) > (self.signal, self.code) {
            other
        } else {
            self
        }
    }
}

mod measurements;

pub use measurements::{Energy, GpuSamples, Measurements, MemorySamples, Oom, Throttling};

/// Resources a job or step actually used.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// User CPU time in microseconds.
    pub user_us: u64,
    /// System CPU time in microseconds.
    pub sys_us: u64,
    /// Peak resident memory in KB: the larger of the sampled total and the
    /// kernel's maximum for any one process.
    pub max_rss_kb: u64,
    /// Peak of the cgroup's memory counter in KB, which includes the page cache.
    pub mem_peak_kb: u64,
    /// Bytes read.
    pub read_bytes: u64,
    /// Bytes written.
    pub write_bytes: u64,
    /// Peak GPU memory in MB, where it could be measured.
    pub gpu_mem_mb: u64,
    /// GPU time in microseconds: how long its kernels ran, summed over its GPUs.
    pub gpu_us: u64,
    /// How long heat or a power limit slowed one of its GPUs down, in microseconds.
    pub gpu_slowed_us: u64,
    /// The clock of its GPUs in MHz while its kernels ran, on average; zero if unknown.
    pub gpu_mhz: u32,
    /// Additional measured fields, absent in pre-version-4 records.
    #[serde(
        deserialize_with = "crate::format::since_4",
        skip_serializing_if = "crate::format::before_4"
    )]
    pub measurements: Option<Measurements>,
}

impl Usage {
    /// Combines the usage of two parts of a job that ran side by side.
    #[must_use]
    pub fn plus(self, o: Self) -> Self {
        // Each counts for as long as it computed, and not at all if its clock is not known.
        let weight = |u: Self| {
            if u.gpu_mhz == 0 {
                0
            } else {
                u128::from(u.gpu_us)
            }
        };
        let clocks = u128::from(self.gpu_mhz) * weight(self) + u128::from(o.gpu_mhz) * weight(o);
        let mhz = clocks.checked_div(weight(self) + weight(o));
        Self {
            user_us: self.user_us.saturating_add(o.user_us),
            sys_us: self.sys_us.saturating_add(o.sys_us),
            max_rss_kb: self.max_rss_kb.max(o.max_rss_kb),
            mem_peak_kb: self.mem_peak_kb.max(o.mem_peak_kb),
            read_bytes: self.read_bytes.saturating_add(o.read_bytes),
            write_bytes: self.write_bytes.saturating_add(o.write_bytes),
            gpu_mem_mb: self.gpu_mem_mb.max(o.gpu_mem_mb),
            gpu_us: self.gpu_us.saturating_add(o.gpu_us),
            gpu_slowed_us: self.gpu_slowed_us.max(o.gpu_slowed_us),
            gpu_mhz: mhz.map_or(self.gpu_mhz.max(o.gpu_mhz), |mhz| mhz as u32),
            measurements: measurements::combine(
                self.measurements,
                o.measurements,
                Measurements::plus,
            ),
        }
    }
}

/// The end of what a job wrote to its output.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tail {
    /// The last bytes, from the beginning of a line if there is one.
    pub text: Vec<u8>,
    /// How long the whole output is.
    pub bytes: u64,
}

/// What a node is, as far as it decides how fast a job runs there.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Machine {
    /// Its processor.
    pub cpu: String,
    /// The kinds of its GPUs.
    pub gpus: Vec<String>,
    /// The version of their driver.
    pub driver: String,
    /// Its kernel.
    pub kernel: String,
}

/// Which step of a job.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum StepId {
    /// The batch script.
    Batch,
    /// The n-th `srun`.
    Num(u32),
}

/// Accounting record of one step.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Step {
    /// Which step.
    pub id: StepId,
    /// Command name.
    pub name: String,
    /// When it started.
    pub start: Time,
    /// When it ended.
    pub end: Time,
    /// How it ended.
    pub exit: Exit,
    /// Final state.
    pub state: JobState,
    /// Number of tasks.
    pub tasks: u32,
    /// CPUs it held.
    pub cpus: u32,
    /// Number of nodes.
    pub nodes: u32,
    /// What it used.
    pub usage: Usage,
}

/// Part of a device held by a job.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceAlloc {
    /// Resource the job asked for: "gpu" for a whole device, "shard" for a share.
    pub kind: GresIdx,
    /// Position of the device in the node's device list.
    pub device: u16,
    /// Shares held; all of them for a whole device.
    pub units: u32,
}

/// An amount of a counted resource of a node.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CountAlloc {
    /// Its kind.
    pub kind: GresIdx,
    /// Its position among the counted resources of the node.
    pub item: u16,
    /// How much of it.
    pub units: u32,
}

/// What a job holds on one node.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeAlloc {
    /// The node.
    pub node: NodeIdx,
    /// Cores, by position in the node.
    pub cores: BitSet,
    /// Hardware threads in those cores.
    pub cpus: u32,
    /// Memory in MB.
    pub mem_mb: u64,
    /// Tasks placed here.
    pub tasks: u32,
    /// Devices.
    pub devices: Vec<DeviceAlloc>,
    /// Counted resources.
    pub counts: Vec<CountAlloc>,
    /// For a specialized job, the exact application mask in abstract
    /// logical CPU order. `cores` holds the entire scheduler reservation.
    #[serde(
        deserialize_with = "crate::format::since_5",
        skip_serializing_if = "crate::format::before_5"
    )]
    pub application: Option<BitSet>,
}

impl NodeAlloc {
    /// Processors available to steps. The job's CPU charge can differ.
    #[must_use]
    pub fn usable_cpus(&self) -> u32 {
        self.application
            .as_ref()
            .map_or(self.cpus, |set| set.len() as u32)
    }
}

/// Everything a job holds, by node.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Alloc {
    /// One entry for each node, in the order tasks are numbered.
    pub nodes: Vec<NodeAlloc>,
    /// The job is a guest: it uses what nobody else does, and leaves when it is needed.
    pub guest: bool,
    /// How long a guest may take to leave. That is settled when it starts, whatever becomes of
    /// its partition.
    pub grace: Span,
    /// The billing resources it is charged for.
    #[serde(
        deserialize_with = "crate::format::since_2",
        skip_serializing_if = "crate::format::before_2"
    )]
    pub billing: u64,
    /// The association it is charged to in the partition it started in, zero for none.
    #[serde(
        deserialize_with = "crate::format::since_2",
        skip_serializing_if = "crate::format::before_2"
    )]
    pub assoc: u32,
    /// The licences that the job holds, by name, and how many of each.
    #[serde(
        deserialize_with = "crate::format::since_3",
        skip_serializing_if = "crate::format::before_3"
    )]
    pub licenses: Vec<(String, u32)>,
}

impl Alloc {
    /// Total hardware threads.
    #[must_use]
    pub fn cpus(&self) -> u32 {
        self.nodes.iter().map(|n| n.cpus).sum()
    }

    /// Total tasks.
    #[must_use]
    pub fn tasks(&self) -> u32 {
        self.nodes.iter().map(|n| n.tasks).sum()
    }

    /// Total memory in MB.
    #[must_use]
    pub fn mem_mb(&self) -> u64 {
        self.nodes.iter().map(|n| n.mem_mb).sum()
    }
}

/// Position of a job in a job array.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArrayTask {
    /// Job id of the array.
    pub base: JobId,
    /// Task index.
    pub task: u32,
}

/// Why the controller is ending a run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum EndCause {
    /// The batch script or the last task ended by itself.
    Done,
    /// `salloc` gave the allocation back; its command ended like this.
    Released(Exit),
    /// Cancelled by this user.
    Cancelled(u32),
    /// The job goes back to the queue, optionally held.
    Requeue {
        /// Put it on hold when it is back.
        hold: bool,
    },
    /// The client of an interactive job went away.
    ClientGone,
    /// A node was lost.
    NodeFail,
    /// A guest makes room for a job that has a right to what it uses.
    Yield,
    /// The job has left all of its GPUs unused for longer than its partition allows.
    GpuIdle,
    /// The scope of the job is over.
    ScopeEnded,
    /// It reached a limit on usage over time (`GrpTRESMins`, `GrpWall`).
    UsageLimit,
}

/// A run on its way out: the job no longer does useful work, but at least one
/// node has not confirmed yet that everything is gone. Shown as `COMPLETING`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ending {
    /// Why.
    pub cause: EndCause,
    /// Since when.
    pub since: Time,
}

/// What a node reported when a run was over there.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum NodeEnd {
    /// The processes ended by themselves, or were ended on request.
    #[default]
    Ended,
    /// The time limit was reached.
    TimeLimit,
    /// The kernel killed a process for exceeding the memory limit.
    OutOfMemory,
    /// The run could not be started because of the job itself.
    BadJob,
    /// The run could not be started because of the node.
    BadNode,
    /// The run was never delivered, or was lost with the node.
    Lost,
    /// The client did not attach, or went away.
    ClientGone,
    /// The job used more GPU memory than its shards allow.
    ShardLimit,
    /// A guest was ended because it had to leave, whether the controller said so or the node
    /// needed back the GPU memory it had borrowed.
    Yielded,
    /// A payload may already have run. Hardware cleanup could not be
    /// verified. A launch retry would repeat potentially visible effects.
    CleanupFailed,
}

impl NodeEnd {
    /// The pre-launch exception to --no-requeue must not apply after a
    /// step ran, even when another node reported a launch failure first.
    #[must_use]
    pub fn before_execution(self, steps: &[Step]) -> bool {
        self == Self::BadNode && steps.is_empty()
    }
}

/// Why a running job's processes are currently stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SuspendCause {
    /// Explicitly suspended by an administrator.
    Admin,
    /// Suspended by gang or preemption policy.
    Preempt,
    /// Administratively suspended while also preempted/released for another slice.
    AdminWhileReleased,
}

/// A job.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Job {
    /// Its id.
    pub id: JobId,
    /// Its place in an array.
    pub array: Option<ArrayTask>,
    /// What was submitted, including later changes.
    pub spec: Arc<JobSpec>,
    /// Requested partitions, or the one it runs in once started.
    pub parts: Vec<PartIdx>,
    /// Base state.
    pub state: JobState,
    /// Set while nodes are still cleaning up.
    pub ending: Option<Ending>,
    /// Why it waits or how it ended.
    pub reason: Reason,
    /// Explanation in words, where there is more to say than the reason.
    pub note: Option<String>,
    /// On hold.
    pub hold: Option<Hold>,
    /// Scheduling priority; higher goes first.
    pub priority: u32,
    /// Set by an administrator, so no longer computed.
    pub priority_fixed: bool,
    /// Submission time.
    pub submit: Time,
    /// Earliest time it could have started.
    pub eligible: Time,
    /// Start of the current or last run.
    pub start: Option<Time>,
    /// End of the last run.
    pub end: Option<Time>,
    /// Time limit.
    pub limit: Span,
    /// The requested limit when a reservation or `--time-min` shortened this attempt.
    pub uncut: Option<Span>,
    /// Number of times it was requeued.
    pub attempt: u32,
    /// Consecutive automatic retries for failed launches, node losses or configured exits.
    pub launch_failures: u32,
    /// What it holds or last held.
    pub alloc: Option<Arc<Alloc>>,
    /// Nodes that still hold the current run, as positions in `alloc`.
    pub active: BitSet,
    /// Exit status.
    pub exit: Exit,
    /// Who cancelled it.
    pub cancelled_by: Option<u32>,
    /// Usage of the last run.
    pub usage: Usage,
    /// Steps of the last run.
    pub steps: Vec<Step>,
    /// The end of the output of the last run, if the job asked for it to be kept.
    pub tail: Option<Arc<Tail>>,
    /// The kinds of nodes that the last run was on.
    pub machines: Vec<Arc<Machine>>,
    /// How the last run ended on the nodes that reported so far.
    pub node_end: NodeEnd,
    /// When it was suspended, and for how long in total before that.
    pub suspended: Option<Time>,
    /// Total time spent suspended.
    pub suspended_for: Span,
    /// Optional application progress and the last confirmed checkpoint.
    #[serde(
        deserialize_with = "crate::format::since_3",
        skip_serializing_if = "crate::format::before_3"
    )]
    pub work: Option<Box<crate::work::Work>>,
    /// Measured intervals for this attempt, if the site enabled collection.
    #[serde(
        deserialize_with = "crate::format::since_4",
        skip_serializing_if = "crate::format::before_4"
    )]
    pub trace: Option<Box<crate::trace::Trace>>,
    /// Banked priority age and the interval in which it accrues.
    #[serde(
        deserialize_with = "crate::format::since_4",
        skip_serializing_if = "crate::format::before_4"
    )]
    pub accrual: Option<Box<crate::accrual::Clock>>,
    /// Reason the job is currently suspended, when recorded.
    #[serde(
        deserialize_with = "crate::format::since_6",
        skip_serializing_if = "crate::format::before_6"
    )]
    pub suspend_cause: Option<SuspendCause>,
    /// Timestamp when the job was most recently resumed from suspension.
    #[serde(
        deserialize_with = "crate::format::since_6",
        skip_serializing_if = "crate::format::before_6"
    )]
    pub resumed_at: Option<Time>,
}

impl Job {
    /// The current run.
    #[must_use]
    pub const fn run(&self) -> Run {
        Run {
            job: self.id,
            attempt: self.attempt,
        }
    }

    /// True while the job holds resources.
    #[must_use]
    pub fn holds_resources(&self) -> bool {
        !self.active.is_empty()
    }

    /// True while nodes are cleaning up after the job.
    #[must_use]
    pub const fn is_completing(&self) -> bool {
        self.ending.is_some()
    }

    /// True if no result can be expected of it: it was cancelled or lost, or is just being
    /// cancelled.
    #[must_use]
    pub fn is_void(&self) -> bool {
        use EndCause::{Cancelled, ClientGone, ScopeEnded};
        let cause = self.ending.as_ref().map(|e| e.cause);
        let dying = matches!(cause, Some(Cancelled(_) | ClientGone | ScopeEnded));
        dying || self.end.is_some() && !self.state.is_result()
    }

    /// Time spent running so far, not counting suspension.
    #[must_use]
    pub fn elapsed(&self, now: Time) -> Span {
        let Some(start) = self.start else {
            return Span(0);
        };
        let until = self.end.or(self.suspended).unwrap_or(now);
        Span(((until - start).0 - self.suspended_for.0).max(0))
    }

    /// Effective suspension cause; older records with `suspended = Some(_)`
    /// and no explicit cause default to [`SuspendCause::Admin`].
    #[must_use]
    pub const fn effective_suspend_cause(&self) -> Option<SuspendCause> {
        match (self.suspended, self.suspend_cause) {
            (None, _) => None,
            (Some(_), Some(cause)) => Some(cause),
            (Some(_), None) => Some(SuspendCause::Admin),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worst_prefers_signals_over_codes() {
        let code = Exit { code: 3, signal: 0 };
        let sig = Exit { code: 0, signal: 9 };
        assert_eq!(code.worst(sig), sig);
        assert_eq!(sig.worst(code), sig);
        assert_eq!(Exit::default().worst(code), code);
    }

    #[test]
    fn effective_suspend_cause_defaults_legacy_records_to_admin() {
        let check = |suspended, suspend_cause| match (suspended, suspend_cause) {
            (None, _) => None,
            (Some(_), Some(c)) => Some(c),
            (Some(_), None) => Some(SuspendCause::Admin),
        };
        assert_eq!(check(None, None), None);
        assert_eq!(check(None, Some(SuspendCause::Preempt)), None);
        assert_eq!(check(Some(Time(10)), None), Some(SuspendCause::Admin));
        assert_eq!(
            check(Some(Time(10)), Some(SuspendCause::Preempt)),
            Some(SuspendCause::Preempt)
        );
    }
}
