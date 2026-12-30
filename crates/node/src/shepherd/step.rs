//! A step: the batch script, or the tasks of one `srun` on this node. How its processes are
//! started, where their input and output go, and how it ends.

mod affinity;
mod end;
mod hca;
mod pmi;
mod rank;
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
use std::sync::Arc;
use std::time::Instant;

use purr_core::job::{Exit, JobState, NodeEnd, StepId, Usage};
use purr_core::multiprog::Programs;
use purr_core::spec::{Stdio, TaskOptions};
use purr_core::step::{Extras, StepNode, TaskUsage};
use purr_core::time::{Span, Time};

use super::client::Client;
use super::requests::Claim;
use super::watch::Audience;
use super::{Kill, Measured, Shepherd, now};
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
    memory: Option<purr_sys::spawn::MemoryPolicy>,
    visible: Option<crate::gpu::Visibility>,
    hca: Option<hca::Binding>,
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
    /// What else was asked for.
    pub(super) extras: Arc<Extras>,
    /// The file of `--multi-prog`, read.
    pub(super) programs: Option<Arc<Programs>>,
}

impl Plan {
    fn oci<'a>(&'a self, job: &'a purr_core::spec::JobSpec) -> Option<&'a purr_core::oci::Bundle> {
        // Exact debug sessions enter the already-running target's pinned kernel
        // runtime rather than spawning a new OCI container wrapper.
        if self.extras.oci.is_none()
            && self.extras.rank_slot.is_some()
            && self.extras.debug_pin.is_some()
        {
            return None;
        }
        self.extras.oci.as_ref().or(job.oci.as_ref())
    }

    pub(super) fn ntasks(&self) -> u32 {
        self.layout.iter().map(|n| n.tasks).sum()
    }

    /// The program that was sent to a node for this step, if one was, as `srun --bcast` names
    /// it there.
    pub(super) fn sent_program(&self, node: &str) -> Option<String> {
        let program = self.extras.program.as_ref()?;
        let StepId::Num(step) = self.id else {
            return None;
        };
        let path = &program.path;
        Some(if program.per_node {
            format!("{path}.{step}_{node}")
        } else {
            path.clone()
        })
    }

    pub(super) fn here(&self, rank: usize) -> Option<StepNode> {
        self.layout
            .iter()
            .find(|n| n.rank as usize == rank)
            .copied()
    }
}

