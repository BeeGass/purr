//! `srun`: runs a command in a job of its own, or as a step of an existing allocation.

mod session;
mod streams;

use std::path::Path;

use purr_core::ids::JobId;
use purr_core::msg::Reply;
use purr_core::spec::{JobKind, Stdio, TaskOptions};
use purr_core::step::{StepRequest, StepSpec};
use purr_net::paths;

use self::session::Session;
use crate::ctl::{self, Target};
use crate::launch::{
    self, Cmd, Environment, Given, Halt, Key, Settings, Signals, Source, read_args, read_env,
};
use crate::multi;
use crate::opts::Order;

/// Runs the command and returns its exit status.
pub fn run(args: Vec<String>) -> i32 {
    launch::status(start(&args))
}

const SHELL_USAGE: &str = "\
Usage: purr shell [-w NODE] JOBID [COMMAND [ARGUMENT]...]

Opens a shell in a running job, or runs a command there: on its first node or on NODE, with
the job's cores, memory, GPUs and environment, beside whatever the job is doing. Short for
`srun --jobid=JOBID --overlap -N1 -n1 --pty $SHELL`.
";

/// `purr shell`: a way into a running job.
pub fn shell(args: Vec<String>) -> i32 {
    use std::io::IsTerminal;
    let mut options: Vec<String> = ["--overlap", "-N1", "-n1"].map(str::to_owned).into();
    let mut args = args.into_iter();
    let job = loop {
        match args.next().as_deref() {
            Some("-w") => options.extend(args.next().map(|node| format!("-w{node}"))),
            Some("-h" | "--help") => {
                crate::emit(SHELL_USAGE);
                return 0;
            }
            Some(job) if !job.starts_with('-') => break job.to_owned(),
            _ => {
                eprint!("{SHELL_USAGE}");
                return 1;
            }
        }
    };
    options.push(format!("--jobid={job}"));
    if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
        options.push("--pty".into());
    }
    options.push("--".into());
    let before = options.len();
    options.extend(args);
    if options.len() == before {
        options.push(default_shell());
    }
    run(options)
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
            | Key::NtasksPerCore
            | Key::ThreadsPerCore
            | Key::CpusPerTask
            | Key::Mem
            | Key::MemPerCpu
            | Key::MemPerGpu
            | Key::Gpus
            | Key::GpusPerNode
            | Key::GpusPerTask
            | Key::Gres
            | Key::TresPerTask
    )
}

/// The options from the environment that apply. Inside an allocation the job's own variables
/// become the defaults of its steps; those of another job do not.
fn environment_options(typed: &[Given], var: impl Fn(&str) -> Option<String>) -> Vec<Given> {
    let mut options = read_env(Cmd::Srun, &var);
    let named = |list: &[Given]| list.iter().rfind(|o| o.0 == Key::JobId).cloned();
    let asked = named(typed).and_then(|o| o.1);
    if asked.is_some() || named(&options).is_some() {
        // The job's name is not that of its steps. A `SLURM_CLUSTERS` inherited from the
        // submitter would look for the job on another cluster.
        options.retain(|o| !matches!(o.0, Key::JobName | Key::Clusters));
        let enclosing = var("SLURM_JOB_ID").or_else(|| var("SLURM_JOBID"));
        if asked.is_some() && enclosing.is_some() && asked != enclosing {
            options.retain(|o| !describes_job(o.0));
        }
    }
    options
}

/// What the tasks start from: the environment of `srun` as far as `--export` passes it on, and
/// what says how they were asked for. The node adds the variables of the job and the step.
fn task_environment(cmd: Cmd, set: &Settings, new_job: bool) -> Result<Environment, Halt> {
    let caller = std::env::vars_os().collect();
    let mut env = launch::exported(caller, set.export.as_deref());
    if new_job {
        set.describe(cmd, &mut env)?;
    } else {
        for (name, value) in &set.vars {
            launch::put(&mut env, *name, value.clone());
        }
    }
    if set.label {
        launch::put(&mut env, "SLURM_LABELIO", "1");
    }
    launch::put(&mut env, "SRUN_DEBUG", "3");
    launch::put(&mut env, "SLURM_UMASK", format!("{:04o}", launch::umask()));
    Ok(env)
}

