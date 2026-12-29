//! Messages between clients, the controller and the nodes. What clients say and hear is in
//! `client`; what the controller and the nodes say to each other is here.

mod client;

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::bits::BitSet;
use crate::cluster::{DeviceConfig, NodeAdmin, NodeParams, SelectBy, Sharing};
use crate::ids::{JobId, NodeIdx, Run};
use crate::job::{Alloc, EndCause, Exit, Machine, NodeEnd, Step, Tail, Usage};
use crate::spec::{JobSpec, MemReq};
use crate::time::{Span, Time};

pub use client::{
    ApiError, Back, ErrorCode, JobChange, JobEvent, JobSel, NodeTarget, Remedy, Reply, Request,
    ReserveSpec, Restored, SignalScope,
};

/// Current protocol. Older local clients have a limited set of operations.
/// Node, peer and direct-step compatibility are separate. See `Role` in `purr-net`.
pub const PROTOCOL: u32 = 6;

/// Build metadata in the daemon greeting advertises the optional extension.
/// A controller that does not know the marker still sees a normal version.
pub const CANCEL_RELAY: &str = "+cancel.1";

/// One opening for an already committed owner cancellation. Never include
/// it in RunInfo, the run spool, a report or a supervisor message.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelOpening(pub [u8; 32]);

impl std::fmt::Debug for CancelOpening {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CancelOpening(redacted)")
    }
}

/// A node as its peers in a job see it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Peer {
    /// Its index.
    pub node: NodeIdx,
    /// `NodeName`.
    pub name: String,
    /// Address of its node daemon.
    pub addr: String,
    /// Port of its node daemon.
    pub port: u16,
    /// Its devices as configured. `DeviceAlloc::device` is a position in this list.
    pub devices: Vec<DeviceConfig>,
    /// Its switches or block, from the top down, and their kinds, each followed by a dot.
    #[serde(
        deserialize_with = "crate::format::since_3",
        skip_serializing_if = "crate::format::omit_from_grant"
    )]
    pub network: (String, String),
}

/// The array a job belongs to, for its environment.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArrayInfo {
    /// Array job id.
    pub base: JobId,
    /// This task's index.
    pub task: u32,
    /// Number of tasks.
    pub count: u32,
    /// Smallest index.
    pub min: u32,
    /// Largest index.
    pub max: u32,
    /// Distance between indices.
    pub step: u32,
}

/// Everything about a run that its nodes and its client need to know.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunInfo {
    /// Which run.
    pub run: Run,
    /// `ClusterName`.
    pub cluster: String,
    /// Partition it runs in.
    pub partition: String,
    /// Its place in an array.
    pub array: Option<ArrayInfo>,
    /// What was submitted.
    pub spec: Arc<JobSpec>,
    /// What it holds; entry `i` belongs to `peers[i]`.
    pub alloc: Arc<Alloc>,
    /// The nodes of the job.
    pub peers: Vec<Peer>,
    /// Names behind the resource indices in `alloc`.
    pub gres_names: Vec<String>,
    /// Whether `cores` in `alloc` counts cores or hardware threads.
    pub select: SelectBy,
    /// Start of the run.
    pub started: Time,
    /// Time limit.
    pub limit: Span,
    /// The memory request, with the partition's default if none was given.
    pub mem: Option<MemReq>,
    /// What the partition says about guests and idle GPUs.
    pub sharing: Sharing,
    /// Opaque identifier supplied by the job after saving an earlier attempt.
    #[serde(
        deserialize_with = "crate::format::since_3",
        skip_serializing_if = "crate::format::omit_from_grant"
    )]
    pub resume_from: Option<String>,
}

/// An order to start a run on one node.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Launch {
    /// The run.
    pub info: Arc<RunInfo>,
    /// Position of the receiving node in the job.
    pub rank: u32,
    /// The batch script; only for batch jobs, on the first node.
    pub script: Option<Vec<u8>>,
    /// The environment, NUL-terminated `NAME=value` strings.
    pub env: Vec<u8>,
}

