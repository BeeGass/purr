//! What `sbatch`, `srun` and `salloc` have in common: how they report, the job their options
//! describe, its environment, the choice of a cluster and the submission.

mod environment;
mod help;
mod mpi;
mod options;
pub(crate) mod plugins;
mod preflight;
mod settings;
mod submit;

use std::cell::RefCell;
use std::io::Write;
use std::os::fd::{AsFd, BorrowedFd};
use std::path::Path;

use purr_core::spec::{JobKind, JobSpec, Resources, Stdio, TaskOptions};
use purr_core::view::{Answer, Query};
use purr_net::paths;
use purr_net::poll::Waker;
use rustix::fs::Access;
use rustix::process::{Resource, Signal};

pub(crate) use environment::{
    Environment, blob, drop_agent, drop_cluster_vars, drop_outer_job, export_items, exported,
    lookup, put, put_scope,
};
pub(crate) use mpi::{announce as announce_mpi, of as mpi_of};
pub(crate) use options::{Given, Key, read_args, read_env};
pub(crate) use plugins::Sourced;
pub(crate) use settings::{Settings, Source};
pub(crate) use submit::{
    Failure, check_values, checked_batch, checked_submit, choose_cluster, estimate, refused,
    try_submit,
};

use crate::ctl::Controller;
use crate::opts::Mistake;
use crate::{agent, text};

/// Which command is running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cmd {
    Sbatch,
    Srun,
    Salloc,
    /// `purr agent run`, which takes what `sbatch` takes.
    AgentRun,
    /// `purr run`: an `srun` that is asked in fewer words.
    Run,
    /// `purr batch`: an `sbatch` of that kind.
    Batch,
}

/// The command ends now with this status; why has been said.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Halt(pub(crate) i32);

/// The exit status of a command body.
pub(crate) fn status(result: Result<i32, Halt>) -> i32 {
    result.unwrap_or_else(|stop| stop.0)
}

thread_local! {
    /// Where the lines for standard error go instead, while they are collected.
    static CAUGHT: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
}

/// Writes a line to standard error. A closed pipe is no reason to stop.
pub(crate) fn print(line: &str) {
    let caught = CAUGHT.with_borrow_mut(|lines| lines.as_mut().map(|l| l.push(line.to_owned())));
    if caught.is_none() {
        let _ = writeln!(std::io::stderr().lock(), "{line}");
    }
}

/// Runs `f` and returns, with its result, the lines it would have written to standard error:
/// for who has to tell them to somebody else.
#[cfg(target_os = "linux")]
pub(crate) fn catching<T>(f: impl FnOnce() -> T) -> (T, Vec<String>) {
    CAUGHT.set(Some(Vec::new()));
    let result = f();
    (result, CAUGHT.take().unwrap_or_default())
}

fn exit_var(name: &str) -> Option<i32> {
    std::env::var(name).ok()?.parse().ok()
}

/// The status for failures of the tool itself.
pub(crate) fn exit_error() -> i32 {
    exit_var("SLURM_EXIT_ERROR").unwrap_or(1)
}

/// What stands in the way of a job that waits for nodes that are out of service.
pub(crate) const NODES_AWAY: &str = "Required node not available (down, drained or reserved)";

/// The status when `--immediate` cannot be met.
pub(crate) fn exit_immediate() -> i32 {
    exit_var("SLURM_EXIT_IMMEDIATE").unwrap_or_else(exit_error)
}

