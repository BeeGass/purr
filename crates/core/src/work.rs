//! Progress comes from the application. Only the controller timestamps it. A checkpoint
//! names state the application has already saved, never a promise to save it later.

use std::num::NonZeroU64;

use serde::{Deserialize, Serialize};

use crate::cluster::Disposition;
use crate::ids::{NodeIdx, Run};
use crate::time::{Span, Time};

/// Maximum UTF-8 bytes in a checkpoint identifier.
pub const MAX_ID: usize = 1024;

/// A zero threshold disables the corresponding live warning.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Thresholds {
    /// Time to spawn a step on a node, in milliseconds.
    pub launch_ms: u32,
    /// Uninterrupted time in a collective fence, in milliseconds.
    pub fence_ms: u32,
    /// Maximum MHz considered slow under load.
    pub clock_mhz: u32,
}

/// Count independent low-clock observations. A rollback or a long gap
/// invalidates the earlier sequence. Duplicate samples keep the old time.
#[must_use]
pub fn clock_sample(now: Time, previous: Option<(Time, u8)>) -> (Time, u8) {
    match previous {
        Some((at, n)) if (0..1_000).contains(&(now - at).0) => (at, n),
        Some((at, n)) if (1_000..=15_000).contains(&(now - at).0) => (now, n.saturating_add(1)),
        _ => (now, 1), // exhaustive-ok: Option<(Time, u8)> with range guards
    }
}

/// A node-side observation. It identifies where to look, not the root cause.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Symptom {
    /// Step and local launch time in milliseconds.
    Launch(crate::job::StepId, u64),
    /// Step and current wait for a collective in milliseconds.
    Fence(crate::job::StepId, u64),
    /// Node-local device and observed active clock in MHz.
    Clock(u16, u32),
}

impl Symptom {
    /// The site thresholds also apply at the controller, after reload.
    #[must_use]
    pub fn exceeds(self, policy: Thresholds) -> bool {
        match self {
            Self::Launch(_, ms) => policy.launch_ms > 0 && ms >= u64::from(policy.launch_ms),
            Self::Fence(_, ms) => policy.fence_ms > 0 && ms >= u64::from(policy.fence_ms),
            Self::Clock(_, mhz) => mhz > 0 && mhz <= policy.clock_mhz,
        }
    }
    /// Stable key for event consumers.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Launch(..) => "slow_launch",
            Self::Fence(..) => "collective_wait",
            Self::Clock(..) => "low_gpu_clock",
        }
    }
}

/// First occurrence per symptom, step or device, and node, bounded per attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Warning {
    /// Source of the authenticated report.
    pub node: NodeIdx,
    /// Controller clock at receipt.
    pub at: Time,
    /// Measurement and threshold class.
    pub symptom: Symptom,
}

/// A message addressed to a specific job attempt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Update {
    /// Absolute number of completed iterations in this attempt.
    Progress(u64),
    /// Ask the job to save and give way.
    Yield,
    /// Its durable checkpoint is ready.
    Checkpoint(String),
    /// Progress and the number of steps between application checkpoints.
    Interval(u64, NonZeroU64),
}

/// Continuous idle time common to every GPU node at the warning.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdleWarning {
    /// Controller time at the decision.
    pub at: Time,
    /// Shortest confirmed interval of inactivity across participating nodes.
    pub observed: Span,
    /// Triggering threshold.
    pub threshold: Span,
    /// Limit in force at observation, absent on warning-only partitions.
    pub limit: Option<Span>,
}

/// A stale, frozen, busy, missing or conflicting reading cannot stand in
/// for a current idle observation. Reports are normally five seconds apart.
#[must_use]
pub fn idle_sample(age: Span, idle: Span, busy: u8, frozen: bool) -> Option<Span> {
    ((0..=15_000).contains(&age.0) && !frozen && busy == 0 && idle.0 >= 0).then_some(idle)
}

/// A change visible to stream consumers. Do not broadcast the checkpoint ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Notice {
    /// The step count advanced.
    Advanced(Progress),
    /// The job confirmed a durable checkpoint for this attempt.
    Saved,
    /// Lack of progress triggered a yield.
    Stalled,
    /// All GPU nodes reported the idle threshold.
    Reclaimed,
    /// The controller selected the job for policy preemption.
    Displaced(Disposition),
    /// One or more GPUs paused this guest, or all pauses have ended.
    Paused(bool),
    /// Checkpoint to make space for a blocked allocation.
    Moving,
    /// An observed launch, collective wait or GPU operation crossed a threshold.
    Delayed(Warning),
    /// Inactivity confirmed across the whole allocation.
    Idle(IdleWarning),
    /// The job is no longer confirmed idle on all its GPUs.
    IdleCleared,
}