/// From the controller to a node.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum CtlMsg {
    /// The node is registered.
    Welcome {
        /// Its index.
        node: NodeIdx,
        /// `ClusterName`.
        cluster: String,
        /// Settings.
        params: Box<NodeParams>,
    },
    /// The node is not welcome, and why.
    Refused(String),
    /// Start a run.
    Launch(Box<Launch>),
    /// End a run: SIGTERM, then SIGKILL after `KillWait`. Answered by a report.
    End {
        /// The run.
        run: Run,
        /// Why.
        cause: EndCause,
    },
    /// Send a signal.
    Signal {
        /// The run.
        run: Run,
        /// Signal number.
        signal: i32,
        /// Who receives it.
        scope: SignalScope,
    },
    /// The time limit changed. Counted from the start of the run.
    Limit {
        /// The run.
        run: Run,
        /// The new limit.
        limit: Span,
    },
    /// Stop or continue a run.
    Freeze {
        /// The run.
        run: Run,
        /// Stop or continue.
        on: bool,
    },
    /// The report about this run is stored; the node may forget it.
    Confirm(Run),
    /// Execute one stage of a private qualification run.
    Probe(crate::soak::Probe),
    /// Stop only this ticket's stress test. Periodic checks continue.
    AbortProbe(u64),
    /// The first node gets the batch script and the common payload.
    Seed(Box<Launch>, u8),
    /// A relay can supply only bytes authorized on this controller connection.
    Invite {
        /// Committed grant.
        run: Run,
        /// Destination rank.
        rank: u32,
        /// Maximum children.
        width: u8,
        /// Digest of the rank-independent grant and environment.
        digest: [u8; 32],
    },
    /// Register a one-use cancellation commitment on this connection only.
    /// The run, rank and width are those of the preceding launch or invitation.
    ArmCancel(Run, u32, u8, [u8; 32]),
    /// The root may forward this value to the allocation. It receives its
    /// own ordinary End separately, in order on the control connection.
    SpreadCancel(Run, CancelOpening),
    /// Run the configured restart or verify the new boot on an idle node.
    Reboot(Box<crate::reboot::Dispatch>),
    /// Verify that the physical adapter released a finished allocation.
    CheckMemory(Run),
}

/// How a run went on one node.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    /// The run.
    pub run: Run,
    /// What ended it.
    pub end: NodeEnd,
    /// Exit status: of the batch script on its node, else the worst of the tasks.
    pub exit: Exit,
    /// Explanation, for example why it could not start.
    pub note: Option<String>,
    /// What it used.
    pub usage: Usage,
    /// Its steps.
    pub steps: Vec<Step>,
    /// The end of its output, from the first node, if the job asked for that.
    pub tail: Option<Tail>,
    /// Bounded native measurements from the supervisor, if enabled.
    #[serde(deserialize_with = "crate::format::since_4")]
    pub trace: Option<Box<crate::trace::Trace>>,
}

impl Report {
    /// About a run that never reached its node and is to be ended for `cause`. A guest that
    /// was to leave has left, and a job whose client has gone has no result to keep.
    #[must_use]
    pub fn never_ran(run: Run, cause: EndCause) -> Self {
        let end = match cause {
            EndCause::Yield => NodeEnd::Yielded,
            EndCause::ClientGone => NodeEnd::ClientGone,
            EndCause::Done
            | EndCause::Released(_)
            | EndCause::Cancelled(_)
            | EndCause::Requeue { .. }
            | EndCause::NodeFail
            | EndCause::GpuIdle
            | EndCause::ScopeEnded
            | EndCause::UsageLimit => NodeEnd::Ended,
        };
        Self {
            run,
            end,
            ..Self::default()
        }
    }
}