impl Cmd {
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Sbatch => "sbatch",
            Self::Srun => "srun",
            Self::Salloc => "salloc",
            Self::AgentRun => "purr agent run",
            Self::Run => "purr run",
            Self::Batch => "purr batch",
        }
    }

    const fn bit(self) -> u8 {
        match self {
            Self::Sbatch | Self::Batch => 1,
            Self::Srun | Self::Run => 2,
            Self::Salloc => 4,
            Self::AgentRun => 8,
        }
    }

    /// `srun: job 5 queued and waiting for resources`.
    pub(crate) fn say(self, message: &str) {
        print(&format!("{}: {message}", self.name()));
    }

    /// `srun: error: ...`.
    pub(crate) fn complain(self, message: &str) {
        print(&format!("{}: error: {message}", self.name()));
    }

    /// Complains and ends with the status for errors.
    pub(crate) fn fail(self, message: &str) -> Halt {
        self.complain(message);
        Halt(exit_error())
    }

    pub(crate) fn fatal(self, message: &str) -> Halt {
        print(&format!("{}: fatal: {message}", self.name()));
        Halt(exit_error())
    }

    /// A value Slurm rejects while it reads the options; it exits with -1 there.
    pub(crate) fn usage(self, message: &str) -> Halt {
        self.complain(message);
        Halt(255)
    }

    pub(crate) fn numeric(self, option: &str, value: &str) -> Halt {
        self.fail(&format!(
            "Invalid numeric value \"{value}\" for --{option}."
        ))
    }

    pub(crate) fn getopt(self, mistake: &Mistake) -> Halt {
        let name = self.name();
        print(&format!(
            "{name}: {mistake}\nTry \"{name} --help\" for more information"
        ));
        Halt(255)
    }

    pub(crate) fn refuse(self, option: &str) -> Halt {
        self.fail(&format!("--{option} is not supported by purr"))
    }

    pub(crate) fn help(self) -> Halt {
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=closed stdout on --help is not a failure
        let _ = std::io::stdout()
            .lock()
            .write_all(help::text(self).as_bytes());
        Halt(0)
    }

    pub(crate) fn version() -> Halt {
        let _ = writeln!(std::io::stdout().lock(), "{}", text::VERSION);
        Halt(0)
    }

    /// Says which options had no effect.
    pub(crate) fn warn_ignored(self, set: &Settings) {
        if !set.ignored.is_empty() && !set.quiet {
            let list: Vec<String> = set.ignored.iter().map(|n| format!("--{n}")).collect();
            let list = list.join(", ");
            self.warn(&format!("ignoring {list}: no effect with purr"));
        }
    }

    /// A cluster without accounting has no QOS to give a job, so `--qos` does nothing there.
    pub(crate) fn warn_qos(self, set: &Settings, ctl: &mut Controller) {
        let named = set
            .qos
            .as_deref()
            .filter(|q| !q.eq_ignore_ascii_case("normal"));
        if named.is_none() || set.quiet {
            return;
        }
        if matches!(ctl.ask(Query::Accounting), Ok(Answer::Accounting(false))) {
            self.warn("ignoring --qos: no effect with purr");
        }
    }

    pub(crate) fn warn(self, message: &str) {
        print(&format!("{}: warning: {message}", self.name()));
    }
}

/// Options that were all written in one place.
pub(crate) fn sourced(from: Source, given: Vec<Given>) -> impl Iterator<Item = Sourced> {
    given
        .into_iter()
        .map(move |(key, value)| (from, key, value))
}

/// What the options of a command add up to, once the plugins of the commands have had their
/// say. `operands` are what is left of the command line.
pub(crate) fn add_up(
    cmd: Cmd,
    options: Vec<Sourced>,
    operands: &[String],
) -> Result<Settings, Halt> {
    // Read first without them: a mistake is the user's, not something for a plugin to choke on.
    let mut set = Settings::default();
    set.apply_sourced(cmd, &options)?;
    if plugins::take_part(&options) {
        let options = plugins::consult(cmd, options, operands)?;
        set = Settings::default();
        set.apply_sourced(cmd, &options)?;
    }
    Ok(set)
}

/// Whether the command answers with an object for a program, into which what plugins say goes.
pub(crate) fn answers_programs(cmd: Cmd) -> bool {
    cmd == Cmd::AgentRun || matches!(cmd, Cmd::Sbatch | Cmd::Batch) && agent::speaks()
}

/// Passes on a line that a plugin of the site has for the user.
pub(crate) fn say(cmd: Cmd, line: &str, refused: bool) {
    if answers_programs(cmd) {
        agent::note(line);
    } else if refused {
        cmd.complain(line);
    } else {
        cmd.say(line);
    }
}

/// Says that a plugin did not do what it should.
pub(crate) fn warn(cmd: Cmd, what: &str) {
    if answers_programs(cmd) {
        agent::note(what);
    } else {
        cmd.warn(what);
    }
}

