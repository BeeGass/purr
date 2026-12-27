//! Facts about the cluster. The state is the result of applying them in order.
//!
//! Events record outcomes, never requests: replaying them runs no scheduler and asks no
//! node. They are written to the log, so variants may only be added, and only at the end.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::cluster::PartitionState;
use crate::ids::{JobId, NodeIdx, PartIdx, Run};
use crate::job::{Alloc, EndCause, Exit, Hold, JobState, Reason};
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
        /// Its time limit for this run, if its reservation ends before the one it asked for.
        cut: Option<Span>,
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
        /// Launch failures in a row so far.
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
}
