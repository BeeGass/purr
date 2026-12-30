//! `srun`: runs a command in a job of its own, or as a step of an existing allocation.

mod bcast;
mod extras;
mod hetjob;
pub mod options;
mod rank;
mod session;
mod streams;
pub mod x11_forward;

use std::path::Path;

use purr_core::ids::JobId;
use purr_core::msg::Reply;
use purr_core::spec::{JobKind, Stdio, TaskOptions};
use purr_core::step::{StepRequest, StepSpec};
use purr_net::paths;

use self::bcast::Bcast;
use self::extras::Where;
use self::session::{Beside, Session};
use crate::ctl::{self, Target};
use crate::launch::{
    self, Cmd, Environment, Given, Halt, Key, Settings, Signals, Source, plugins, read_args,
    read_env, sourced,
};
use crate::multi;
use crate::opts::Order;

/// Runs the command and returns its exit status.
#[must_use]
pub fn run(args: Vec<String>) -> i32 {
    launch::status(start(&args))
}

const SHELL_USAGE: &str = "\
Usage: purr shell [-w NODE | --rank N [--step N|batch]] JOBID [--] [COMMAND [ARGUMENT]...]

Opens a shell in a running job, or runs a command there: on its first node or on NODE, with
the job's cores, memory, GPUs and environment, beside whatever the job is doing. Short for
`srun --jobid=JOBID --overlap -N1 -n1 --pty $SHELL`. With --rank, the owner
starts a shell alongside a live task with its Purr bindings and an independently
removable cgroup below its step. The shell ends with the target task.
";

/// `purr shell`: a way into a running job.
#[must_use]
pub fn shell(args: Vec<String>) -> i32 {
    run_shell(args, "purr shell", SHELL_USAGE, None)
}

/// Always select a live task, even when its rank defaults to zero.
#[must_use]
pub fn sdebug(args: Vec<String>) -> i32 {
    const USAGE: &str = "\
Usage: sdebug JOBID [--rank N] [--step N|batch] [--exact] [--] [COMMAND [ARGUMENT]...]

Open a shell alongside a live task as its owner. Rank defaults to zero.
When several numbered steps have that rank, select one with --step.
The shell uses the target's Purr bindings and ends when the task exits.
--exact requires the same live step cgroup, namespaces, root and directory.
For rootless OCI steps, --exact discovers and pins the container init child
directly through the kernel and enters its PID and container namespaces.
Unsupported runtime or identity changes cause refusal without a fallback.
";
    run_shell(args, "sdebug", USAGE, Some(0))
}

fn run_shell(args: Vec<String>, name: &str, usage: &str, default_rank: Option<u32>) -> i32 {
    use std::io::IsTerminal;
    let mut options: Vec<String> = ["--overlap", "-N1", "-n1"].map(str::to_owned).into();
    let shell = match rank::parse(args, default_rank) {
        Ok(Some(shell)) => shell,
        Ok(None) => {
            crate::emit(usage);
            return 0;
        }
        Err(message) => {
            eprintln!("{name}: {message}\n{usage}");
            return 1;
        }
    };
    if let Some(node) = shell.node {
        options.push(format!("-w{node}"));
    }
    if shell.pick.is_some() {
        options.extend(["--mpi=none", "--gres=none", "-c1"].map(str::to_owned));
    }
    options.push(format!("--jobid={}", shell.job));
    if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
        options.push("--pty".into());
    }
    options.push("--".into());
    let before = options.len();
    options.extend(shell.command);
    if options.len() == before {
        options.push(default_shell());
    }
    launch::status(start_with(&options, shell.pick))
}

/// What `purr shell` runs if it is not told what: the shell of the user. The one that somebody
/// has on a Mac need not be on the node, so there it is bash.
fn default_shell() -> String {
    let own = std::env::var("SHELL").ok().filter(|s| !s.is_empty());
    match own {
        _ if cfg!(target_os = "macos") => "bash".into(),
        Some(shell) => shell,
        None => "/bin/sh".into(),
    }
}

