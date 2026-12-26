//! The one binary: every Slurm command, both daemons and the shepherd.
//!
//! Called through a link named after a Slurm command it is that command; otherwise the first
//! argument says what to be. Nothing is set up that a command does not need, so that
//! commands start at once.

mod admin;
mod daemons;

use std::path::Path;
use std::process::ExitCode;

use purr_cli::agent::answer;
use purr_node as node;

type Command = fn(Vec<String>) -> i32;

const COMMANDS: [(&str, Command); 9] = [
    ("sacct", purr_cli::sacct::run),
    ("salloc", purr_cli::salloc::run),
    ("sbatch", purr_cli::sbatch::run),
    ("scancel", purr_cli::scancel::run),
    ("scontrol", purr_cli::scontrol::run),
    ("sdiag", purr_cli::sdiag::run),
    ("sinfo", purr_cli::sinfo::run),
    ("squeue", purr_cli::squeue::run),
    ("srun", purr_cli::srun::run),
];

const USAGE: &str = "\
usage: purr COMMAND [ARGUMENT]...
  daemon      run the controller and this node's daemon
  ctld        run the controller only
  noded       run this node's daemon only
  login       give a host that only submits jobs its way to the controller
              (each of these explains its options with --help)
  links DIR   create links named after the Slurm commands in DIR
  check       read the configuration and report what is not honoured (--config)
  keygen FILE write a new cluster key
  hardware    describe this machine as `slurmd -C` does (-G: its GPUs)
  version     print the version
  shell JOBID open a shell in a running job, or run a command there
  why JOBID   say why jobs wait and what would let them start
  events      what happens in the cluster, as lines of JSON (--follow)
  gpus        every GPU, who holds it and who leaves it idle
  fit         what jobs asked for against what they used
  agent       scopes, one-call runs and answers for programs (docs/agents.md)
  replay      what other configurations would have done with a job history
  sacct salloc sbatch scancel scontrol sdiag sinfo squeue srun
";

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
    } else if name == "slurmd" {
        admin::hardware(&args)
    } else {
        let what = if args.is_empty() {
            String::new()
        } else {
            args.remove(0)
        };
        let daemon = |role| explained(daemons::HELP, &args, || report(daemons::run(role, &args)));
        let hardware = || explained(admin::HARDWARE_HELP, &args, || admin::hardware(&args));
        match what.as_str() {
            "daemon" => daemon(daemons::Roles::Both),
            "ctld" => daemon(daemons::Roles::Controller),
            "noded" => daemon(daemons::Roles::Node),
            "login" => explained(daemons::HELP, &args, || report(daemons::login(&args))),
            "shepherd" => node::shepherd::main(args),
            // Only daemons start these two, which is why the usage does not name them.
            "tunnel" => report(daemons::carry()),
            "meter" => node::meter::main(args),
            "hardware" | "slurmd" => hardware(),
            "links" => explained(admin::LINKS_HELP, &args, || report(admin::links(&args))),
            "check" => explained(admin::CHECK_HELP, &args, || admin::check(&args)),
            "keygen" => explained(admin::KEYGEN_HELP, &args, || report(admin::keygen(&args))),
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
    ExitCode::from(u8::try_from(status).unwrap_or(1))
}