/// Ends a command that a plugin of the commands does not let go on.
pub(crate) fn turn_down(cmd: Cmd, why: &str, test: bool) -> Halt {
    refused(cmd, &Failure::rejected(why), test)
}

/// Passes on what the plugins of the controller said about what was just asked of it.
pub(crate) fn pass_on(cmd: Cmd, ctl: &mut Controller) {
    for line in ctl.take_notes() {
        say(cmd, &line, false);
    }
}

/// Warns about a job that looks dead on arrival. Explicit preflight turns local
/// mistakes into refusals, including with --quiet.
///
/// `dir` is the working directory of the job, `name` what `%x` stands for and `program` what
/// the job is going to execute.
pub(crate) fn foresee(
    cmd: Cmd,
    set: &Settings,
    dir: &str,
    name: Option<&str>,
    program: Option<&str>,
) -> Result<(), Halt> {
    if set.preflight {
        return preflight::check(set, Path::new(dir), name, program)
            .map_err(|why| cmd.fail(&format!("preflight: {why}")));
    }
    if set.quiet {
        return Ok(());
    }
    // What is or is not on a host of no cluster says nothing about the job.
    let warn = |message: String| {
        if paths::leads_to(&paths::find_run_dir()).is_none() {
            cmd.warn(&message);
        }
    };
    let dir = Path::new(dir);
    let there = dir.is_dir();
    if !there {
        let dir = dir.display();
        warn(format!(
            "{dir} does not exist here; the job cannot start in it"
        ));
    }
    // Without the directory, what is relative to it says nothing more.
    let locate = |path: &str| {
        let path = path.strip_prefix("./").unwrap_or(path);
        (there || path.starts_with('/')).then(|| dir.join(path))
    };
    let outputs = [&set.stdout, &set.stderr].into_iter().flatten();
    // The user database is asked only when the answer matters: `srun` is run a lot.
    let user = outputs.clone().any(|o| o.contains("%u")).then(|| {
        let uid = rustix::process::getuid().as_raw();
        purr_sys::user::by_uid(uid).map(|u| u.name)
    });
    let user = user.flatten();
    let mut missing: Vec<_> = outputs
        .filter_map(|o| locate(&directory_of(o, user.as_deref(), name)?))
        .filter(|d| !d.is_dir())
        .collect();
    missing.dedup();
    for dir in missing {
        let dir = dir.display();
        warn(format!(
            "{dir} does not exist here; the job cannot write its output there"
        ));
    }
    let Some(program) = program.filter(|p| p.contains('/')).and_then(locate) else {
        return Ok(());
    };
    if !program.is_file() || rustix::fs::access(&program, Access::EXEC_OK).is_err() {
        let why = if program.exists() {
            "is not executable"
        } else {
            "does not exist"
        };
        let program = program.display();
        warn(format!("{program} {why} here; the job cannot run it"));
    }
    Ok(())
}

/// The directory an output pattern puts its file in, if it names one and that can be told
/// before the job has an id.
fn directory_of(pattern: &str, user: Option<&str>, name: Option<&str>) -> Option<String> {
    let (dir, _) = pattern.rsplit_once('/')?;
    let dir = if dir.is_empty() { "/" } else { dir };
    // A backslash anywhere switches replacement off.
    if pattern.contains('\\') {
        return Some(dir.replace('\\', ""));
    }
    let mut known = String::new();
    let mut rest = dir.chars();
    while let Some(c) = rest.next() {
        if c != '%' {
            known.push(c);
            continue;
        }
        match rest.next()? {
            '%' => known.push('%'),
            'u' => known.push_str(user?),
            'x' => known.push_str(name?),
            _ => return None,
        }
    }
    Some(known)
}

pub(crate) fn hostname() -> String {
    rustix::system::uname()
        .nodename()
        .to_string_lossy()
        .into_owned()
}

/// Signals that are recorded as they arrive and wake a poll.
pub(crate) struct Signals(Waker);