/// True if the option describes the enclosing job, whose steps inherit it.
fn describes_job(key: Key) -> bool {
    matches!(
        key,
        Key::Nodes
            | Key::Ntasks
            | Key::NtasksPerNode
            | Key::NtasksPerSocket
            | Key::NtasksPerGpu
            | Key::NtasksPerCore
            | Key::ThreadsPerCore
            | Key::CpusPerTask
            | Key::CpusPerGpu
            | Key::Mem
            | Key::MemPerCpu
            | Key::MemPerGpu
            | Key::Gpus
            | Key::GpusPerNode
            | Key::GpusPerSocket
            | Key::GpusPerTask
            | Key::Gres
            | Key::CpuBind
            | Key::MemBind
            | Key::GpuBind
            | Key::TresBind
            | Key::TresPerTask
            | Key::Plugin(_)
    )
}

/// The options from the environment that apply. Inside an allocation the job's own variables
/// become the defaults of its steps; those of another job do not.
fn environment_options(typed: &[Given], var: impl Fn(&str) -> Option<String>) -> Vec<Given> {
    let mut options = read_env(Cmd::Srun, &var);
    let named = |list: &[Given]| list.iter().rfind(|o| o.0 == Key::JobId).cloned();
    let asked = named(typed).and_then(|o| o.1);
    if asked.is_some() || named(&options).is_some() {
        // The parent allocation owns the reservation. A nested command
        // inherits its actual CPU mask from the shepherd.
        options.retain(|o| !matches!(o.0, Key::CoreSpec | Key::ThreadSpec));
        // The job's name is not that of its steps. A `SLURM_CLUSTERS` inherited from the
        // submitter would look for the job on another cluster.
        // Per-socket devices were granted to the enclosing job. A step
        // inherits those actual devices, without asking to allocate again.
        options.retain(|o| !matches!(o.0, Key::JobName | Key::Clusters | Key::GpusPerSocket));
        let enclosing = var("SLURM_JOB_ID").or_else(|| var("SLURM_JOBID"));
        if asked.is_some() && enclosing.is_some() && asked != enclosing {
            options.retain(|o| !describes_job(o.0));
        }
    }
    // A command can replace GPU defaults inherited from its allocation. Two
    // conflicting options given explicitly are still diagnosed together.
    let given = |key| typed.iter().any(|o| o.0 == key);
    // An explicit empty step must not get GPUs back from the enclosing
    // allocation's counts, ratios, implicit bindings or per-task TRES.
    let none = typed
        .iter()
        .rev()
        .find(|o| o.0 == Key::Gres)
        .and_then(|o| o.1.as_deref())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("none"));
    if none {
        options.retain_mut(|(key, value)| {
            if matches!(
                key,
                Key::Gpus
                    | Key::GpusPerNode
                    | Key::GpusPerTask
                    | Key::NtasksPerGpu
                    | Key::CpusPerGpu
                    | Key::MemPerGpu
                    | Key::Gres
                    | Key::GpuBind
                    | Key::TresBind
            ) {
                false
            } else if *key == Key::TresPerTask {
                value.as_mut().is_some_and(|list| {
                    *list = list
                        .split(',')
                        .filter(|item| item.starts_with("cpu=") || item.starts_with("cpu:"))
                        .collect::<Vec<_>>()
                        .join(",");
                    !list.is_empty()
                })
            } else {
                true
            }
        });
    }
    if given(Key::MemBind) {
        options.retain(|o| o.0 != Key::MemBind);
    }
    if given(Key::GpuBind) || given(Key::TresBind) {
        options.retain(|o| !matches!(o.0, Key::GpuBind | Key::TresBind));
    }
    if given(Key::CpusPerTask) {
        options.retain(|o| o.0 != Key::CpusPerGpu);
    }
    if given(Key::CpusPerGpu) {
        options.retain(|o| o.0 != Key::CpusPerTask);
        for (key, value) in &mut options {
            if *key == Key::TresPerTask
                && let Some(list) = value
            {
                *list = list
                    .split(',')
                    .filter(|item| !item.starts_with("cpu=") && !item.starts_with("cpu:"))
                    .collect::<Vec<_>>()
                    .join(",");
            }
        }
        options.retain(|o| o.0 != Key::TresPerTask || o.1.as_ref().is_some_and(|v| !v.is_empty()));
    }
    if given(Key::NtasksPerGpu) || options.iter().any(|o| o.0 == Key::NtasksPerGpu) {
        options.retain(|o| o.0 != Key::NtasksPerNode);
    }
    options
}

