//! What a client asks of the controller, and what it is told back.

use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::RunInfo;
use crate::cluster::PartitionState;
use crate::ids::JobId;
use crate::job::{ArrayTask, Exit, Job, Reason};
use crate::sched::Change;
use crate::scope::{Cost, Limits};
use crate::spec::{Dependency, JobSpec, TaskRange};
use crate::time::{Span, Time};

/// Names a job, a whole array or some tasks of an array.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobSel {
    /// A job id. The id of an array means all of its tasks unless `tasks` says otherwise.
    pub job: JobId,
    /// Task indices, for `123_4` and `123_[1-3]`.
    pub tasks: Option<Vec<TaskRange>>,
}

impl JobSel {
    /// Selects a job, or an array with all its tasks.
    pub const fn job(job: JobId) -> Self {
        Self { job, tasks: None }
    }

    /// True if the selection names a job with this id and place in an array.
    pub fn names(&self, id: JobId, array: Option<ArrayTask>) -> bool {
        array.is_some_and(|a| a.base == self.job && self.includes(Some(a.task)))
            || (id == self.job && self.tasks.is_none())
    }

    /// True if the selection covers an array task with this index.
    pub fn includes(&self, task: Option<u32>) -> bool {
        match (&self.tasks, task) {
            (None, _) => true,
            (Some(_), None) => false,
            (Some(ranges), Some(t)) => ranges.iter().any(|r| {
                (r.first..=r.last).contains(&t) && (t - r.first).is_multiple_of(r.step.max(1))
            }),
        }
    }
}

impl fmt::Display for JobSel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.job)?;
        match self.tasks.as_deref() {
            None => Ok(()),
            Some([r]) if r.first == r.last => write!(f, "_{}", r.first),
            Some(ranges) => {
                write!(f, "_[")?;
                for (i, r) in ranges.iter().enumerate() {
                    let sep = if i > 0 { "," } else { "" };
                    write!(f, "{sep}{}", r.first)?;
                    if r.last > r.first {
                        write!(f, "-{}", r.last)?;
                    }
                    if r.step > 1 {
                        write!(f, ":{}", r.step)?;
                    }
                }
                write!(f, "]")
            }
        }
    }
}

/// Which processes of a job a signal is for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SignalScope {
    /// Every step except the batch script.
    #[default]
    Steps,
    /// Only the batch shell.
    Batch,
    /// The batch script with its children, and every step.
    Full,
    /// One step.
    Step(u32),
}

/// A change to a job, from `scontrol update`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobChange {
    /// `TimeLimit`.
    Limit(Span),
    /// `Priority`; fixes the priority.
    Priority(u32),
    /// `Nice`.
    Nice(i32),
    /// `Name`.
    Name(String),
    /// `Comment`.
    Comment(Option<String>),
    /// `StartTime`.
    Begin(Time),
    /// `Dependency`.
    Dependency(Option<Dependency>),
    /// `Partition`.
    Partitions(Vec<String>),
    /// `Requeue`.
    Requeue(bool),
    /// `ArrayTaskThrottle`; zero lifts the limit.
    Throttle(u32),
    /// `ReservationName`.
    Reservation(Option<String>),
    /// `Account`.
    Account {
        /// The account.
        name: String,
        /// The job's association in it, zero for none. Filled in by the controller.
        assoc: u32,
    },
    /// `QOS`.
    Qos(String),
}

/// What `scontrol update NodeName=... State=...` asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NodeTarget {
    /// `RESUME`, `IDLE`, `UNDRAIN`: back into service.
    Resume,
    /// `DRAIN`.
    Drain,
    /// `DOWN`.
    Down,
}

