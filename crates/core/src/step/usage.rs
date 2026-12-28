//! What the processes of a job's steps use on a node while they run. The node measures it when
//! somebody asks, for `sstat` and for `sacct` of a running job.

use serde::{Deserialize, Serialize};

use crate::job::{Step, StepId};
use crate::time::Time;

/// What one node knows about the steps of a job.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeUsage {
    /// The steps that run here.
    pub steps: Vec<StepUsage>,
    /// The records of the steps that are over here, if they were asked for.
    pub over: Vec<Step>,
}

/// The part of a running step that is on one node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepUsage {
    /// Which step.
    pub id: StepId,
    /// Its name.
    pub name: String,
    /// When it started.
    pub start: Time,
    /// Its processes are stopped, by `scontrol suspend` for one.
    pub stopped: bool,
    /// Tasks of the step on all of its nodes.
    pub ntasks: u32,
    /// Hardware threads that it holds here.
    pub cpus: u32,
    /// The tasks of the step that are here, or were.
    pub tasks: Vec<TaskUsage>,
    /// For the step that the job's GPU figures count for: the most memory that the job has
    /// held on its GPUs in MB, and how long their kernels ran in microseconds.
    pub gpu: Option<(u64, u64)>,
}

/// One task and the processes it has started.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskUsage {
    /// Its number.
    pub task: u32,
    /// The processes that run, the task's own first; none once it has ended.
    pub pids: Vec<u32>,
    /// User and system CPU time in microseconds.
    pub cpu_us: u64,
    /// Peak resident memory in KB.
    pub rss_kb: u64,
    /// Peak virtual memory in KB.
    pub vsize_kb: u64,
    /// Major page faults.
    pub pages: u64,
    /// Bytes read from storage.
    pub read_bytes: u64,
    /// Bytes written to storage.
    pub write_bytes: u64,
}
