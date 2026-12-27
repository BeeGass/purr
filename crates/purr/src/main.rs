//! The one binary: the plain commands, every Slurm command, both daemons and the shepherd.
//!
//! Called through a link named after a Slurm command it is that command; otherwise the first
//! argument says what to be. Nothing is set up that a command does not need, so that
//! commands start at once.
//!
//! Jobs run on Linux. On macOS there is what a host needs that only submits them.

mod admin;
mod daemons;

use std::path::Path;
use std::process::ExitCode;

use purr_cli::agent::answer;
use purr_cli::plain;

type Command = fn(Vec<String>) -> i32;

const COMMANDS: [(&str, Command); 13] = [
    ("sacct", purr_cli::sacct::run),
    ("sacctmgr", purr_cli::sacctmgr::run),
    ("salloc", purr_cli::salloc::run),
    ("sbatch", purr_cli::sbatch::run),
    ("scancel", purr_cli::scancel::run),
    ("scontrol", purr_cli::scontrol::run),
    ("sdiag", purr_cli::sdiag::run),
    ("sinfo", purr_cli::sinfo::run),
    ("sprio", purr_cli::sprio::run),
    ("squeue", purr_cli::squeue::run),
    ("sreport", purr_cli::sreport::run),
    ("sshare", purr_cli::sshare::run),
    ("srun", purr_cli::srun::run),
];

const USAGE: &str = "\
usage: purr COMMAND [ARGUMENT]...

Run something
  run         run a command with the CPUs, memory, time and GPUs it needs, and wait for it
  batch       the same in the background; prints the id of the job
  shell       open a shell in a running job, or run a command there
See what becomes of it
  queue       what runs, what waits, and for what
  why         why a job waits and what would let it start, or how it ended
  logs        what a job printed (-f: until it is over)
  wait        wait until jobs are over, and return their result
  status      all about one job, as JSON
  cancel      end jobs
  history     what ran lately
Look around
  gpus        every GPU, who holds it and who leaves it idle
  fit         what jobs asked for against what they used
  events      what happens in the cluster, as lines of JSON (--follow)
  replay      what other configurations would have done with a job history
For programs that run jobs
  agent       scopes, one-call runs and answers in JSON (docs/agents.md)
For whoever looks after the machine
  off, on     take this machine out of service for oneself, and put it back
  daemon      run the controller and this node's daemon
  ctld        run the controller only
  noded       run this node's daemon only
  login       give a host that only submits jobs its way to the controller
  check       read the configuration and report what is not honoured (--config)
  hardware    describe this machine as `slurmd -C` does (-G: its GPUs)
  keygen FILE write a new cluster key
  links DIR   create links named after the Slurm commands in DIR
  version     print the version
The commands of Slurm
  sacct sacctmgr salloc sbatch scancel scontrol sdiag sinfo sprio squeue sreport sshare srun

Each of them explains its options with --help.
";

/// What the list of commands does not say about this host.
const HERE: &str = if cfg!(target_os = "linux") {
    ""
} else {
    "Jobs run on Linux. From here they are submitted and watched, by way of `purr login`.\n"
};

fn command(name: &str) -> Option<Command> {
    COMMANDS
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, run)| *run)
}

/// Runs a Slurm command. In agent mode it answers for programs, unless it shows what a job
/// prints.
fn launched(name: &str, run: Command, args: Vec<String>) -> i32 {
    if matches!(name, "srun" | "salloc") {
        return run(args);
    }
    answer(|| run(args))
}

/// Writes to standard output; a reader that went away is no reason to complain.
fn say(text: &str) {
    purr_cli::emit(text);
}

fn report(result: Result<(), String>) -> i32 {
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("purr: error: {e}");
            1
        }
    }
}

/// Runs a subcommand that is not one of Slurm's, or explains it.
fn explained(help: &str, args: &[String], run: impl FnOnce() -> i32) -> i32 {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        say(help);
        return 0;
    }
    run()
}