/// Something a client asks the controller to do.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    /// Queue a job. Its script and environment have already been stored.
    Submit(Box<JobSpec>),
    /// Check a job as `Submit` would, without queueing it.
    TestSubmit(Box<JobSpec>),
    /// End jobs, or send them a signal other than SIGKILL.
    Cancel {
        /// The jobs.
        jobs: Vec<JobSel>,
        /// `None` ends the jobs.
        signal: Option<i32>,
        /// Who receives the signal.
        scope: SignalScope,
    },
    /// Put jobs on hold.
    Hold {
        /// The jobs.
        jobs: Vec<JobSel>,
        /// `uhold`: a hold the owner can release, even if an operator places it.
        as_user: bool,
    },
    /// Take jobs off hold.
    Release(Vec<JobSel>),
    /// Send batch jobs back to the queue.
    Requeue {
        /// The jobs.
        jobs: Vec<JobSel>,
        /// `requeuehold`.
        hold: bool,
        /// `incomplete`: leave finished jobs alone.
        incomplete: bool,
    },
    /// Stop (true) or continue (false) the processes of running jobs.
    Suspend {
        /// The jobs.
        jobs: Vec<JobSel>,
        /// Stop or continue.
        on: bool,
    },
    /// Change jobs.
    Update {
        /// The jobs.
        jobs: JobSel,
        /// The changes, applied in order.
        changes: Vec<JobChange>,
    },
    /// Change the state of nodes.
    UpdateNode {
        /// Node names.
        nodes: Vec<String>,
        /// New state.
        state: Option<NodeTarget>,
        /// New reason.
        reason: Option<String>,
    },
    /// Change the state of a partition.
    UpdatePartition {
        /// Partition name.
        name: String,
        /// New state.
        state: PartitionState,
    },
    /// Send a [`JobEvent`] for every further change of a job until it is final.
    Watch(JobId),
    /// The client of an interactive job is back after losing the controller.
    Reattach(JobId),
    /// `salloc` is done with its allocation.
    Relinquish {
        /// The job.
        job: JobId,
        /// How its command ended.
        exit: Exit,
    },
    /// Open a scope with these limits, unless there is one with this path already.
    OpenScope {
        /// Its path.
        path: String,
        /// Its limits.
        limits: Box<Limits>,
    },
    /// End a scope with all of its jobs.
    EndScope(String),
    /// Let a scope go on in which too many jobs have failed alike.
    ResumeScope(String),
    /// Create a reservation, or change one. Answered by [`Reply::Reserved`].
    Reserve(Box<ReserveSpec>),
    /// Delete a reservation.
    Unreserve(String),
    /// Change the accounts, as `sacctmgr` does. Answered by [`Reply::Accounted`].
    Account {
        /// What to do.
        op: Box<crate::acct::op::Op>,
        /// False only says what would be done.
        commit: bool,
    },
}

/// What `scontrol create reservation` and `scontrol update ReservationName=...` say.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReserveSpec {
    /// `ReservationName`; one is made up if there is none.
    pub name: Option<String>,
    /// Change the reservation of this name. What is absent here stays as it is.
    pub update: bool,
    /// `StartTime`.
    pub start: Option<Time>,
    /// `EndTime`.
    pub end: Option<Time>,
    /// `Duration`.
    pub duration: Option<Span>,
    /// `Nodes`: names.
    pub nodes: Option<Vec<String>>,
    /// `NodeCnt`: any nodes that are free then, instead of `nodes`.
    pub count: Option<u32>,
    /// `PartitionName`: where to look for them.
    pub partition: Option<String>,
    /// `Users`.
    pub uids: Option<Vec<u32>>,
    /// `Groups`.
    pub gids: Option<Vec<u32>>,
    /// `MAINT`: the nodes are to be worked on. May overlap other reservations.
    pub maintenance: Option<bool>,
    /// `HOURLY`, `DAILY`, `WEEKLY`: comes again after this time; `Some(None)`: no longer.
    pub every: Option<Option<Span>>,
    /// `IGNORE_JOBS`: jobs may be running there when it begins.
    pub ignore_jobs: bool,
    /// `OVERLAP`: may overlap other reservations.
    pub overlap: bool,
}

