//! Messages between a client that runs tasks and the nodes that run them.
//!
//! The first message of a client is a [`Knock`], over a unix socket to the node daemon if that
//! is on its own host, and otherwise through the tunnel between hosts. The daemon passes the
//! whole connection on to the shepherd of the job and is then out of the way.
//!
//! With a knock on its own host a client passes its standard input, output and error as
//! descriptors, in that order. A step with a single task is given them directly. Otherwise,
//! and always across hosts, output comes back as [`FromStep::Output`].

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::ids::{JobId, Run};
use crate::job::{Exit, NodeEnd};
use crate::msg::RunInfo;
use crate::spec::{GresReq, MemReq, Stdio, TaskOptions};
use crate::time::Span;

#[cfg(test)]
mod tests;

/// The first message of a client on the node daemon's socket.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Knock {
    /// The client of an interactive job is ready: start its tasks on this node. The daemon
    /// waits for the launch order if the client is faster.
    Attach(Run),
    /// Run a step in an existing allocation. Answered with `Granted`, possibly after
    /// `Waiting`; the tasks of the first node are started at once.
    Step(Box<StepRequest>),
    /// Start the part of a granted step that belongs to this node.
    Join(Box<StepPart>),
}

/// A request to run a step.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StepRequest {
    /// The job to run it in.
    pub job: JobId,
    /// The step.
    pub spec: StepSpec,
    /// Fail at once instead of waiting for resources of the job to become free.
    pub immediate: bool,
}

/// What a step runs and what it needs from its job.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepSpec {
    /// Name for accounting.
    pub name: String,
    /// Command and arguments.
    pub argv: Vec<String>,
    /// Working directory.
    pub cwd: String,
    /// Environment, NUL-terminated `NAME=value` strings.
    pub env: Vec<u8>,
    /// File mode creation mask.
    pub umask: u32,
    /// `--ntasks`.
    pub ntasks: Option<u32>,
    /// `--nodes`.
    pub nodes: Option<u32>,
    /// `--ntasks-per-node`.
    pub ntasks_per_node: Option<u32>,
    /// `--cpus-per-task`.
    pub cpus_per_task: Option<u32>,
    /// Memory; the step may use all of the job's if absent.
    pub mem: Option<MemReq>,
    /// Generic resources; the step sees all of the job's if absent.
    pub gres: Option<Vec<GresReq>>,
    /// `--overlap`: share resources with other steps instead of waiting for them.
    pub overlap: bool,
    /// Files for the standard streams. A stream without a file belongs to the client.
    pub stdio: Stdio,
    /// Labels, buffering, terminal.
    pub tasks: TaskOptions,
    /// `--time` of the step.
    pub limit: Option<Span>,
}

/// The tasks of a step on one node.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepNode {
    /// Position of the node in the job.
    pub rank: u32,
    /// Number of its first task. Tasks are numbered consecutively across nodes.
    pub first_task: u32,
    /// Number of tasks.
    pub tasks: u32,
    /// Hardware threads for them.
    pub cpus: u32,
}

/// A granted step, as told to the other nodes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StepPart {
    /// The run it belongs to.
    pub run: Run,
    /// Its number.
    pub step: u32,
    /// What to run.
    pub spec: StepSpec,
    /// Where all of its tasks are.
    pub layout: Vec<StepNode>,
}

/// From a client to the shepherd, after the knock.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToStep {
    /// Data for the tasks' standard input. Not used if the descriptor was passed directly.
    Stdin(Vec<u8>),
    /// End of standard input.
    StdinEnd,
    /// Send a signal to every task.
    Signal(i32),
    /// The client's terminal has a new size (rows, columns).
    Resize(u16, u16),
}

/// From the shepherd to a client.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum FromStep {
    /// The job's resources are in use by other steps; the request is queued.
    Waiting,
    /// The step may run.
    Granted {
        /// The job.
        #[serde(with = "crate::format::grant")]
        info: Arc<RunInfo>,
        /// The step's number.
        step: u32,
        /// Where its tasks go. The client joins every node but the first.
        layout: Vec<StepNode>,
    },
    /// The tasks of this node are running.
    Started,
    /// Output of a task.
    Output {
        /// Standard error rather than output.
        err: bool,
        /// Which task.
        task: u32,
        /// The bytes. Whole lines unless `--unbuffered` was given.
        data: Vec<u8>,
    },
    /// A task ended.
    TaskExit {
        /// Which task.
        task: u32,
        /// How.
        exit: Exit,
    },
    /// All tasks of this node ended. Nothing follows.
    Ended {
        /// The worst exit status.
        exit: Exit,
        /// What ended them.
        end: NodeEnd,
        /// Explanation.
        note: Option<String>,
    },
    /// The step cannot run, and why. Nothing follows.
    Refused(String),
}