/// How strictly a node can hold jobs to their limits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal flags (memory, cores, cpu_time, devices)
pub struct Enforcement {
    /// Memory is limited by the kernel.
    pub memory: bool,
    /// Cores are fenced by the cpuset controller. If false, jobs are only given an affinity.
    pub cores: bool,
    /// CPU time is limited to the number of allocated CPUs.
    pub cpu_time: bool,
    /// Devices of other jobs cannot be opened.
    pub devices: bool,
}

/// The hardware a node found.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hardware {
    /// Sockets.
    pub sockets: u16,
    /// Cores per socket.
    pub cores_per_socket: u16,
    /// Threads per core.
    pub threads_per_core: u16,
    /// Memory in MB.
    pub mem_mb: u64,
    /// Space on the temporary file system in MB.
    pub tmp_mb: u64,
    /// Groups of cores that share a last-level cache.
    pub caches: Vec<BitSet>,
    /// The GPUs, in the order of their device files.
    pub gpus: Vec<FoundGpu>,
    /// Kernel release.
    pub os: String,
    /// Architecture.
    pub arch: String,
    /// What the processor calls itself; empty if unknown.
    pub cpu: String,
    /// Version of the GPU driver; empty if there is none.
    pub gpu_driver: String,
    /// Time the node booted.
    pub booted: Time,
    /// What the node can enforce.
    pub enforcement: Enforcement,
    /// PCIe and RDMA evidence, absent on nodes registered before version 4.
    #[serde(deserialize_with = "crate::format::since_4")]
    #[serde(skip_serializing_if = "crate::format::before_4")]
    pub io_topology: Arc<crate::affinity::IoTopology>,
    /// Per-device driver releases. A mixed host can have several drivers.
    #[serde(
        deserialize_with = "crate::format::since_4",
        skip_serializing_if = "crate::format::before_4"
    )]
    pub device_drivers: std::collections::BTreeMap<String, String>,
    /// The node verified the rectangular CPU layout against physical
    /// package and SMT sibling IDs in its own permitted CPU set.
    #[serde(
        deserialize_with = "crate::format::since_4",
        skip_serializing_if = "crate::format::before_4"
    )]
    pub socket_topology: bool,
    /// Linux boot identity, independent of daemon and controller restarts.
    #[serde(
        deserialize_with = "crate::format::since_5",
        skip_serializing_if = "crate::format::before_5"
    )]
    pub boot_id: String,
}

impl From<&Hardware> for Machine {
    fn from(hw: &Hardware) -> Self {
        let mut gpus: Vec<String> = hw.gpus.iter().map(|g| g.model.clone()).collect();
        gpus.sort_unstable();
        gpus.dedup();
        Self {
            cpu: hw.cpu.clone(),
            gpus,
            driver: hw.gpu_driver.clone(),
            kernel: hw.os.clone(),
        }
    }
}

/// A GPU that a node found, and where it sits.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FoundGpu {
    /// Its device file.
    pub file: String,
    /// What it calls itself; empty if unknown.
    pub model: String,
    /// Its memory in MB; zero if unknown.
    pub mem_mb: u64,
    /// The cores next to it; empty if unknown.
    pub cores: BitSet,
    /// How close each GPU of the list is, the higher the closer: 0 if they talk through
    /// the link between sockets or nothing is known, 1 within a NUMA node, 2 below the same
    /// PCIe root port or switch, and from 3 on with direct links.
    pub links: Vec<u8>,
}

/// First message of a node daemon.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeHello {
    /// `NodeName`. It comes first in every version, so that a controller can at least tell
    /// which node it turns away.
    pub name: String,
    /// Version of purr.
    pub version: String,
    /// Identifies the node's spool directory. A new value means its records are gone.
    pub epoch: [u8; 16],
    /// The hardware.
    pub hardware: Hardware,
    /// Runs that are still going on.
    pub running: Vec<Run>,
    /// Reports that were not confirmed yet.
    pub finished: Vec<Report>,
}