impl Signals {
    /// Watches the wanted signals. One that is ignored stays ignored, as in a background job
    /// of a script.
    pub(crate) fn watch(wanted: &[Signal]) -> std::io::Result<Self> {
        let ignored = purr_sys::signal::ignored()?;
        let wanted: Vec<i32> = wanted
            .iter()
            .map(|s| s.as_raw())
            // A child that is ignored cannot be waited for, so `SIGCHLD` is taken anyway.
            .filter(|&s| s == Signal::CHILD.as_raw() || ignored & (1 << s) == 0)
            .collect();
        let waker = Waker::new()?;
        purr_sys::signal::watch(&wanted, waker.writer())?;
        Ok(Self(waker))
    }

    /// Tells which signals arrived since the last call.
    pub(crate) fn take(&self) -> impl Fn(Signal) -> bool + use<> {
        self.0.clear();
        let arrived = purr_sys::signal::take();
        move |s: Signal| arrived & (1 << s.as_raw()) != 0
    }
}

impl Signals {
    /// What wakes a poll when one of the signals arrives.
    pub(crate) fn waker(self) -> Waker {
        self.0
    }
}

impl AsFd for Signals {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

/// True if `tty` is the controlling terminal and we are its foreground job, so that reading it
/// or changing its modes is our business.
pub(crate) fn in_foreground(tty: BorrowedFd<'_>) -> bool {
    rustix::termios::tcgetpgrp(tty).is_ok_and(|front| front == rustix::process::getpgrp())
}

/// The limits that can be passed on: their names, their numbers on Linux, where the job runs,
/// and what they are here.
const LIMITS: [(&str, u32, Resource); 10] = [
    ("CPU", 0, Resource::Cpu),
    ("FSIZE", 1, Resource::Fsize),
    ("DATA", 2, Resource::Data),
    ("STACK", 3, Resource::Stack),
    ("CORE", 4, Resource::Core),
    ("RSS", 5, RSS),
    ("NPROC", 6, Resource::Nproc),
    ("NOFILE", 7, Resource::Nofile),
    ("MEMLOCK", 8, Resource::Memlock),
    ("AS", 9, Resource::As),
];

#[cfg(target_os = "linux")]
const RSS: Resource = Resource::Rss;
/// macOS has one limit under both names.
#[cfg(target_os = "macos")]
const RSS: Resource = Resource::As;

/// What `--propagate` is without the option. The limits of a Mac are not those that anybody
/// wants for a job on Linux, the usual 256 open files least of all.
const PROPAGATE: &str = if cfg!(target_os = "macos") {
    "NONE"
} else {
    "ALL"
};

pub(crate) fn umask() -> u32 {
    let asked = std::env::var("SLURM_UMASK").ok();
    if let Some(mask) = asked.and_then(|m| u32::from_str_radix(&m, 8).ok()) {
        return mask & 0o777;
    }
    // The mask can only be read by setting it.
    let mask = rustix::process::umask(rustix::fs::Mode::empty());
    rustix::process::umask(mask);
    mask.bits() as u32
}

impl Settings {
    /// Where the command was started and where the job will run.
    pub(crate) fn directories(&self, cmd: Cmd) -> Result<(String, String), Halt> {
        let here = std::env::current_dir()
            .map_err(|_| cmd.fail("Unable to determine the current working directory"))?;
        let there = match &self.chdir {
            Some(dir) => here.join(dir),
            None => here.clone(),
        };
        let text = |p: &Path| p.to_string_lossy().into_owned();
        Ok((text(&here), text(&there)))
    }

    /// Soft resource limits of the caller to apply in the job, per `--propagate`.
    fn rlimits(&self, cmd: Cmd) -> Result<Vec<(u32, u64)>, Halt> {
        let list = self.propagate.as_deref().unwrap_or(PROPAGATE);
        if list.eq_ignore_ascii_case("NONE") {
            return Ok(Vec::new());
        }
        let wanted: Vec<(u32, Resource)> = if list.eq_ignore_ascii_case("ALL") {
            LIMITS.iter().map(|l| (l.1, l.2)).collect()
        } else {
            list.split(',')
                .map(|name| {
                    let name = name.to_ascii_uppercase();
                    let name = name.strip_prefix("RLIMIT_").unwrap_or(&name);
                    let found = LIMITS.iter().find(|l| l.0 == name);
                    found
                        .map(|l| (l.1, l.2))
                        .ok_or_else(|| cmd.fail(&format!("Bad value for --propagate: {name}")))
                })
                .collect::<Result<_, _>>()?
        };
        let soft = |r| rustix::process::getrlimit(r).current.unwrap_or(u64::MAX);
        Ok(wanted.into_iter().map(|(n, r)| (n, soft(r))).collect())
    }