impl Shepherd {
    /// Fail before accepting a step, and again on the launching node.
    pub(super) fn check_oci(&self, plan: &Plan) -> Result<(), &'static str> {
        let spec = &self.info.spec;
        let Some(bundle) = plan.oci(spec) else {
            return Ok(());
        };
        bundle.admit(spec, &self.order.params)?;
        if spec.oci.as_ref().is_some_and(|job| job != bundle) {
            return Err("a step cannot replace the allocation's OCI bundle");
        }
        if !self.root
            || self.group.is_none()
            || self.tenant.is_some()
            || self.equipment.is_some()
            || self
                .order
                .cgroups
                .as_ref()
                .is_none_or(|g| !g.cpuset || !g.memory)
            || self
                .info
                .alloc
                .nodes
                .iter()
                .any(|n| !n.devices.is_empty() || n.mem_mb == 0)
        {
            return Err("OCI requires system-managed CPU and memory cgroups without devices");
        }
        let extras = &plan.extras;
        if extras.task_prolog.is_some()
            || extras.task_epilog.is_some()
            || extras.multi_prog.is_some()
            || extras.rank_slot.is_some()
            || extras.debug_pin.is_some()
            || extras.program.is_some()
            || extras.x11.is_some()
            || extras.held
            || plan.tasks.pty.is_some()
            || pmi::asked(plan).is_some()
            || plan.env.split(|b| *b == 0).any(|e| {
                e.strip_prefix(b"PURR_HCA_BIND=")
                    .is_some_and(|m| m != b"none")
            })
            || plan
                .argv
                .windows(2)
                .any(|pair| pair[0] == "pool" && matches!(pair[1].as_str(), "_worker" | "_launch"))
        {
            return Err(
                "OCI cannot combine with task hooks, PMI, HCA, rank sessions, terminals, pools or staged programs",
            );
        }
        Ok(())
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
    /// The binding installed by the shepherd before exec. A rank shell
    /// can reuse it without inspecting the target's process state.
    binding: rank::Binding,
    pidfd: Option<(u64, OwnedFd)>,
    status: Option<(u64, UnixStream)>,
    pub(super) exit: Option<Exit>,
    /// What it used, once it is over.
    pub(super) used: Option<TaskUsage>,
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

// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal flags (waiting, recorded, holder, own_epilog, paused)
/// A step on this node.
pub(super) struct Step {
    pub(super) plan: Plan,
    /// Changes carried by tasks of this step and its task epilogs.
    pub(super) plugin_env: super::plugins::Changes,
    pub(super) client: Option<Client>,
    /// The standard streams the client passed.
    passed: Vec<OwnedFd>,
    feed: Option<Feed>,
    /// Waiting for resources of the job.
    pub(super) waiting: bool,
    /// Over, and its record taken.
    pub(super) recorded: bool,
    /// No task of it runs here: the job's first node only keeps what it takes from the job
    /// until its client is gone.
    pub(super) holder: bool,
    pub(super) start: Time,
    pub(super) tasks: Vec<Task>,
    pub(super) group: Option<Group>,
    /// Exact debug commands have no cgroup of their own. Only their
    /// dedicated monitor can signal and reap the command's descendants.
    debug: Option<purr_sys::spawn::debug::Guard>,
    pub(super) debug_check: Option<Instant>,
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
    /// The task epilog that runs now is that of `--task-epilog`.
    own_epilog: bool,
    /// The task epilog that runs once the one that runs now is done.
    next_epilog: Option<String>,
    used: Usage,
    /// Present only for steps observed on a GPU.
    pub(super) measured: Option<Box<Measured>>,
    /// RAPL package energy snapshot captured when this step was created.
    pub(super) rapl_start: Option<crate::energy::RaplSnapshot>,
    sampled_kb: u64,
    exit: Exit,
    /// Output is not read until the client has caught up.
    paused: bool,
    /// What connects the tasks of an MPI step.
    pmi: Option<Box<pmi::Pmi>>,
    /// Per-step X11 proxy socket multiplexer, when enabled on this node.
    pub(super) x11: Option<Box<super::x11_mux::StepX11Mux>>,
    /// Who reads along from elsewhere.
    pub(super) audience: Audience,
}

impl Step {
    pub(super) fn new(plan: Plan, client: Option<Client>, passed: Vec<OwnedFd>) -> Self {
        Self {
            plan,
            plugin_env: Vec::new(),
            client,
            passed,
            feed: None,
            waiting: false,
            recorded: false,
            holder: false,
            start: now(),
            tasks: Vec::new(),
            group: None,
            debug: None,
            debug_check: None,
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
            own_epilog: false,
            next_epilog: None,
            used: Usage::default(),
            measured: None,
            rapl_start: crate::energy::RaplSnapshot::capture(),
            sampled_kb: 0,
            exit: Exit::default(),
            paused: false,
            pmi: None,
            x11: None,
            audience: Audience::default(),
        }
    }

    /// True if it waits with its tasks until its client says to start them.
    pub(super) fn unstarted(&self) -> bool {
        self.holder && self.plan.extras.held && self.tasks.is_empty()
    }

    fn first_rank(&self, rank: usize) -> u32 {
        self.plan.here(rank).map_or(0, |n| n.first_task)
    }

    pub(super) fn all_exited(&self) -> bool {
        self.tasks
            .iter()
            .all(|t| t.exit.is_some() && t.status.is_none())
    }

    fn signal(&self, signal: i32) {
        if self.plan.extras.debug_pin.is_some() {
            if let Some(debug) = &self.debug {
                debug.signal(signal);
            }
            return;
        }
        match &self.group {
            Some(group) => {
                // On the clone fallback the child enters the cgroup itself.
                // A pending signal can beat that write. Use one membership
                // snapshot so an already listed task never gets it twice.
                if !self
                    .tasks
                    .iter()
                    .any(|t| t.status.is_some() && t.exit.is_none())
                {
                    return group.signal(signal);
                }
                let mut pids = group.pids();
                pids.sort_unstable();
                pids.dedup();
                for &pid in &pids {
                    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort signal to cgroup snapshot pid; process may already have exited
                    let _ = purr_sys::process::kill(pid as i32, signal);
                }
                for task in &self.tasks {
                    if task.status.is_some()
                        && task.exit.is_none()
                        && pids.binary_search(&task.pid).is_err()
                    {
                        signal_leader(task.pid, task.pidfd.as_ref().map(|(_, fd)| fd), signal);
                    }
                }
            }
            None => {
                for task in &self.tasks {
                    // An early order can reach the parent before setsid in
                    // the child. Its future process group does not exist yet.
                    signal_session(task.pid, task.pidfd.as_ref().map(|(_, fd)| fd), signal);
                    if task.exit.is_none() {
                        for pid in procfs::descendants(task.pid) {
                            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort signal to descendant pid; process may already have exited
                            let _ = purr_sys::process::kill(pid as i32, signal);
                        }
                    }
                }
            }
        }
    }

