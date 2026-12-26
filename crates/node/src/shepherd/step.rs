//! A step: the batch script, or the tasks of one `srun` on this node. How its processes are
//! started, where their input and output go, and how it ends.

mod end;
mod relay;
mod start;
mod stdio;
mod task;

use std::collections::VecDeque;
use std::ffi::CString;
use std::fs::File;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::time::Instant;

use purr_core::job::{Exit, JobState, NodeEnd, StepId, Usage};
use purr_core::spec::{Stdio, TaskOptions};
use purr_core::step::StepNode;
use purr_core::time::{Span, Time};

use super::client::Client;
use super::requests::Claim;
use super::{Kill, Shepherd, now};
use crate::cgroup::Group;
use crate::gpu::Held;
use crate::procfs;

/// Why tasks could not be started here, and whether that is the job's doing or the node's.
/// A node that is blamed is drained, so it takes something no job can bring about.
struct Failed {
    end: NodeEnd,
    error: io::Error,
}

impl From<io::Error> for Failed {
    /// Nearly everything is built from what the job asked for.
    fn from(error: io::Error) -> Self {
        Self {
            end: NodeEnd::BadJob,
            error,
        }
    }
}

/// For what the node provides: cgroups, terminals, processes. A job can make those run out,
/// by using them up or by asking too little for itself.
fn node_trouble(error: io::Error) -> Failed {
    use io::ErrorKind::{OutOfMemory, StorageFull, WouldBlock};
    let spent = matches!(error.kind(), WouldBlock | OutOfMemory | StorageFull)
        || matches!(error.raw_os_error(), Some(libc::EMFILE | libc::ENFILE));
    let end = if spent {
        NodeEnd::BadJob
    } else {
        NodeEnd::BadNode
    };
    Failed { end, error }
}

/// The CPUs a task runs on, and what it says of that.
struct Placed {
    /// Empty to inherit the job's.
    cpus: Vec<usize>,
    announce: Option<[Vec<u8>; 2]>,
}

/// What a step runs, from the job or from a client's request.
#[derive(Clone, Debug)]
pub(super) struct Plan {
    pub(super) id: StepId,
    pub(super) name: String,
    pub(super) argv: Vec<String>,
    pub(super) cwd: String,
    pub(super) env: Vec<u8>,
    pub(super) umask: u32,
    pub(super) stdio: Stdio,
    pub(super) tasks: TaskOptions,
    /// Where the tasks of all its nodes are.
    pub(super) layout: Vec<StepNode>,
    pub(super) cpus_per_task: Option<u32>,
    pub(super) limit: Option<Span>,
    pub(super) overlap: bool,
}

impl Plan {
    fn ntasks(&self) -> u32 {
        self.layout.iter().map(|n| n.tasks).sum()
    }

    fn here(&self, rank: usize) -> Option<StepNode> {
        self.layout
            .iter()
            .find(|n| n.rank as usize == rank)
            .copied()
    }
}

struct Output {
    token: u64,
    pipe: OwnedFd,
    sink: Sink,
    /// The start of a line that has not ended yet.
    partial: Vec<u8>,
    /// The last piece sent did not end a line, so no label comes before the next.
    mid_line: bool,
}

/// Where output goes that passes through here.
enum Sink {
    Client,
    /// A file, once the task has opened it. Only for the labels.
    File(Option<File>),
}

struct Input {
    token: u64,
    pipe: OwnedFd,
    queue: VecDeque<u8>,
    /// Close once the queue is empty.
    closing: bool,
    watched: bool,
}

/// One process of a step.
pub(super) struct Task {
    pub(super) rank: u32,
    pub(super) pid: u32,
    pidfd: Option<(u64, OwnedFd)>,
    status: Option<(u64, UnixStream)>,
    pub(super) exit: Option<Exit>,
    output: [Option<Output>; 2],
    input: Option<Input>,
}

struct Terminal {
    token: u64,
    master: OwnedFd,
    queue: VecDeque<u8>,
    watched: bool,
}

/// The client's standard input as we read it, see [`super::input`].
struct Feed {
    pipe: OwnedFd,
    token: u64,
    /// Not while the tasks have enough of it waiting.
    watched: bool,
}