/// Runs what only makes sense where jobs run, or returns `None` if it is something else.
#[cfg(target_os = "linux")]
fn on_a_node(what: &str, args: &[String]) -> Option<i32> {
    use daemons::{HELP, Roles};
    let daemon = |role| explained(HELP, args, || report(daemons::run(role, args)));
    Some(match what {
        "daemon" => daemon(Roles::Both),
        "ctld" => daemon(Roles::Controller),
        "noded" => daemon(Roles::Node),
        "hardware" | "slurmd" => explained(admin::HARDWARE_HELP, args, || admin::hardware(args)),
        // Only daemons start these and `tunnel`, which is why the usage does not name them.
        "shepherd" => purr_node::shepherd::main(args.to_vec()),
        "meter" => purr_node::meter::main(args.to_vec()),
        _ => return None,
    })
}

/// Says that it is not possible here, or returns `None` if it is something else.
#[cfg(target_os = "macos")]
fn on_a_node(what: &str, _: &[String]) -> Option<i32> {
    let known = matches!(what, "daemon" | "ctld" | "noded" | "hardware" | "slurmd");
    known.then(|| {
        report(Err(format!(
            "jobs run on Linux, so there is no `{what}` here; the commands that submit and \
             watch jobs work, by way of `purr login`"
        )))
    })
}

fn main() -> ExitCode {
    let mut argv = std::env::args_os().map(|a| a.to_string_lossy().into_owned());
    let program = argv.next().unwrap_or_default();
    let name = Path::new(&program)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut args: Vec<String> = argv.collect();
    let status = if let Some(run) = command(&name) {
        launched(&name, run, args)
    } else {
        let what = if name == "slurmd" {
            name
        } else if args.is_empty() {
            String::new()
        } else {
            args.remove(0)
        };
        if let Some(status) = on_a_node(&what, &args) {
            return exit_code(status);
        }
        match what.as_str() {
            "login" => explained(daemons::HELP, &args, || report(daemons::login(&args))),
            "tunnel" => report(daemons::carry()),
            "links" => explained(admin::LINKS_HELP, &args, || report(admin::links(&args))),
            "check" => explained(admin::CHECK_HELP, &args, || admin::check(&args)),
            "keygen" => explained(admin::KEYGEN_HELP, &args, || report(admin::keygen(&args))),
            // What a job prints goes through as it is, also in agent mode.
            "run" => plain::run(args),
            "logs" => plain::logs(args),
            "batch" => answer(|| plain::batch(args)),
            "wait" => answer(|| plain::wait(args)),
            "status" => answer(|| plain::status(args)),
            "cancel" => answer(|| plain::cancel(args)),
            "queue" => answer(|| plain::queue(args)),
            "history" => answer(|| plain::history(args)),
            "off" => answer(|| plain::off(args)),
            "on" => answer(|| plain::on(args)),
            // What Slurm does not have gets no link of its own.
            "shell" => purr_cli::srun::shell(args),
            "events" => answer(|| purr_cli::events::run(args)),
            "why" => answer(|| purr_cli::why::run(args)),
            "gpus" => answer(|| purr_cli::gpus::run(args)),
            "fit" => answer(|| purr_cli::fit::run(args)),
            "agent" => purr_cli::agent::run(args),
            "replay" => {
                let answer = purr_sim::whatif::command("purr replay", &args);
                report(answer.map(|out| say(&out)))
            }
            "version" | "--version" | "-V" => {
                say(concat!("purr ", env!("CARGO_PKG_VERSION"), "\n"));
                0
            }
            "help" | "--help" | "-h" => {
                say(USAGE);
                say(HERE);
                0
            }
            "" => {
                eprint!("{USAGE}");
                1
            }
            other => {
                if let Some(run) = command(other) {
                    launched(other, run, args)
                } else {
                    let unknown = format!("there is no command \"{other}\"");
                    report(Err(format!("{unknown}\nTry \"purr help\" for a list")))
                }
            }
        }
    };
    exit_code(status)
}

fn exit_code(status: i32) -> ExitCode {
    ExitCode::from(u8::try_from(status).unwrap_or(1))
}