/// What the tasks start from: the environment of `srun` as far as `--export` passes it on, and
/// what says how they were asked for. The node adds the variables of the job and the step.
fn task_environment(
    cmd: Cmd,
    set: &Settings,
    new_job: bool,
    strip_x11: bool,
) -> Result<Environment, Halt> {
    let caller = std::env::vars_os().collect();
    let mut env = launch::exported(caller, set.export.as_deref());
    // Ratios can have been superseded on the command line. The shepherd reads
    // the resolved value from the environment of the step.
    env.retain(|(name, _)| {
        let key = name.to_str();
        if strip_x11
            && matches!(
                key,
                Some("DISPLAY" | "XAUTHORITY" | "PURR_X11_UNIX_SOCKET" | "PURR_LOCAL_X11_SOCKET")
            )
        {
            return false;
        }
        !matches!(
            key,
            Some(
                "SLURM_CORE_SPEC"
                    | "SLURM_THREAD_SPEC"
                    | "SLURM_CPUS_PER_GPU"
                    | "SLURM_NTASKS_PER_GPU"
                    | "SLURM_NTASKS_PER_SOCKET"
                    | "SLURM_GPUS_PER_SOCKET"
                    | "SLURM_CPU_BIND"
                    | "SLURM_MEM_BIND"
                    | "SLURM_GPU_BIND"
                    | "SLURM_TRES_BIND"
            )
        )
    });
    if new_job {
        set.describe(cmd, &mut env)?;
    } else {
        for (name, value) in &set.vars {
            launch::put(&mut env, *name, value.clone());
        }
        plugins::describe(&set.plugin_options, &mut env);
    }
    if set.label {
        launch::put(&mut env, "SLURM_LABELIO", "1");
    }
    launch::announce_mpi(&mut env, set.mpi.unwrap_or_default());
    launch::put(&mut env, "SRUN_DEBUG", "3");
    launch::put(&mut env, "SLURM_UMASK", format!("{:04o}", launch::umask()));
    Ok(env)
}

fn window() -> (u16, u16) {
    let size = rustix::termios::tcgetwinsize(rustix::stdio::stdin());
    size.map_or((24, 80), |s| (s.ws_row, s.ws_col))
}

fn start(args: &[String]) -> Result<i32, Halt> {
    start_with(args, None)
}

fn start_with(args: &[String], pick: Option<rank::Pick>) -> Result<i32, Halt> {
    plugins::load(Cmd::Srun);
    if pick.is_none()
        && let Some(code) = hetjob::maybe_run(args)?
    {
        return Ok(code);
    }
    start_single(args, pick)
}

fn start_single(args: &[String], pick: Option<rank::Pick>) -> Result<i32, Halt> {
    let (x11_mode, filtered) =
        options::extract_x11(args).map_err(|err| Cmd::Srun.usage(&err.to_string()))?;
    let (typed, command) = read_args(Cmd::Srun, Order::OptionsFirst, filtered)?;
    launch_with_x11(Cmd::Srun, &typed, command, args, pick, x11_mode)
}

/// Runs a command as these options say, for `srun` or for `purr run`. `args` is the whole
/// command line, for the record.
pub(crate) fn launch(
    cmd: Cmd,
    typed: &[Given],
    command: Vec<String>,
    args: &[String],
) -> Result<i32, Halt> {
    launch_with_x11(cmd, typed, command, args, None, None)
}