/// From a node to the controller, after [`NodeHello`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NodeMsg {
    /// A run is over on this node: no process of it is left.
    Report(Box<Report>),
    /// A run could not be ended in time.
    Unkillable(Run),
    /// Something is wrong with the node, as this says. It should get no new jobs.
    Unfit(String),
    /// Current memory and load, for display.
    Vitals {
        /// Free memory in MB.
        free_mem_mb: u64,
        /// One-minute load average times 100.
        load: u32,
    },
    /// What the GPUs are doing. Sent every few seconds, and at once when it matters.
    Gpus(Box<GpuReport>),
    /// Reply to an outstanding qualification probe.
    Probe(crate::soak::Reply),
    /// Structured lightweight observation at a node lifecycle boundary.
    Health(
        crate::soak::Trigger,
        Result<crate::soak::Sample, crate::soak::Fault>,
    ),
    /// Per-device measurements on nodes with workload pairing enabled.
    GpuProfiles(Vec<crate::pairing::Observation>),
    /// A current local report, or withdrawal of a stale or invalid one.
    Placement(Option<crate::pressure::Sample>),
    /// The relay was too slow. Reissue the current grant directly.
    Direct(Run),
    /// A step launch or collective has crossed a site threshold.
    Delayed(Run, crate::work::Symptom),
    /// A node has to evict a cooperative GPU guest immediately.
    Reclaim(Run),
    /// The daemon received an authorized relay. Only a Report releases resources.
    CancelSeen(Run),
    /// A program failure or the result of startup verification.
    RebootResult(u64, bool, bool),
    /// No workload or hardware transaction remains for the named allocation.
    MemoryReleased(Run),
}

/// What a node has measured on its GPUs, averaged over the last seconds.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuReport {
    /// One entry for each device in the node's configuration; none where nothing can be
    /// measured.
    pub devices: Vec<Option<GpuState>>,
    /// The runs that hold GPUs.
    pub runs: Vec<GpuUse>,
}

/// One GPU.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuState {
    /// Its memory in MB.
    pub mem_mb: u64,
    /// How much of that is in use.
    pub used_mb: u64,
    /// Percentage of the time in which kernels of its owners ran.
    pub owners: u8,
    /// The same for guests.
    pub guests: u8,
    /// Its owners have not computed for a while, so guests may.
    pub quiet: bool,
    /// Temperature in degrees Celsius.
    pub temp: u8,
    /// Heat or a power limit slows it down.
    pub slowed: bool,
    /// The latest measured device clock in MHz, zero if unknown.
    #[serde(skip_serializing_if = "crate::format::before_4")]
    pub clock_mhz: u32,
}

/// What one run does with its GPUs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuUse {
    /// Which run.
    pub run: Run,
    /// Its memory on each of its devices.
    pub memory: Vec<GpuMem>,
    /// Percentage of the time in which its kernels ran, averaged over its GPUs.
    pub busy: u8,
    /// For how long it has used none of its GPUs. Time in which it was stopped does not count.
    pub idle: Span,
    /// It is a guest and stopped, because somebody who is not computes.
    pub frozen: bool,
}

/// Memory that a run uses on one GPU.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuMem {
    /// Position of the device in the node's configuration.
    pub device: u16,
    /// In use now, in MB.
    pub used_mb: u64,
    /// The most it has used since it began.
    pub peak_mb: u64,
}

/// Administrative state of a node with the reason for it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeStatus {
    /// Wanted state.
    pub admin: NodeAdmin,
    /// Why, by whom and when, if it is not simply up.
    pub reason: Option<NodeReason>,
}

/// Why a node is out of service.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeReason {
    /// In words.
    pub text: String,
    /// User who set it.
    pub uid: u32,
    /// When.
    pub at: Time,
    /// Set by the controller because the node stopped answering.
    pub silent: bool,
}