/// Machine-readable part of an error. The text is what Slurm prints for the same mistake.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ErrorCode {
    /// No such job.
    InvalidJobId,
    /// The job is over or on its way out.
    AlreadyDone,
    /// Not the owner and not an operator.
    AccessDenied,
    /// No such partition.
    InvalidPartition,
    /// The partition does not take jobs.
    PartitionUnavailable,
    /// The caller may not use the partition.
    PartitionAccess,
    /// No node could ever satisfy the request.
    NodeConfig,
    /// No node has that much memory.
    Memory,
    /// Unknown or contradictory generic resource.
    Gres,
    /// No such node.
    InvalidNodeName,
    /// The time limit is above the partition's and limits are enforced.
    TimeLimit,
    /// The node count is outside the partition's range and limits are enforced.
    NodeCount,
    /// The dependency names an unknown job or makes no sense.
    Dependency,
    /// Bad `--array`.
    Array,
    /// The controller holds as many jobs as it may.
    TooManyJobs,
    /// The job is pending, so the operation makes no sense.
    Pending,
    /// Only batch jobs can do this.
    BatchOnly,
    /// The job was submitted with `--no-requeue`.
    NotRequeueable,
    /// The job is not running.
    NotRunning,
    /// Not a node state one can ask for, or a reason is missing.
    NodeState,
    /// The node cannot go from its state to the requested one.
    NodeTransition,
    /// The requested change is not possible for a job in this state.
    JobState,
    /// The daemon runs without root and only serves its own user.
    WrongUser,
    /// The feature does not exist here.
    Unsupported,
    /// Malformed request.
    Invalid,
    /// Something failed inside the controller.
    Internal,
    /// `--constraint` names a feature that no node has.
    Feature,
    /// There is no such scope.
    ScopeUnknown,
    /// The scope is over.
    ScopeEnded,
    /// Too many jobs of the scope have failed in the same way.
    ScopeStopped,
    /// What is left of the budget of the scope is not enough.
    Budget,
    /// The scope has as many jobs as it may.
    ScopeJobs,
    /// The scope submits faster than it may.
    Rate,
    /// The partition takes only jobs that belong to a scope.
    ScopeRequired,
    /// The key belongs to a job that was something else.
    KeyReused,
    /// There is no such reservation, or it makes no sense.
    Reservation,
    /// The user may not use the reservation.
    ReservationAccess,
    /// Jobs or other reservations are in the way of a reservation, or jobs run in it.
    ReservationBusy,
    /// The user has no such account, or none for the partition.
    InvalidAccount,
    /// There is no such QOS, or the user may not use it.
    InvalidQos,
    /// A limit of an association or a QOS would be broken.
    AccountingPolicy,
}

impl ErrorCode {
    /// A name for programs. It never changes.
    pub const fn name(self) -> &'static str {
        match self {
            Self::InvalidJobId => "INVALID_JOB_ID",
            Self::AlreadyDone => "ALREADY_DONE",
            Self::AccessDenied => "ACCESS_DENIED",
            Self::InvalidPartition => "INVALID_PARTITION",
            Self::PartitionUnavailable => "PARTITION_UNAVAILABLE",
            Self::PartitionAccess => "PARTITION_ACCESS",
            Self::NodeConfig => "NODE_CONFIG",
            Self::Memory => "MEMORY",
            Self::Gres => "GRES",
            Self::InvalidNodeName => "INVALID_NODE_NAME",
            Self::TimeLimit => "TIME_LIMIT",
            Self::NodeCount => "NODE_COUNT",
            Self::Dependency => "DEPENDENCY",
            Self::Array => "ARRAY",
            Self::TooManyJobs => "TOO_MANY_JOBS",
            Self::Pending => "PENDING",
            Self::BatchOnly => "BATCH_ONLY",
            Self::NotRequeueable => "NOT_REQUEUEABLE",
            Self::NotRunning => "NOT_RUNNING",
            Self::NodeState => "NODE_STATE",
            Self::NodeTransition => "NODE_TRANSITION",
            Self::JobState => "JOB_STATE",
            Self::WrongUser => "WRONG_USER",
            Self::Unsupported => "UNSUPPORTED",
            Self::Invalid => "INVALID",
            Self::Internal => "INTERNAL",
            Self::Feature => "FEATURE",
            Self::ScopeUnknown => "SCOPE_UNKNOWN",
            Self::ScopeEnded => "SCOPE_ENDED",
            Self::ScopeStopped => "SCOPE_STOPPED",
            Self::Budget => "BUDGET_EXHAUSTED",
            Self::ScopeJobs => "SCOPE_JOBS",
            Self::Rate => "RATE_LIMITED",
            Self::ScopeRequired => "SCOPE_REQUIRED",
            Self::KeyReused => "KEY_REUSED",
            Self::Reservation => "RESERVATION",
            Self::ReservationAccess => "RESERVATION_ACCESS",
            Self::ReservationBusy => "RESERVATION_BUSY",
            Self::InvalidAccount => "INVALID_ACCOUNT",
            Self::InvalidQos => "INVALID_QOS",
            Self::AccountingPolicy => "ACCOUNTING_POLICY",
        }
    }

    /// The message Slurm prints.
    pub const fn text(self) -> &'static str {
        match self {
            Self::InvalidJobId => "Invalid job id specified",
            Self::AlreadyDone => "Job/step already completing or completed",
            Self::AccessDenied => "Access/permission denied",
            Self::InvalidPartition => "Invalid partition name specified",
            Self::PartitionUnavailable => "Required partition not available (inactive or drain)",
            Self::PartitionAccess => "User's group not permitted to use this partition",
            Self::NodeConfig => "Requested node configuration is not available",
            Self::Memory => "Memory specification can not be satisfied",
            Self::Gres => "Invalid generic resource (gres) specification",
            Self::InvalidNodeName => "Invalid node name specified",
            Self::TimeLimit => "Requested time limit is invalid (missing or exceeds some limit)",
            Self::NodeCount => "Node count specification invalid",
            Self::Dependency => "Job dependency problem",
            Self::Array => "Invalid job array specification",
            Self::TooManyJobs => "Slurm temporarily unable to accept job, sleeping and retrying",
            Self::Pending => "Job is pending execution",
            Self::BatchOnly => "Only batch jobs are accepted or processed",
            Self::NotRequeueable => "Requested operation is presently disabled",
            Self::NotRunning => "Job is not running",
            Self::NodeState => "Invalid node state specified",
            Self::NodeTransition => "Invalid node state transition",
            Self::JobState => "Requested operation not supported on this job in its state",
            Self::WrongUser => "Invalid user id",
            Self::Unsupported => "Requested operation not supported on this system",
            Self::Invalid => "Invalid request",
            Self::Internal => "Unspecified error",
            Self::Feature => "Invalid feature specification",
            Self::ScopeUnknown => "Invalid scope specified",
            Self::ScopeEnded => "The scope is over",
            Self::ScopeStopped => "The scope was stopped after repeated failures",
            Self::Budget => "The budget of the scope is exhausted",
            Self::ScopeJobs => "The scope has as many jobs as it may",
            Self::Rate => "The scope submits jobs faster than it may",
            Self::ScopeRequired => "This partition only takes jobs that belong to a scope",
            Self::KeyReused => "The key belongs to another job",
            Self::Reservation => "Requested reservation is invalid",
            Self::ReservationAccess => "Access denied to requested reservation",
            Self::ReservationBusy => "Requested nodes are busy",
            Self::InvalidAccount => "Invalid account or account/partition combination specified",
            Self::InvalidQos => "Invalid qos specification",
            Self::AccountingPolicy => {
                "Job violates accounting/QOS policy (job submit limit, user's size and/or time \
                 limits)"
            }
        }
    }
}