fn launch_with_x11(
    cmd: Cmd,
    typed: &[Given],
    mut command: Vec<String>,
    args: &[String],
    pick: Option<rank::Pick>,
    x11_mode: Option<options::X11Mode>,
) -> Result<i32, Halt> {
    plugins::load(cmd);
    let var = |name: &str| std::env::var(name).ok();
    let inherited = if pick.is_some() {
        Vec::new()
    } else {
        environment_options(typed, var)
    };
    let options = sourced(Source::Env, inherited)
        .chain(sourced(Source::Cli, typed.to_vec()))
        .collect();
    let mut set = launch::add_up(cmd, options, &command)?;
    if pick.is_some() && set.job_id.is_none() {
        return Err(cmd.fail("rank selection requires an existing job"));
    }
    set.gpu_counts(cmd)?;
    if set.job_id.is_some() && set.specialization.is_some() {
        return Err(cmd.usage("--core-spec and --thread-spec apply to a new allocation, and its steps inherit the reservation"));
    }
    if set.job_id.is_some() && typed.iter().any(|o| o.0 == Key::NtasksPerSocket) {
        return Err(cmd.usage(
            "--ntasks-per-socket applies to a new allocation and is inherited by its steps",
        ));
    }
    if set.throwaway && set.job_id.is_some() {
        return Err(cmd.usage("--pool-sandbox needs a new allocation"));
    }
    if set.job_id.is_some() && (set.mail_type.is_some() || set.mail_user.is_some()) {
        return Err(cmd.usage("job mail applies only to a new allocation"));
    }
    if set.job_id.is_some() && set.hardware_profile.is_some() {
        return Err(cmd.usage("--hardware-profile applies only to a new allocation"));
    }
    if set.job_id.is_some() && set.require_tenant.is_some() {
        return Err(cmd.usage("--tenant applies only to a new allocation"));
    }
    if set.job_id.is_some() && set.dataset.is_some() {
        return Err(cmd.usage("--dataset applies only to a new job allocation"));
    }
    if set.job_id.is_some() && !set.domains.is_empty() {
        return Err(cmd.usage("--domains applies only to a new job allocation"));
    }
    if set.job_id.is_some() && set.gpu_sharing.is_some() {
        return Err(cmd.usage("--gpu-sharing applies only to a new job allocation"));
    }
    if set.job_id.is_some() && set.budget != purr_core::budget::Demand::default() {
        return Err(cmd.usage(
            "--power-watts, --io-mibps and --network-mbps apply only to a new job allocation",
        ));
    }
    if set.job_id.is_some() && set.time_min.is_some() {
        return Err(cmd.usage("--time-min applies only to a new job allocation"));
    }
    if set.job_id.is_some() && (set.spot || set.max_credits.is_some()) {
        return Err(cmd.usage("--spot and --max-credits apply only to a new job allocation"));
    }
    if set.job_id.is_some()
        && (set.min_cpus != 0
            || set.extra_node
            || set.node_minimum.sockets != 0
            || set.node_minimum.cores != 0
            || set.node_minimum.tmp_mb != 0)
    {
        return Err(cmd.usage(
            "--mincpus, -B, --sockets-per-node, --cores-per-socket and --tmp apply only to a new allocation",
        ));
    }
    if set.job_id.is_some() && set.deadline.is_some() {
        return Err(cmd.usage("--deadline applies only to a new job allocation"));
    }
    set.place();
    if command.is_empty() {
        return Err(cmd.fatal("No command given to execute."));
    }
    launch::check_values(cmd, &set)?;
    cmd.warn_ignored(&set);
    set.indexed_logs |= std::env::var_os("PURR_INDEXED_LOGS").is_some_and(|v| v == "1");
    if set.indexed_logs && (set.pty || set.stdout.is_some() || set.stderr.is_some()) {
        return Err(cmd.fail(
            "indexed logs require separate task streams without --pty, --output or --error",
        ));
    }
    set.mpi = Some(launch::mpi_of(cmd, set.mpi, &mut set.kill_on_bad_exit));
    if set.oci(cmd)?.is_some()
        && (pick.is_some()
            || set.pty
            || set.multi_prog
            || set.bcast.is_some()
            || set.task_prolog.is_some()
            || set.task_epilog.is_some()
            || x11_mode.is_some()
            || set.mpi != Some(purr_core::mpi::Mpi::None))
    {
        return Err(cmd.usage("OCI needs --mpi=none and cannot use rank shells, PTYs, multi-prog, broadcast, X11 forwarding or task hooks"));
    }
    let x11 = x11_mode
        .map(|mode| {
            x11_forward::prepare_from_env(mode).map_err(|err| cmd.fail(&format!("--x11: {err}")))
        })
        .transpose()?;
    // The command of `--multi-prog` is a file that says what each task runs.
    let multi_prog = if set.multi_prog {
        Some(extras::read_programs(cmd, &mut set, &command[0])?)
    } else {
        None
    };
    let (_, dir) = set.directories(cmd)?;
    let bcast = Bcast::asked(cmd, &set, &command, &dir)?;
    if set.container.is_none() {
        launch::find_locally(&mut command, &dir);
    }
    let name = set.name.clone().unwrap_or_else(|| {
        let program = Path::new(&command[0]).file_name().unwrap_or_default();
        program.to_string_lossy().into_owned()
    });
    let pty = set.pty.then(window);
    let signals = Signals::watch(&session::SIGNALS)
        .map_err(|e| cmd.fail(&format!("Unable to watch for signals: {e}")))?;
    let tasks = Tasks {
        name,
        command,
        pty,
        multi_prog,
        bcast,
        x11,
    };
    match set.job_id {
        None => new_job(cmd, &set, signals, tasks, args),
        Some(job) => step(cmd, &set, signals, job, tasks, pick),
    }
}