/// A step on this node.
pub(super) struct Step {
    pub(super) plan: Plan,
    pub(super) client: Option<Client>,
    /// The standard streams the client passed.
    passed: Vec<OwnedFd>,
    feed: Option<Feed>,
    /// Waiting for resources of the job.
    pub(super) waiting: bool,
    /// Over, and its record taken.
    pub(super) recorded: bool,
    start: Time,
    pub(super) tasks: Vec<Task>,
    group: Option<Group>,
    /// What it takes from the job on each of its nodes; empty if it shares.
    pub(super) claim: Vec<Claim>,
    pub(super) held: Vec<Held>,
    pub(super) deadline: Option<Instant>,
    pub(super) kill: Option<Kill>,
    /// Why it was ended, if it was.
    cause: Option<JobState>,
    /// The file its standard error goes to, for what Slurm writes there.
    notice: Option<File>,
    terminal: Option<Terminal>,
    pub(super) drain_until: Option<Instant>,
    /// The CPUs its tasks on this node are bound to, which other steps are kept off.
    bound: Vec<usize>,
    /// The processes of the task epilog that still run, and the watch on each.
    epilogs: Vec<(u32, u64, OwnedFd)>,
    /// Set once the task epilog runs: when it is ended, or looked at again.
    pub(super) epilog_until: Option<Instant>,
    used: Usage,
    sampled_kb: u64,
    exit: Exit,
    /// Output is not read until the client has caught up.
    paused: bool,
}

impl Step {
    pub(super) fn new(plan: Plan, client: Option<Client>, passed: Vec<OwnedFd>) -> Self {
        Self {
            plan,
            client,
            passed,
            feed: None,
            waiting: false,
            recorded: false,
            start: now(),
            tasks: Vec::new(),
            group: None,
            claim: Vec::new(),
            held: Vec::new(),
            deadline: None,
            kill: None,
            cause: None,
            notice: None,
            terminal: None,
            drain_until: None,
            bound: Vec::new(),
            epilogs: Vec::new(),
            epilog_until: None,
            used: Usage::default(),
            sampled_kb: 0,
            exit: Exit::default(),
            paused: false,
        }
    }

    fn first_rank(&self, rank: usize) -> u32 {
        self.plan.here(rank).map_or(0, |n| n.first_task)
    }

    pub(super) fn all_exited(&self) -> bool {
        self.tasks
            .iter()
            .all(|t| t.exit.is_some() && t.status.is_none())
    }

    /// Its processes, where no cgroup keeps track of them.
    fn processes(&self) -> Vec<i32> {
        // Every task leads a session, so its process group has its pid.
        let mut out: Vec<i32> = self.tasks.iter().map(|t| -(t.pid as i32)).collect();
        for task in self.tasks.iter().filter(|t| t.exit.is_none()) {
            out.extend(procfs::descendants(task.pid).into_iter().map(|p| p as i32));
        }
        out
    }

    fn signal(&self, signal: i32) {
        match &self.group {
            Some(group) => group.signal(signal),
            None => {
                for pid in self.processes() {
                    let _ = purr_sys::process::kill(pid, signal);
                }
            }
        }
    }

    fn alive(&self) -> bool {
        match &self.group {
            Some(group) => group.populated(),
            None => self
                .tasks
                .iter()
                .any(|t| purr_sys::process::kill(-(t.pid as i32), 0).is_ok()),
        }
    }
}

fn winsize(rows: u16, columns: u16) -> rustix::termios::Winsize {
    rustix::termios::Winsize {
        ws_row: rows,
        ws_col: columns,
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}

pub(super) fn c_string(s: impl Into<Vec<u8>>) -> io::Result<CString> {
    let nul = "a NUL byte in an argument or a name";
    CString::new(s).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, nul))
}

impl Shepherd {
    pub(super) fn signal_step(&mut self, serial: u32, signal: i32) {
        if let Some(step) = self.steps.get(&serial) {
            step.signal(signal);
        }
    }

    pub(super) fn sample_step(&mut self, serial: u32) {
        let memory = self.order.cgroups.as_ref().is_some_and(|t| t.memory);
        if let Some(step) = self.steps.get_mut(&serial) {
            let resident = match &step.group {
                Some(group) if memory => group.resident_kb(),
                _ => step
                    .tasks
                    .iter()
                    .flat_map(|t| std::iter::once(t.pid).chain(procfs::descendants(t.pid)))
                    .map(procfs::resident_kb)
                    .sum(),
            };
            step.sampled_kb = step.sampled_kb.max(resident);
        }
    }
}