    fn resources(&self, kind: JobKind) -> Resources {
        // Overcommitted allocations are sized as if there were one task per node. The tasks
        // of `srun` are placed by the allocation, so theirs have to stay.
        let tasks_counted = !self.overcommit || kind == JobKind::Run;
        Resources {
            min_nodes: self.nodes.map_or(0, |n| n.0),
            max_nodes: self.nodes.and_then(|n| n.1),
            ntasks: self.ntasks.filter(|_| tasks_counted),
            ntasks_per_node: self.ntasks_per_node.filter(|_| tasks_counted),
            cpus_per_task: self.cpus_per_task,
            one_thread_per_core: self.one_thread,
            mem: self.mem(),
            gres: self.gres(),
            exclusive: self.exclusive,
            constraint: self.constraint.clone(),
            nodelist: self.nodelist.clone(),
            exclude: self.exclude.clone(),
            reservation: self.reservation.clone(),
            extras: self.extras(),
        }
    }

    /// The job these options describe. `args` is the command line, for the record.
    pub(crate) fn job_spec(
        &self,
        cmd: Cmd,
        kind: JobKind,
        name: String,
        argv: Vec<String>,
        args: &[String],
    ) -> Result<JobSpec, Halt> {
        let (_, cwd) = self.directories(cmd)?;
        let mut line = vec![cmd.name().to_owned()];
        line.extend_from_slice(args);
        Ok(JobSpec {
            kind,
            name,
            partitions: self.partitions.clone(),
            res: self.resources(kind),
            limit: self.limit,
            argv,
            cwd,
            stdio: Stdio {
                stdin: self.stdin.clone(),
                stdout: self.stdout.clone(),
                stderr: self.stderr.clone(),
                append: self.append,
            },
            tasks: TaskOptions {
                label: self.label,
                unbuffered: self.unbuffered,
                pty: None,
                kill_on_bad_exit: self.kill_on_bad_exit.unwrap_or(false),
                overcommit: self.overcommit,
            },
            umask: self.umask.unwrap_or_else(umask),
            rlimits: self.rlimits(cmd)?,
            begin: self.begin,
            deadline: self.deadline,
            pricing: (self.spot || self.max_credits.is_some()).then(|| {
                Box::new(purr_core::credits::Order {
                    spot: self.spot,
                    max: self.max_credits,
                    contract: None,
                })
            }),
            dependency: self.dependency.clone(),
            kill_on_invalid_dep: self.kill_on_invalid_dep,
            requeue: self.requeue,
            hold: self.hold,
            nice: self.nice,
            warn: self.warn,
            array: self.array.clone(),
            comment: self.comment.clone(),
            mail: purr_core::mail::Plan::parse(
                self.mail_type.as_deref(),
                self.mail_user.as_deref(),
            )
            .map_err(|why| cmd.fail(why))?,
            oci: self.oci(cmd)?,
            race_join: None,
            account: self.account.clone(),
            qos: self.qos.clone(),
            submit_line: line.join(" "),
            submit_host: hostname(),
            key: self.key.clone(),
            labels: self.labels.clone(),
            throwaway: self.throwaway,
            scope: self.scope.clone(),
            wckey: self.wckey.clone(),
            burst_buffer: self.burst_buffer.clone(),
            ..JobSpec::default()
        })
    }
}

/// Slurm also finds a command in the working directory when `PATH` does not have it.
pub(crate) fn find_locally(command: &mut [String], dir: &str) {
    let Some(name) = command.first_mut() else {
        return;
    };
    let search = std::env::var_os("PATH").unwrap_or_default();
    let on_path = std::env::split_paths(&search).any(|d| d.join(&*name).is_file());
    if !name.contains('/') && !on_path && Path::new(dir).join(&*name).is_file() {
        name.insert_str(0, "./");
    }
}