fn window() -> (u16, u16) {
    let size = rustix::termios::tcgetwinsize(rustix::stdio::stdin());
    size.map_or((24, 80), |s| (s.ws_row, s.ws_col))
}

fn start(args: &[String]) -> Result<i32, Halt> {
    let (typed, command) = read_args(Cmd::Srun, Order::OptionsFirst, args.iter().cloned())?;
    launch(Cmd::Srun, &typed, command, args)
}

/// Runs a command as these options say, for `srun` or for `purr run`. `args` is the whole
/// command line, for the record.
pub(crate) fn launch(
    cmd: Cmd,
    typed: &[Given],
    mut command: Vec<String>,
    args: &[String],
) -> Result<i32, Halt> {
    let var = |name: &str| std::env::var(name).ok();
    let mut set = Settings::default();
    set.apply_all(cmd, Source::Env, &environment_options(typed, var))?;
    set.apply_all(cmd, Source::Cli, typed)?;
    set.place();
    if command.is_empty() {
        return Err(cmd.fatal("No command given to execute."));
    }
    launch::check_values(cmd, &set)?;
    cmd.warn_ignored(&set);
    let (_, dir) = set.directories(cmd)?;
    launch::find_locally(&mut command, &dir);
    let name = set.name.clone().unwrap_or_else(|| {
        let program = Path::new(&command[0]).file_name().unwrap_or_default();
        program.to_string_lossy().into_owned()
    });
    let pty = set.pty.then(window);
    let signals = Signals::watch(&session::SIGNALS)
        .map_err(|e| cmd.fail(&format!("Unable to watch for signals: {e}")))?;
    match set.job_id {
        None => new_job(cmd, &set, signals, name, command, pty, args),
        Some(job) => step(cmd, &set, signals, job, name, command, pty),
    }
}

/// Outside an allocation: a job that lives as long as `srun` does.
fn new_job(
    cmd: Cmd,
    set: &Settings,
    signals: Signals,
    name: String,
    command: Vec<String>,
    pty: Option<(u16, u16)>,
    args: &[String],
) -> Result<i32, Halt> {
    let mut spec = set.job_spec(cmd, JobKind::Run, name, command, args)?;
    spec.tasks.pty = pty;
    spec.tasks.unbuffered |= pty.is_some();
    let program = spec.argv.first().map(String::as_str);
    launch::foresee(cmd, set, &spec.cwd, Some(&spec.name), program);
    let mut env = task_environment(cmd, set, true)?;
    launch::put_scope(&mut env, spec.scope.as_deref());
    let env = launch::blob(&env);
    let test = set.test_only;
    let choose = |list| {
        launch::choose_cluster(cmd, list, |ctl| {
            launch::try_submit(cmd, ctl, &spec, None, &env, true)
        })
    };
    let home = set.clusters.as_deref().map(choose).transpose()?;
    let home = home.unwrap_or_else(Target::own);
    let mut ctl = home
        .connect()
        .map_err(|e| launch::refused(cmd, &e.into(), test))?;
    cmd.warn_qos(set, &mut ctl);
    let reply = launch::try_submit(cmd, &mut ctl, &spec, None, &env, test)
        .map_err(|f| launch::refused(cmd, &f, test))?;
    match reply {
        Reply::Submitted { job, .. } if !test => Session::job(cmd, set, signals, home, ctl, job),
        reply @ Reply::Estimate { .. } if test => {
            launch::estimate(cmd, &reply, None);
            Ok(0)
        }
        _ => Err(cmd.fail("Unexpected message received")),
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
    name: String,
    command: Vec<String>,
    pty: Option<(u16, u16)>,
) -> Result<i32, Halt> {
    let here = paths::local_node(&paths::find_run_dir()).unwrap_or_else(launch::hostname);
    let elsewhere = set.nodelist.iter().any(|n| !n.eq_ignore_ascii_case(&here));
    if elsewhere || !set.exclude.is_empty() {
        return Err(cmd.fail("--nodelist and --exclude cannot choose the nodes of a job step yet"));
    }
    let (_, cwd) = set.directories(cmd)?;
    let program = command.first().map(String::as_str);
    launch::foresee(cmd, set, &cwd, None, program);
    let spec = StepSpec {
        name,
        argv: command,
        cwd,
        env: launch::blob(&task_environment(cmd, set, false)?),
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
    Session::step(cmd, set, signals, step_cluster(cmd, set)?, request)
}