/// What would make a refused request acceptable.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Remedy {
    /// This change.
    Change(Change),
    /// One of these partitions.
    Partitions(Vec<String>),
    /// The same request after this time.
    Later(Span),
}

/// An error for a client, with an optional explanation beyond Slurm's text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiError {
    /// What went wrong.
    pub code: ErrorCode,
    /// Details worth telling the user.
    pub detail: Option<String>,
    /// What each by itself would help, if anything obvious does.
    pub remedies: Vec<Remedy>,
    /// The limit that a submission would break.
    pub limit: Option<Reason>,
}

impl ApiError {
    /// An error with an explanation.
    pub fn new(code: ErrorCode, detail: impl Into<String>) -> Self {
        Self {
            detail: Some(detail.into()),
            ..code.into()
        }
    }

    /// The same error with something that would help.
    #[must_use]
    pub fn or(mut self, remedy: Remedy) -> Self {
        self.remedies.push(remedy);
        self
    }
}

impl From<ErrorCode> for ApiError {
    fn from(code: ErrorCode) -> Self {
        Self {
            code,
            detail: None,
            remedies: Vec::new(),
            limit: None,
        }
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code.text())
    }
}

impl std::error::Error for ApiError {}

/// The controller's answer to a [`Request`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Reply {
    /// The job was queued.
    Submitted {
        /// Its id, or the id of the array.
        job: JobId,
        /// Number of array tasks; zero for a plain job.
        tasks: u32,
        /// It was submitted before with the same key; nothing was queued now.
        known: bool,
    },
    /// The whole request failed.
    Refused(ApiError),
    /// Where and when a tested job would start.
    Estimate {
        /// Expected start.
        start: Time,
        /// Partition.
        partition: String,
        /// Node names.
        nodes: Vec<String>,
        /// Hardware threads it would get.
        cpus: u32,
        /// What it takes if it runs for as long as it may.
        cost: Cost,
        /// What is left of the budget of its scope, where there is one.
        left: (Option<Span>, Option<Span>),
    },
    /// The reservation of this name was created or changed.
    Reserved(String),
    /// What became of each named job. An empty list means everything went well.
    Failed(Vec<(JobSel, ApiError)>),
    /// Something happened to a watched job.
    Event(JobEvent),
    /// What a change to the accounts did, or would do.
    Accounted(Result<crate::acct::Outcome, String>),
}

/// News about a job for its client.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum JobEvent {
    /// The job did not start at once.
    Waiting(Reason),
    /// The job started.
    Started(Arc<RunInfo>),
    /// The job went back to the queue.
    Requeued,
    /// The job is over and its record is stored. No further events follow.
    Finished(Box<Job>),
}
