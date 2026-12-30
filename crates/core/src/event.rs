//! Facts about the cluster. The state is the result of applying them in order.
//!
//! Events record outcomes, never requests: replaying them runs no scheduler and asks no
//! node. They are written to the log, so variants may only be added, and only at the end.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::cluster::PartitionState;
use crate::ids::{JobId, NodeIdx, PartIdx, Run};
use crate::job::{Alloc, EndCause, Exit, Hold, JobState, Reason, SuspendCause};
use crate::msg::{Hardware, JobChange, NodeStatus, Report};
use crate::reserve::Reservation;
use crate::scope::{Cost, End, Limits};
use crate::spec::JobSpec;
use crate::time::{Span, Time};

/// Which registry a name belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NameKind {
    /// Node names.
    Node,
    /// Partition names.
    Partition,
    /// Generic resource names.
    Gres,
}

/// See the module documentation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Event {
    /// Names seen for the first time. They get the next free indices.
    Named(NameKind, Vec<String>),
    /// A job or an array was queued.
    Submitted {
        /// First job id. Array tasks take consecutive ids from here.
        first: JobId,
        /// What was submitted.
        spec: Arc<JobSpec>,
        /// Array task indices; empty for a plain job.
        tasks: Vec<u32>,
        /// Partitions in which it could run.
        parts: Vec<PartIdx>,
        /// Time limit after defaults.
        limit: Span,
        /// Initial priority.
        priority: u32,
        /// When.
        at: Time,
    },
    /// A run began.
    Started {
        /// Which.
        run: Run,
        /// Where.
        part: PartIdx,
        /// With what.
        alloc: Arc<Alloc>,
        /// When the job first could have started.
        eligible: Time,
        /// When it did.
        at: Time,
        /// Its time limit for this run if a reservation or backfill shortened it.
        cut: Option<Span>,
        /// Device inventory at this exact placement. Earlier logs omit it.
        #[serde(deserialize_with = "crate::format::since_4")]
        inventory: Vec<crate::trace::Accelerator>,
        /// Pooled backing in allocation order, empty for an ordinary grant.
        #[serde(
            deserialize_with = "crate::format::since_5",
            skip_serializing_if = "crate::format::before_5"
        )]
        attachments: Vec<crate::equipment::Attachment>,
    },
    /// A run is being ended. Its nodes still hold resources.
    Ending {
        /// Which.
        run: Run,
        /// Why.
        cause: EndCause,
        /// When.
        at: Time,
    },
    /// A node confirmed that a run is over there.
    NodeDone {
        /// Position of the node in the job.
        rank: u32,
        /// What it reported.
        report: Box<Report>,
        /// When.
        at: Time,
    },
    /// A job reached its final state.
    Finished {
        /// Which run, also for a job that never ran.
        run: Run,
        /// The state.
        state: JobState,
        /// The exit status.
        exit: Exit,
        /// The reason.
        reason: Reason,
        /// The user who cancelled it.
        by: Option<u32>,
        /// When.
        at: Time,
    },
    /// A job went back to the queue as its next attempt.
    Requeued {
        /// The attempt that is over.
        run: Run,
        /// Hold it.
        hold: Option<Hold>,
        /// Why it waits.
        reason: Reason,
        /// Consecutive automatic retries counted against `MaxBatchRequeue`.
        launch_failures: u32,
        /// When.
        at: Time,
    },
    /// A job was put on hold or released.
    Held {
        /// Which.
        job: JobId,
        /// The hold, or none.
        hold: Option<Hold>,
        /// Time of the change. Older logs did not timestamp holds.
        #[serde(deserialize_with = "crate::format::since_4")]
        at: Option<Time>,
    },
    /// A job was changed.
    Changed {
        /// Which.
        job: JobId,
        /// How.
        change: JobChange,
        /// Partitions, if the change affects them.
        parts: Option<Vec<PartIdx>>,
    },
    /// The processes of a job were stopped.
    Suspended {
        /// Which.
        job: JobId,
        /// When.
        at: Time,
        /// Why it was suspended. Older logs omitted this field.
        #[serde(
            deserialize_with = "crate::format::since_6",
            skip_serializing_if = "crate::format::before_6"
        )]
        cause: Option<SuspendCause>,
    },
    /// The processes of a job continue.
    Resumed {
        /// Which.
        job: JobId,
        /// When.
        at: Time,
    },
    /// Finished jobs were dropped from memory. Their records are in the history.
    Purged(Vec<JobId>),
    /// The administrative state of a node changed.
    NodeSet {
        /// Which.
        node: NodeIdx,
        /// The new state.
        status: NodeStatus,
        /// When the transition occurred. Older logs omitted this field.
        #[serde(
            deserialize_with = "crate::format::since_6",
            skip_serializing_if = "crate::format::before_6"
        )]
        at: Option<Time>,
    },
    /// A node registered.
    NodeSeen {
        /// Which.
        node: NodeIdx,
        /// What it consists of.
        hardware: Arc<Hardware>,
        /// Identity of its spool directory.
        epoch: [u8; 16],
        /// When.
        at: Time,
    },
    /// The state of a partition was changed by hand.
    PartitionSet {
        /// Which.
        part: PartIdx,
        /// The new state.
        state: PartitionState,
    },
    /// Priorities were recomputed.
    Reprioritized(Vec<(JobId, u32)>),
    /// From now on allocations on these nodes refer to these layouts, see
    /// [`crate::cluster::NodeConfig::layout`].
    Layouts(Vec<(NodeIdx, String)>),
    /// A scope was opened.
    ScopeOpened {
        /// Whose.
        uid: u32,
        /// Its path.
        path: String,
        /// Its limits.
        limits: Box<Limits>,
        /// When.
        at: Time,
    },
    /// A scope is over, with everything below it.
    ScopeEnded {
        /// Whose.
        uid: u32,
        /// Its path.
        path: String,
        /// Why.
        why: End,
        /// When.
        at: Time,
    },
    /// A scope goes on although too many jobs have failed alike.
    ScopeResumed {
        /// Whose.
        uid: u32,
        /// Its path.
        path: String,
    },
    /// An attempt of a job is over, and this is what its scope pays for it.
    ScopeSpent {
        /// The job.
        job: JobId,
        /// What it took.
        cost: Cost,
    },
    /// Scopes that were over were dropped from memory.
    ScopesForgotten {
        /// Whose.
        uid: u32,
        /// Their paths.
        paths: Vec<String>,
    },
    /// A reservation was created or changed.
    Reserved(Box<Reservation>),
    /// A reservation was deleted, or is over.
    Unreserved(String),
    /// The accounts or what they used changed.
    Accounts(Box<crate::acct::Change>),
    /// A running job holds other licences from now on.
    Relicensed {
        /// Which.
        job: JobId,
        /// Their names, and how many of each.
        licenses: Vec<(String, u32)>,
    },
    /// The cancellation of a job was taken back. One that never ran waits again where it was;
    /// one that ran is queued for another attempt, at once or once its nodes are done with it.
    Undone {
        /// The run that was cancelled.
        run: Run,
        /// When.
        at: Time,
    },
    /// The latest accepted report for this run. Recovery uses the same clock sample.
    Work {
        /// The reporting attempt.
        run: Run,
        /// When the controller recorded it.
        at: Time,
        /// Full application state after the report.
        work: Box<crate::work::Work>,
        /// The public change, independent of later updates in the same commit.
        notice: crate::work::Notice,
    },
    /// A change of service membership or confirmed checkpoint.
    Service(Box<crate::service::Membership>),
    /// A durable sweep transition. A grant is not delivered before commit.
    Sweep {
        /// The allocation attempt.
        run: Run,
        /// The controller's decision time.
        at: Time,
        /// The exact transition, including the task fence.
        change: Box<crate::sweep::Change>,
    },
    /// Measured demand of a completed GPU workload.
    GpuProfile {
        /// The reporting attempt.
        run: Run,
        /// Completion time.
        at: Time,
        /// The observed demand across its device samples.
        load: crate::pairing::Load,
    },
    /// Sum of sampled peaks over the exclusive nodes of a successful attempt.
    PowerProfile {
        /// The attempt.
        run: Run,
        /// Completion time.
        at: Time,
        /// Watts across the allocation.
        watts: u32,
    },
    /// Bind a logical job at its home or revoke it at either site.
    Routed {
        /// Site-local identity.
        uid: u32,
        /// Signed only after this record is durable.
        route: Box<crate::federation::Route>,
        /// Future dispatches must be refused.
        cancel: bool,
    },
    /// A verified result committed with its content.
    Artifact(Box<crate::artifact::Artifact>),
    /// One measured controller operation for an open attempt.
    Phase {
        /// The attempt observed.
        run: Run,
        /// The measurement, independent of the recovery clock.
        interval: crate::trace::Interval,
    },
    /// Changed age slots of pending attempts, recorded together for the pass.
    Accrual(Vec<(Run, crate::accrual::Clock)>),
    /// A prerequisite has cleared. Switch waits and priority start here.
    Eligible {
        /// The exact pending attempt.
        run: Run,
        /// Controller time at this transition.
        at: Time,
    },
    /// An extra notification, a durable dispatch claim, or a provider result.
    Mail(crate::mail::Change),
    /// New reboot ticket, transition, cancellation or release.
    Reboot(NodeIdx, Option<crate::reboot::Record>),
    /// Positive evidence from the original daemon spool.
    MemoryReleased(NodeIdx, Run),
    /// A crontab was installed, removed, or fired.
    Crontab(crate::scron::ScronChange),
    /// A trigger was registered, armed, disarmed, fired, or cleared.
    Trigger(crate::trigger::TriggerEvent),
    /// The suspension cause of an already-suspended job changed.
    SuspendUpdated {
        /// Which job.
        job: JobId,
        /// New suspension cause.
        cause: SuspendCause,
        /// When the cause changed.
        at: Time,
    },
    /// Monotonic HA leader election epoch fence (Format 7).
    EpochFence {
        /// New or confirmed leader epoch.
        epoch: u64,
        /// Controller time when fenced.
        at: Time,
    },
    /// Dynamic node lifecycle transition (Format 7).
    DynamicNode(crate::dynamic_nodes::DynamicNodeEvent),
    /// Durable ecosystem coordinator transition (Format 7).
    Ecosystem(Box<crate::machine::ecosystem::EcosystemEvent>),
    /// A pending or running job's node count was resized (Format 7).
    JobResized {
        /// Which job.
        job: JobId,
        /// New requested minimum node count.
        min_nodes: u32,
        /// New requested maximum node count.
        max_nodes: Option<u32>,
        /// Updated allocation for a running job (`None` for a pending job).
        alloc: Option<Arc<Alloc>>,
        /// Active rank bitset matching `alloc` (`None` for a pending job).
        active: Option<crate::bits::BitSet>,
        /// Newly added rank indices in `alloc` (for launch/audit).
        added: Vec<u32>,
        /// Nodes removed from the running allocation (for release/audit).
        removed: Vec<NodeIdx>,
    },
    /// Live mutable partition configuration updated (Format 7).
    PartitionConfigUpdated {
        /// Which partition.
        part: PartIdx,
        /// Override patch merged into `State::part_overrides`.
        override_patch: Box<crate::cluster::PartitionOverride>,
    },
}