/// What the tasks run, and how they are seen.
struct Tasks {
    name: String,
    command: Vec<String>,
    pty: Option<(u16, u16)>,
    /// The file of `--multi-prog`.
    multi_prog: Option<String>,
    /// What `--bcast` sends to the nodes.
    bcast: Option<Bcast>,
    /// Prepared client-side X11 forwarding state (only proxy cookie leaves this host).
    x11: Option<x11_forward::X11ForwardSession>,
}

/// Outside an allocation: a job that lives as long as `srun` does.
fn new_job(
    cmd: Cmd,
    set: &Settings,
    signals: Signals,
    tasks: Tasks,
    args: &[String],
) -> Result<i32, Halt> {
    let extras = extras::extras(cmd, set, tasks.multi_prog, Where::NewJob)?;
    let bcast = tasks.bcast;
    let x11 = tasks.x11;
    let pty = tasks.pty;
    let mut spec = set.job_spec(cmd, JobKind::Run, tasks.name, tasks.command, args)?;
    spec.tasks.pty = pty;
    spec.tasks.unbuffered |= pty.is_some();
    let program = spec
        .argv
        .first()
        .filter(|_| spec.oci.is_none())
        .map(String::as_str);
    launch::foresee(cmd, set, &spec.cwd, Some(&spec.name), program)?;
    let mut env = task_environment(cmd, set, true, x11.is_some())?;
    launch::put_scope(&mut env, spec.scope.as_deref());
    let env = launch::blob(&env);
    let test = set.test_only;
    let choose = |list| {
        launch::choose_cluster(cmd, list, |ctl| {
            launch::checked_submit(cmd, ctl, &spec, None, &env, (true, set.preflight))
        })
    };
    let home = set.clusters.as_deref().map(choose).transpose()?;
    let home = home.unwrap_or_else(Target::own);
    let mut ctl = home
        .connect()
        .map_err(|e| launch::refused(cmd, &e.into(), test))?;
    cmd.warn_qos(set, &mut ctl);
    let reply = launch::checked_submit(cmd, &mut ctl, &spec, None, &env, (test, set.preflight))
        .map_err(|f| launch::refused(cmd, &f, test))?;
    launch::pass_on(cmd, &mut ctl);
    match reply {
        Reply::Submitted { job, .. } if !test => {
            plugins::submitted(cmd, job, None);
            let beside = Beside { extras, bcast, x11 };
            Session::job(cmd, set, signals, home, ctl, job, beside)
        }
        reply @ Reply::Estimate { .. } if test => {
            launch::estimate(cmd, &reply, None);
            Ok(0)
        }
        Reply::Submitted { .. }
        | Reply::Estimate { .. }
        | Reply::Refused(_)
        | Reply::Reserved(_)
        | Reply::Failed(_)
        | Reply::Event(_)
        | Reply::Accounted(_)
        | Reply::Undone { .. }
        | Reply::Service(_)
        | Reply::Sweep(_)
        | Reply::Dispatch(_)
        | Reply::Federation(_)
        | Reply::Artifact(_, _)
        | Reply::TriggerSet(_) => Err(cmd.fail("Unexpected message received")),
    }
}

