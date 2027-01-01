//! The shepherd: one process for each run on a node. It owns the job's cgroup, starts and
//! collects its processes, enforces its limits, runs its steps and writes its report. It does
//! not depend on the daemon: it listens for one, and without one the report waits in the run
//! directory.
//!
//! It may run as root while talking to users, so it opens, executes and signals nothing on
//! a user's word: files are opened by processes that already are the user.

mod adopt;
mod bind;
mod client;
mod end;
mod hooks;
mod input;
mod measured;
mod orders;
mod outcome;
mod phases;
mod plugins;
mod requests;
mod start;
mod step;
mod tail;
mod temporary;
mod throwaway;
mod timers;
mod transfer;
mod usage;
mod watch;
mod x11_mux;

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use purr_core::job::{Exit, NodeEnd, Step as Record, Usage};
use purr_core::msg::{RunInfo, SignalScope};
use purr_core::spec::JobKind;
use purr_core::time::{Span, Time};
use purr_net::Endpoint;
use purr_net::poll::{Poller, Ready, Waker};
use purr_sys::view::View;

use self::measured::Measured;
use self::step::Step;
use crate::cgroup::Group;
use crate::gpu::Gpus;
use crate::proto::{Order, ToShepherd};
use crate::{procfs, spool};

/// The least time between SIGTERM and SIGKILL, whatever `KillWait` says.
const GRACE: Duration = Duration::from_secs(5);
/// SIGKILL is repeated this often until nothing is left.
const AGAIN: Duration = Duration::from_millis(100);

/// What a token of the poller stands for.
#[derive(Clone, Copy, Debug)]
enum Source {
    Listener,
    Signals,
    Daemon,
    Prolog,
    Client(u32),
    Exit,
    Status(u32, usize),
    Output(u32, usize, usize),
    Input(u32, usize),
    Terminal(u32),
    Feed(u32),
    /// The PMI server of a step.
    Pmi(u32),
    /// The socket of a task that has not spoken to the server yet.
    PmiTask(u32, u32),
    Transfer(u32),
    /// The X11 proxy listener of a step.
    X11Listen(u32),
    /// An accepted X11 proxy client connection `(serial, channel)`.
    X11Conn(u32, u32),
}

/// Processes on their way out: signalled at first, killed once the grace time is over.
#[derive(Clone, Copy, Debug)]
struct Kill {
    /// When to send SIGKILL next.
    again: Instant,
    /// When to tell that they will not die.
    give_up: Instant,
}

/// The descriptors the shepherd waits for, and what each token stands for.
struct Watcher {
    poller: Poller,
    sources: HashMap<u64, Source>,
    token: u64,
}

impl Watcher {
    /// A token for a descriptor that may be watched later.
    fn reserve(&mut self, source: Source) -> u64 {
        self.token += 1;
        self.sources.insert(self.token, source);
        self.token
    }

    fn add(&mut self, fd: impl AsFd, source: Source) -> io::Result<u64> {
        let token = self.reserve(source);
        self.poller.add(fd, token, false)?;
        Ok(token)
    }

    fn remove(&mut self, token: u64, fd: impl AsFd) {
        self.sources.remove(&token);
        // It may not have been added.
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort poller deregister; fd may not have been added
        let _ = self.poller.remove(fd);
    }
}

// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal flags (root, ready, suspended, paused, warned, attached, terminated, unkillable, done)
struct Shepherd {
    order: Order,
    equipment: Option<crate::equipment::Claim>,
    scrub: Option<crate::gpu_scrub::Claim>,
    tenant: Option<crate::tenant::Lease>,
    info: Arc<RunInfo>,
    rank: usize,
    dir: PathBuf,
    root: bool,
    /// The login name of the job's owner.
    user: String,
    /// The groups of what runs as the owner.
    groups: Vec<u32>,
    watcher: Watcher,
    listener: UnixListener,
    /// Woken when a signal arrives.
    signals: Waker,
    daemon: Option<(u64, Endpoint)>,
    /// Descriptors that came with messages of the daemon.
    passed: VecDeque<OwnedFd>,
    /// Messages of clients that came before the job was ready.
    early: Vec<(ToShepherd, Vec<OwnedFd>)>,
    /// Connections that are closed once what they are still to take is gone, and until when.
    leaving: Vec<(u32, client::Client, Instant)>,
    /// Files on their way here.
    transfers: Vec<transfer::Transfer>,
    /// What was sent for the time of the job.
    sent: transfer::Sent,
    /// Signals that came before the script, or the tasks of an `srun`, had started.
    owed: Vec<(i32, SignalScope)>,
    ready: bool,
    /// Changes from the site's job plugins, applied to each step on this node.
    plugin_env: plugins::Changes,
    group: Option<Group>,
    /// CPUs to bind to, where cores are constrained without the cpuset controller.
    affinity: Vec<usize>,
    /// The limit on open files that tasks get; ours is higher.
    open_files: Option<u64>,
    gpus: Gpus,
    gpu_lease: Option<crate::gpu_mode::Lease>,
    measured: Measured,
    rapl_start: Option<crate::energy::RaplSnapshot>,
    phases: phases::Phases,
    /// The niceness of the tasks, for a guest without `cpu.idle`.
    niceness: Option<i32>,
    steps: BTreeMap<u32, Step>,
    serial: u32,
    next_step: u32,
    /// Steps waiting for resources, in the order they asked.
    queue: VecDeque<u32>,
    records: Vec<Record>,
    /// The running prolog: its pid, token, pidfd and position in the list.
    prolog: Option<(u32, u64, OwnedFd, usize)>,
    /// When the run started, moved forward by every time it was stopped.
    started: Instant,
    /// Since when it is stopped, by an administrator or for the owners of its GPU.
    frozen: Option<Instant>,
    suspended: bool,
    paused: bool,
    limit: Span,
    warned: bool,
    ending: Option<Kill>,
    attach_by: Option<Instant>,
    /// The `srun` of an interactive job has come.
    attached: bool,
    sample_at: Option<Instant>,
    end: NodeEnd,
    note: Option<String>,
    exit: Exit,
    /// What collected processes used.
    used: Usage,
    io_before: (u64, u64),
    /// The batch script's output, open for reading, if its end goes into the job's record.
    output: Option<File>,
    /// Where the job records what it found: on its first node.
    outcome_file: Option<PathBuf>,
    /// What tasks see of the working directory of a throwaway job.
    view: Option<View>,
    /// Somebody ends every process here, as systemd does when the machine is shut down.
    terminated: bool,
    unkillable: bool,
    done: bool,
}

fn log(message: impl std::fmt::Display) {
    let _ = writeln!(io::stderr(), "purr shepherd: {message}");
}

/// The text of an error as the C library has it.
fn reason(error: &io::Error) -> String {
    let text = error.to_string();
    match text.find(" (os error ") {
        Some(at) => text[..at].to_owned(),
        None => text,
    }
}

pub(crate) fn now() -> Time {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    Time(since.map_or(0, |d| d.as_millis() as i64))
}

/// Local time as Slurm writes it: `2026-12-25T22:00:00`.
fn stamp(time: Time) -> String {
    let t = purr_sys::localtime::local(time.secs());
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        t.year, t.month, t.day, t.hour, t.minute, t.second
    )
}

fn span(s: Span) -> Duration {
    Duration::from_millis(u64::try_from(s.0).unwrap_or(0))
}

/// A message or a name as long as it is worth keeping, whatever of the job's it quotes.
pub(super) fn shorten(mut text: String) -> String {
    const MOST: usize = 1024;
    text.truncate(text.floor_char_boundary(MOST));
    text
}

/// Most processes and threads of a job with `cpus` of the node's `of`: the jobs of a node
/// together stay at about half of what the kernel can have.
fn most_tasks(cpus: u32, of: usize, threads: u64) -> u64 {
    let share = threads / 2 * u64::from(cpus) / of.max(1) as u64;
    share.max(4096)
}