/// The most recent progress sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Progress {
    /// Attempt that submitted this sample.
    pub attempt: u32,
    /// Completed iterations.
    pub steps: u64,
    /// Controller time at acceptance.
    pub at: Time,
    /// Active elapsed time when the step count last increased.
    pub elapsed: Span,
    /// Thousandths of a step per second since the previous report.
    pub rate: Option<u64>,
    /// If declared, a periodic application save boundary, in steps.
    pub every: Option<NonZeroU64>,
}

impl Progress {
    /// Fraction of the current interval completed, on a fixed 64-bit scale.
    /// A step on a save boundary begins a fresh interval. No hint scores zero.
    #[must_use]
    pub fn interval_progress(self) -> u64 {
        self.every.map_or(0, |n| {
            let remainder = self.steps % n;
            ((u128::from(remainder) << 64) / u128::from(n.get())) as u64
        })
    }
}

/// Acknowledgement of an application checkpoint.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoint {
    /// Only this attempt can be requeued because of this acknowledgement.
    pub attempt: u32,
    /// Opaque to the scheduler. The application interprets this on restart.
    pub id: String,
    /// When the controller accepted the acknowledgement.
    pub at: Time,
}

/// Policy in force when an attempt was asked to leave. A later reconfiguration
/// cannot change a cancellation into an automatic restart.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Displacement {
    /// Victim attempt.
    pub attempt: u32,
    /// The waiting job and its attempt.
    pub for_run: Run,
    /// The decision made before signalling any nodes.
    pub action: Disposition,
}

/// A guest can be frozen independently on several nodes. The clock used here
/// already excludes explicit suspensions, so overlapping intervals count once.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pause {
    /// Nodes that have reported an active pause.
    pub nodes: std::collections::BTreeSet<NodeIdx>,
    /// Elapsed running time at the first outstanding freeze.
    pub since: Span,
    /// Total duration of completed pauses.
    pub total: Span,
}

/// Kept across requeue so the next attempt can find the saved state.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Work {
    /// Last progress report, if the application sends them.
    pub progress: Option<Progress>,
    /// Most recent successful save.
    pub checkpoint: Option<Checkpoint>,
    /// Attempt last asked to leave for lack of progress.
    pub stalled: Option<u32>,
    /// Attempt whose GPUs were reclaimed. Require release to prevent an idle loop.
    pub reclaimed: Option<u32>,
    /// Most recent ordinary policy preemption.
    pub displaced: Option<Displacement>,
    /// Time the current guest was prevented from computing by its owners.
    pub pause: Pause,
    /// A move is a hint only for the immediately following attempt.
    #[serde(
        deserialize_with = "crate::format::since_4",
        skip_serializing_if = "crate::format::before_4"
    )]
    pub relocation: Option<Relocation>,
    /// Verified objects of this attempt only.
    #[serde(
        deserialize_with = "crate::format::since_4",
        skip_serializing_if = "crate::format::before_4"
    )]
    pub artifacts: Vec<crate::artifact::Artifact>,
    /// Bounded live straggler observations for this attempt.
    #[serde(
        deserialize_with = "crate::format::since_4",
        skip_serializing_if = "crate::format::before_4"
    )]
    pub warnings: Vec<Warning>,
    /// Current all-node warning. Cleared on activity and new attempts.
    #[serde(
        deserialize_with = "crate::format::since_4",
        skip_serializing_if = "crate::format::before_4"
    )]
    pub idle_warning: Option<IdleWarning>,
}

/// Defragmentation preserves the original request and checkpoint.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Relocation {
    /// Source attempt.
    pub attempt: u32,
    /// Blocked head of the queue.
    pub target: Run,
    /// Do not go straight back to this node while the other movers leave.
    pub source: NodeIdx,
    /// Projected destination at planning time.
    pub destination: NodeIdx,
    /// Allow the original node again if the plan goes stale.
    pub until: Time,
}

impl Relocation {
    /// Apply only on the first retry, strictly before the cutoff.
    #[must_use]
    pub fn applies(self, attempt: u32, now: Time) -> bool {
        self.attempt.checked_add(1) == Some(attempt) && now < self.until
    }
}

impl Work {
    /// The previous attempt's counters do not measure this attempt's rate.
    #[must_use]
    pub fn sample(&self, attempt: u32) -> Option<Progress> {
        self.progress.filter(|p| p.attempt == attempt)
    }
}

/// Decision for a terminal report on a cooperative attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// The job was cancelled, or may not be restarted.
    Stop,
    /// No fresh acknowledgement. Only an explicit release can restart the job.
    Hold,
    /// The checkpoint is current and the job may run again.
    Resume,
}

/// A cancellation wins even if a checkpoint was already acknowledged. See
/// `PurrProofs.Checkpoint` and `proof/tla/Checkpoint.tla`.
#[must_use]
pub fn decide(attempt: u32, saved: Option<u32>, cancelled: bool, repeat: bool) -> Decision {
    if cancelled || !repeat {
        Decision::Stop
    } else if saved == Some(attempt) {
        Decision::Resume
    } else {
        Decision::Hold
    }
}