/// The cluster of the job a step is for: the one `-M` names, else the one the surrounding job
/// runs on, which `SLURM_CLUSTER_NAME` tells.
fn step_cluster(cmd: Cmd, set: &Settings) -> Result<Target, Halt> {
    if let Some(list) = &set.clusters {
        return multi::single(cmd.name(), Some(list)).map_err(Halt);
    }
    // Only a host that knows other clusters can be on the wrong one.
    let named = std::env::var("SLURM_CLUSTER_NAME").ok();
    let others = paths::find_run_dir().join("clusters").is_dir();
    let found = named.filter(|_| others).and_then(|name| {
        let known = ctl::clusters("all").ok()?;
        known
            .into_iter()
            .find(|t| t.name.eq_ignore_ascii_case(&name))
    });
    Ok(found.unwrap_or_else(Target::own))
}

/// Inside an allocation: a step of the job.
fn step(
    cmd: Cmd,
    set: &Settings,
    signals: Signals,
    job: JobId,
    tasks: Tasks,
    pick: Option<rank::Pick>,
) -> Result<i32, Halt> {
    let Tasks {
        name,
        command,
        pty,
        multi_prog,
        bcast,
        x11,
    } = tasks;
    // Known only for the job around this command.
    let around = std::env::var("SLURM_JOB_ID").is_ok_and(|id| id == job.to_string());
    let count = || std::env::var("SLURM_JOB_NUM_NODES").ok()?.parse().ok();
    let mut extras = extras::extras(
        cmd,
        set,
        multi_prog,
        Where::Step(around.then(count).flatten()),
    )?;
    let (_, cwd) = set.directories(cmd)?;
    let program = command
        .first()
        .filter(|_| set.container.is_none())
        .map(String::as_str);
    launch::foresee(cmd, set, &cwd, None, program)?;
    let spec = StepSpec {
        name,
        argv: command,
        cwd,
        env: launch::blob(&task_environment(cmd, set, false, x11.is_some())?),
        umask: launch::umask(),
        ntasks: set.ntasks,
        nodes: set.nodes.map(|n| n.0),
        ntasks_per_node: set.ntasks_per_node,
        cpus_per_task: set.cpus_per_task.or(set.exact.then_some(1)),
        mem: set.mem(),
        gres: set.gres_given().then(|| set.gres()),
        overlap: set.overlap,
        stdio: Stdio {
            stdin: set.stdin.clone(),
            stdout: set.stdout.clone(),
            stderr: set.stderr.clone(),
            append: set.append,
        },
        tasks: TaskOptions {
            label: set.label,
            unbuffered: set.unbuffered || pty.is_some(),
            pty,
            kill_on_bad_exit: set.kill_on_bad_exit.unwrap_or(false),
            overcommit: set.overcommit,
        },
        limit: set.limit,
    };
    let immediate = set.immediate.is_some();
    let request = StepRequest {
        job,
        spec,
        immediate,
    };
    let home = step_cluster(cmd, set)?;
    if extras
        .nodes
        .only
        .iter()
        .chain(&extras.nodes.without)
        .any(|s| crate::glob::magic(s))
    {
        let view = home
            .connect()
            .and_then(|mut c| c.look_up(vec![purr_core::msg::JobSel::job(job)]))
            .map_err(|e| cmd.fail(&e.to_string()))?;
        let allocated = view
            .jobs
            .iter()
            .find(|j| j.id == job)
            .and_then(|j| j.alloc.as_ref())
            .ok_or_else(|| cmd.fail("node globs require an active allocation"))?;
        let names = allocated
            .nodes
            .iter()
            .filter_map(|n| view.names.nodes.get(n.node.idx()))
            .map(String::as_str)
            .collect::<Vec<_>>();
        for list in [&mut extras.nodes.only, &mut extras.nodes.without] {
            if list.iter().any(|s| crate::glob::magic(s)) {
                *list = crate::glob::resolve(list, &names).map_err(|e| cmd.fail(&e))?;
                list.sort();
            }
        }
    }
    if let Some(pick) = pick {
        let (slot, name) = pick.find(&home, job).map_err(|e| cmd.fail(&e))?;
        extras.debug_pin = pick.pin(&home, slot, &name).map_err(|e| cmd.fail(&e))?;
        extras.nodes.only = vec![name];
        extras.rank_slot = Some(slot);
    }
    let beside = Beside { extras, bcast, x11 };
    Session::step(cmd, set, signals, home, request, beside)
}