    fn alive(&self) -> bool {
        let running = self.tasks.iter().any(|t| t.exit.is_none());
        if running || self.plan.extras.debug_pin.is_some() {
            return running;
        }
        match &self.group {
            Some(group) => group.populated(),
            None => self
                .tasks
                .iter()
                .any(|t| purr_sys::process::kill(-(t.pid as i32), 0).is_ok()),
        }
    }
}

fn signal_session(pid: u32, fd: Option<&OwnedFd>, signal: i32) {
    if purr_sys::process::kill(-(pid as i32), signal)
        .is_err_and(|err| err.raw_os_error() == Some(libc::ESRCH))
    {
        signal_leader(pid, fd, signal);
    }
}

fn signal_leader(pid: u32, fd: Option<&OwnedFd>, signal: i32) {
    if let Some(fd) = fd {
        if let Some(named) = rustix::process::Signal::from_named_raw(signal) {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort pidfd signal; process may already have exited
            let _ = rustix::process::pidfd_send_signal(fd, named);
        } else {
            // Real-time signals have no named variant. The shepherd
            // owns this child and removes the pidfd when it reaps it.
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort realtime signal to owned child
            let _ = purr_sys::process::kill(pid as i32, signal);
        }
    }
}

#[test]
fn exact_debug_session_does_not_relaunch_job_oci_bundle() {
    let bundle = purr_core::oci::Bundle {
        path: "/image".into(),
        id: None,
    };
    let job = purr_core::spec::JobSpec {
        oci: Some(bundle.clone()),
        ..purr_core::spec::JobSpec::default()
    };
    let slot = purr_core::step::RankSlot {
        run: purr_core::ids::Run {
            job: purr_core::ids::JobId(1),
            attempt: 0,
        },
        node: 0,
        step: StepId::Batch,
        serial: 1,
        started: Time(0),
        rank: 0,
        pid: 42,
    };
    let plan_with = |extras: Extras| Plan {
        id: StepId::Num(0),
        name: "dbg".into(),
        argv: vec!["/bin/sh".into()],
        cwd: "/".into(),
        env: Vec::new(),
        umask: 0o022,
        stdio: Stdio::default(),
        tasks: TaskOptions::default(),
        layout: Vec::new(),
        cpus_per_task: Some(1),
        limit: None,
        overlap: true,
        extras: Arc::new(extras),
        programs: None,
    };
    assert_eq!(plan_with(Extras::default()).oci(&job), Some(&bundle));
    let legacy = Extras {
        rank_slot: Some(slot),
        ..Extras::default()
    };
    assert_eq!(plan_with(legacy).oci(&job), Some(&bundle));
    let exact = Extras {
        rank_slot: Some(slot),
        debug_pin: Some([7; 32]),
        ..Extras::default()
    };
    assert_eq!(plan_with(exact).oci(&job), None);
    let smuggled = Extras {
        rank_slot: Some(slot),
        debug_pin: Some([7; 32]),
        oci: Some(bundle.clone()),
        ..Extras::default()
    };
    assert_eq!(plan_with(smuggled).oci(&job), Some(&bundle));
}

#[test]
fn the_leader_receives_an_order_before_or_after_its_group_exists() -> io::Result<()> {
    use rustix::process::{Pid, PidfdFlags, pidfd_open};
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    for grouped in [false, true] {
        let mut cmd = std::process::Command::new("/bin/sleep");
        if grouped {
            cmd.process_group(0);
        }
        let mut child = cmd.arg("2").spawn()?;
        let fd = pidfd_open(Pid::from_child(&child), PidfdFlags::empty())?;
        signal_session(child.id(), Some(&fd), libc::SIGUSR2);
        assert_eq!(child.wait()?.signal(), Some(libc::SIGUSR2));
    }
    Ok(())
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
            if step.plan.extras.debug_pin.is_some() {
                // The command runs in its target step. Exclude the monitor.
                return;
            }
            let resident = match &step.group {
                Some(group) if memory => group.sample_memory(&mut step.used),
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
