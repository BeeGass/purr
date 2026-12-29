//! Optional, bounded measurements for one attempt. Only enumerated phases,
//! integers and flags travel from a shepherd. No user payload or PMI contents.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::job::StepId;
use crate::time::Time;

/// Stable identifiers, never authentication tokens. The controller and
/// all shepherds know the same allocation start and run.
#[must_use]
pub fn ids(cluster: &str, run: crate::ids::Run, anchor: Time) -> (String, u64) {
    let of = format!("{cluster}/{}/{}/{}", run.job.0, run.attempt, anchor.0);
    let hash = |seed: u64| {
        of.bytes().fold(seed ^ 0xcbf2_9ce4_8422_2325, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
        })
    };
    (
        format!("{:016x}{:016x}", hash(1).max(1), hash(2)),
        hash(3).max(1),
    )
}

/// Parent context for applications instrumenting work below this attempt.
#[must_use]
pub fn traceparent(cluster: &str, run: crate::ids::Run, anchor: Time) -> String {
    let (trace, root) = ids(cluster, run, anchor);
    format!("00-{trace}-{root:016x}-01")
}

/// Maximum observations in a single node report.
pub const PER_NODE: usize = 64;
/// Maximum observations retained across all nodes and the controller.
pub const PER_ATTEMPT: usize = 256;
/// Limit the number of rank-specific toolkit snapshots.
pub const INVENTORIES: usize = 32;

/// Measured operations, independent of user-chosen step names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Kind {
    /// Controller admission and submission mutation.
    Submit,
    /// The scheduler pass that selected the allocation.
    Schedule,
    /// Waiting and execution of the controller prolog.
    ControllerProlog,
    /// Supervisor and job cgroup setup.
    Setup,
    /// One node-side prolog.
    Prolog,
    /// Job-private filesystem setup.
    Mount,
    /// PMI task socket preparation.
    Pmi,
    /// Starting a PMIx helper and obtaining its ready message.
    Pmix,
    /// A PMI/PMIx fence, from local arrival to the last reply fragment.
    Fence,
    /// Launching the step's tasks.
    Launch,
    /// A step's execution and supervision through its final status.
    Step,
    /// End-of-job hooks and node epilog.
    Epilog,
}

impl Kind {
    /// Stable metric and trace vocabulary.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Submit => "controller.submit",
            Self::Schedule => "controller.schedule",
            Self::ControllerProlog => "controller.prolog",
            Self::Setup => "node.setup",
            Self::Prolog => "node.prolog",
            Self::Mount => "node.mount",
            Self::Pmi => "pmi.prepare",
            Self::Pmix => "pmix.bootstrap",
            Self::Fence => "mpi.fence",
            Self::Launch => "step.launch",
            Self::Step => "step.execute",
            Self::Epilog => "node.epilog",
        }
    }

    /// A node cannot report controller-side activity.
    #[must_use]
    pub const fn controller(self) -> bool {
        matches!(self, Self::Submit | Self::Schedule | Self::ControllerProlog)
    }
}

/// One interval. The wall-clock anchor and elapsed time have separate clocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Interval {
    /// Operation.
    pub kind: Kind,
    /// Allocation-relative rank, assigned by the controller.
    pub rank: Option<u32>,
    /// Step when applicable.
    pub step: Option<StepId>,
    /// Local wall clock in milliseconds.
    pub at: Time,
    /// Elapsed time measured with a monotonic clock.
    pub us: u64,
    /// Whether the operation completed successfully.
    pub ok: bool,
}

impl Interval {
    /// OTLP timestamps are unsigned nanoseconds. Saturate instead of
    /// wrapping when ranks disagree about the time or report extreme values.
    #[must_use]
    pub fn nanos(&self) -> (u64, u64) {
        let start = (self.at.0.max(0) as u64).saturating_mul(1_000_000);
        (start, start.saturating_add(self.us.saturating_mul(1_000)))
    }
}

/// The safe numeric component of a toolkit version.
pub type Version = [u16; 3];

/// The versions declared in the host's standard toolkit installations.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Toolkits {
    /// CUDA, if known.
    pub cuda: Option<Version>,
    /// ROCm, if known.
    pub rocm: Option<Version>,
}

/// One actually assigned accelerator, resolved against the registration
/// in force when the grant was made. Unknown fields stay empty.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Accelerator {
    /// Index in the allocation, independent of subsequent registrations.
    pub rank: u32,
    /// Configured device position on this node.
    pub device: u16,
    /// Model as reported by the meter.
    pub model: String,
    /// Physical memory reported for this card or instance.
    pub memory_mib: u64,
    /// PCI address, if the reported path can be resolved.
    pub pci: Option<String>,
    /// Site driver release for this device.
    pub driver: String,
}

/// Bounded evidence collected for one attempt.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trace {
    /// In recording order.
    pub intervals: Vec<Interval>,
    /// Toolkit declarations by allocation rank.
    pub tools: BTreeMap<u32, Toolkits>,
    /// SHA-256 of the batch script bytes received by the lead shepherd.
    pub script_sha256: Option<[u8; 32]>,
    /// Observations which exceeded a bound or were malformed.
    pub omitted: u32,
    /// The controller records placement, separately from node timings.
    pub devices: Vec<Accelerator>,
}

impl Trace {
    /// Normalize a local or remote node's evidence before writing its WAL event.
    pub fn bound_node(&mut self) {
        self.devices.clear();
        let before = self.intervals.len();
        self.intervals
            .retain(|i| !i.kind.controller() && i.at.0 >= 0 && !i.at.is_far());
        self.intervals.truncate(PER_NODE);
        self.tools.retain(|&rank, _| rank == 0);
        self.omitted = self
            .omitted
            .saturating_add(u32::try_from(before - self.intervals.len()).unwrap_or(u32::MAX));
    }
    /// Accept the prefix that fits and count all omitted measurements.
    pub fn record(&mut self, item: Interval, limit: usize) {
        if self.intervals.len() < limit.min(PER_ATTEMPT) && item.at.0 >= 0 && !item.at.is_far() {
            self.intervals.push(item);
        } else {
            self.omitted = self.omitted.saturating_add(1);
        }
    }

    /// Discard untrusted rank claims and never accept a controller interval
    /// through a node report. A clean spool has only the key zero for tools.
    pub fn receive(&mut self, rank: u32, report: &Self) {
        if rank == 0 {
            self.script_sha256 = report.script_sha256;
        }
        let over = report.intervals.len().saturating_sub(PER_NODE);
        self.omitted = self
            .omitted
            .saturating_add(report.omitted)
            .saturating_add(u32::try_from(over).unwrap_or(u32::MAX));
        for item in report.intervals.iter().take(PER_NODE) {
            if item.kind.controller() {
                self.omitted = self.omitted.saturating_add(1);
            } else {
                self.record(
                    Interval {
                        rank: Some(rank),
                        ..*item
                    },
                    PER_ATTEMPT,
                );
            }
        }
        if let Some(tools) = report.tools.get(&0) {
            if self.tools.len() < INVENTORIES {
                self.tools.insert(rank, *tools);
            } else {
                self.omitted = self.omitted.saturating_add(1);
            }
        }
    }
}