/// A duration as Slurm writes it: `1:30:00`.
fn clock(d: Duration) -> String {
    let s = d.as_secs();
    format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

/// Runs the shepherd of the run whose directory is the last argument. The daemon starts it,
/// with the socket to listen on as its standard input.
#[must_use]
pub fn main(args: Vec<String>) -> i32 {
    if let [.., word, note] = &args[..]
        && word == "--keep"
    {
        let kept = crate::cgroup::keep(note.as_ref());
        if let Err(e) = &kept {
            log(format!("cannot keep a scope for the jobs: {e}"));
        }
        return i32::from(kept.is_err());
    }
    let Some(dir) = args.last().map(PathBuf::from) else {
        log("no run directory given");
        return 2;
    };
    match Shepherd::open(dir) {
        Ok(mut shepherd) => {
            shepherd.run();
            0
        }
        Err(e) => {
            log(format!("cannot start: {e}"));
            1
        }
    }
}

impl Shepherd {
    fn open(dir: PathBuf) -> io::Result<Self> {
        // Jobs must not be disturbed by signals meant for daemons, such as those of log
        // rotation. SIGTERM ends the run, which a daemon of any version can ask for that
        // way. Caught signals are reset in everything that is executed.
        let signals = Waker::new()?;
        purr_sys::signal::watch(
            &[libc::SIGHUP, libc::SIGUSR1, libc::SIGUSR2, libc::SIGTERM],
            signals.as_fd(),
        )?;
        let listener = rustix::io::fcntl_dupfd_cloexec(io::stdin().as_fd(), 3)?;
        let listener = UnixListener::from(listener);
        listener.set_nonblocking(true)?;
        rustix::stdio::dup2_stdin(std::fs::File::open("/dev/null")?)?;
        // Nothing that reaches the daemon's session or terminal reaches us.
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort setsid; shepherd may already lead its session
        let _ = rustix::process::setsid();
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort process name decoration
        let _ = rustix::thread::set_name(c"purr-shepherd");
        let me = rustix::process::getpid();
        rustix::process::set_child_subreaper(Some(me))?;
        // Every task takes a few descriptors.
        let files = rustix::process::getrlimit(rustix::process::Resource::Nofile);
        let raised = rustix::process::Rlimit {
            current: files.maximum,
            maximum: files.maximum,
        };
        let open_files = rustix::process::setrlimit(rustix::process::Resource::Nofile, raised)
            .is_ok()
            .then_some(files.current.unwrap_or(u64::MAX));
        let order: Order = spool::load(&dir.join(spool::LAUNCH))
            .ok_or_else(|| io::Error::other("the launch order cannot be read"))?;
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort spawned marker recorded by shepherd on startup
        let _ = spool::create(&dir.join(spool::SPAWNED), 0o600);
        // Being left in the daemon's group does no harm beyond not being tidy.
        if let Some(tree) = &order.cgroups
            && let Err(e) = tree.join_shepherds()
        {
            log(format!("cannot leave the daemon's cgroup: {e}"));
        }
        let info = Arc::clone(&order.launch.info);
        let rank = order.launch.rank as usize;
        if info.alloc.nodes.len() <= rank || info.peers.len() <= rank {
            return Err(io::Error::other("the launch order names no allocation"));
        }
        let uid = info.spec.cred.uid;
        let account = purr_sys::user::by_uid(uid);
        let root = rustix::process::geteuid().is_root();
        // As in Slurm, what the user may do now counts, not what they could when they
        // submitted. Only a user unknown here keeps the groups of the submission.
        // -1 names no group.
        let submitted = info.spec.cred.groups.iter().copied();
        let groups = account.as_ref().filter(|_| root).map_or_else(
            || submitted.filter(|&g| g != u32::MAX).collect(),
            purr_sys::user::groups_of,
        );
        let user = account.map_or_else(|| uid.to_string(), |u| u.name);
        let late = (now() - info.started).0.clamp(0, info.limit.0.max(0));
        let mut shepherd = Self {
            rank,
            root,
            user,
            groups,
            watcher: Watcher {
                poller: Poller::new()?,
                sources: HashMap::new(),
                token: 0,
            },
            listener,
            signals,
            daemon: None,
            passed: VecDeque::new(),
            early: Vec::new(),
            leaving: Vec::new(),
            transfers: Vec::new(),
            sent: transfer::Sent::default(),
            owed: Vec::new(),
            ready: false,
            plugin_env: Vec::new(),
            group: None,
            affinity: Vec::new(),
            open_files,
            gpus: Gpus::default(),
            gpu_lease: None,
            measured: Measured::default(),
            rapl_start: None,
            phases: phases::Phases::for_job(
                order.params.trace_phases,
                info.spec.audit_inputs(),
                order.launch.script.as_deref(),
            ),
            niceness: None,
            steps: BTreeMap::new(),
            serial: 0,
            // Step 0 of an interactive job is its `srun`.
            next_step: u32::from(info.spec.kind == JobKind::Run),
            queue: VecDeque::new(),
            records: Vec::new(),
            prolog: None,
            started: Instant::now()
                .checked_sub(Duration::from_millis(late as u64))
                .unwrap_or_else(Instant::now),
            frozen: None,
            suspended: false,
            paused: false,
            limit: info.limit,
            warned: false,
            ending: None,
            attach_by: None,
            attached: false,
            sample_at: None,
            end: NodeEnd::Ended,
            note: None,
            exit: Exit::default(),
            used: Usage::default(),
            io_before: procfs::io_bytes(std::process::id()),
            output: None,
            outcome_file: None,
            view: None,
            terminated: false,
            unkillable: false,
            done: false,
            info,
            order,
            equipment: None,
            scrub: None,
            tenant: None,
            dir,
        };
        shepherd.watcher.add(&shepherd.listener, Source::Listener)?;
        shepherd.watcher.add(&shepherd.signals, Source::Signals)?;
        shepherd.note_watching();
        Ok(shepherd)
    }

    fn run(&mut self) {
        self.begin();
        let mut ready = Vec::new();
        while !self.done {
            if let Err(e) = self.watcher.poller.wait(self.timeout(), &mut ready) {
                log(format!("cannot wait for events: {e}"));
                self.fail(NodeEnd::BadNode, format!("the shepherd failed: {e}"));
                break;
            }
            for event in &ready {
                self.dispatch(*event);
            }
            self.collect();
            self.check_with_energy();
        }
        self.finish();
    }

    pub(super) fn energy_cpu_share(&self) -> (u32, u32) {
        let alloc_cpus = self
            .info
            .alloc
            .nodes
            .get(self.rank)
            .map_or(1, |n| n.cpus)
            .max(1);
        let detected: usize = self.order.topology.cores.iter().map(Vec::len).sum();
        let node_cpus = u32::try_from(detected)
            .ok()
            .filter(|&n| n > 0)
            .unwrap_or(alloc_cpus);
        if self.info.spec.res.exclusive {
            (node_cpus, node_cpus)
        } else {
            (alloc_cpus, node_cpus)
        }
    }

    fn check_with_energy(&mut self) {
        let records_before = self.records.len();
        let mut exiting_rapl: Vec<(u32, purr_core::job::StepId, crate::energy::RaplSnapshot)> =
            self.steps
                .iter_mut()
                .filter(|(_, s)| !s.recorded && !s.waiting && !s.holder && s.all_exited())
                .filter_map(|(&serial, s)| Some((serial, s.plan.id, s.rapl_start.take()?)))
                .collect();
        self.check();
        if self.records.len() > records_before && !exiting_rapl.is_empty() {
            let (alloc_cpus, node_cpus) = self.energy_cpu_share();
            let end_snap = crate::energy::RaplSnapshot::capture();
            if let Some(added) = self.records.get_mut(records_before..) {
                match end_snap {
                    Some(end_snap) => {
                        for record in added {
                            if let Some(at) =
                                exiting_rapl.iter().position(|(_, id, _)| *id == record.id)
                            {
                                let (_, _, start_snap) = exiting_rapl.swap_remove(at);
                                let step_cpus = if record.cpus > 0 {
                                    record.cpus
                                } else {
                                    alloc_cpus
                                };
                                if let Some(delta) =
                                    start_snap.delta_energy(&end_snap, step_cpus, node_cpus)
                                {
                                    let detail = record.usage.measurements.get_or_insert_default();
                                    detail.energy =
                                        Some(detail.energy.unwrap_or_default().plus(delta));
                                }
                            }
                        }
                    }
                    None => {
                        // Drop snapshots of steps recorded on this tick so they cannot be restored.
                        exiting_rapl.retain(|(_, id, _)| !added.iter().any(|r| r.id == *id));
                    }
                }
            }
        }
        for (serial, _, snap) in exiting_rapl {
            if let Some(step) = self.steps.get_mut(&serial)
                && !step.recorded
            {
                step.rapl_start = Some(snap);
            }
        }
    }

    fn dispatch(&mut self, event: Ready) {
        let Some(&source) = self.watcher.sources.get(&event.token) else {
            return;
        };
        match source {
            Source::Signals => self.signalled(),
            Source::Listener => self.accept(),
            Source::Daemon => self.daemon_ready(),
            // Collected after every wait.
            Source::Exit | Source::Prolog => {}
            Source::Client(s) => self.client_ready(s, event),
            Source::Transfer(s) => self.transfer_ready(s),
            Source::Status(s, t) => self.status_ready(s, t),
            Source::Output(s, t, o) => self.output_ready(s, t, o),
            Source::Input(s, t) => self.input_ready(s, t),
            Source::Terminal(s) => self.terminal_ready(s, event),
            Source::Feed(s) => self.feed_ready(s),
            Source::Pmi(s) => self.pmi_ready(s, event),
            Source::PmiTask(s, t) => self.pmi_task_ready(s, t),
            Source::X11Listen(s) => self.x11_accept(s),
            Source::X11Conn(s, ch) => self.x11_conn_ready(s, ch, event),
        }
    }

    fn running_steps(&self) -> impl Iterator<Item = (&u32, &Step)> {
        let runs = |s: &Step| !s.waiting && !s.recorded && !s.holder;
        self.steps.iter().filter(move |(_, s)| runs(s))
    }

    // --- collecting ---------------------------------------------------------------------

    /// Collects every process that has exited, ours or one that was left to us.
    fn collect(&mut self) {
        while let Ok(Some(pid)) = purr_sys::process::exited_child() {
            // Read while the process is still there to ask.
            let io = procfs::io_bytes(pid);
            let Ok(Some(exited)) = purr_sys::process::reap(pid) else {
                break;
            };
            if self.prolog.as_ref().is_some_and(|p| p.0 == pid) {
                self.prolog_done(exited);
                continue;
            }
            self.used.user_us += exited.user_us;
            self.used.sys_us += exited.sys_us;
            self.used.max_rss_kb = self.used.max_rss_kb.max(exited.max_rss_kb);
            if !self.transfer_exited(pid, &exited) {
                self.task_exited(pid, exited, io);
            }
        }
    }
}
