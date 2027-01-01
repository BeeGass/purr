//! The one binary: the plain commands, every Slurm command, both daemons and the shepherd.
//!
//! Called through a link named after a Slurm command it is that command; otherwise the first
//! argument says what to be. Nothing is set up that a command does not need, so that
//! commands start at once.
//!
//! Jobs run on Linux. On macOS there is what a host needs that only submits them.

mod admin;
mod daemons;
mod doctor;
mod init_conf;
mod links;
mod plugin;

use std::path::Path;
use std::process::ExitCode;

use purr_cli::agent::answer;
use purr_cli::plain;

type Command = fn(Vec<String>) -> i32;

const COMMANDS: [(&str, Command); 19] = [
    ("sacct", purr_cli::sacct::run),
    ("sacctmgr", purr_cli::sacctmgr::run),
    ("salloc", purr_cli::salloc::run),
    ("sattach", purr_cli::sattach::run),
    ("sbatch", purr_cli::sbatch::run),
    ("sbcast", purr_cli::sbcast::run),
    ("scancel", purr_cli::scancel::run),
    ("scontrol", purr_cli::scontrol::run),
    ("scrontab", purr_cli::scrontab::run),
    ("sdebug", purr_cli::srun::sdebug),
    ("sdiag", purr_cli::sdiag::run),
    ("sinfo", purr_cli::sinfo::run),
    ("sprio", purr_cli::sprio::run),
    ("squeue", purr_cli::squeue::run),
    ("sreport", purr_cli::sreport::run),
    ("sshare", purr_cli::sshare::run),
    ("srun", purr_cli::srun::run),
    ("sstat", purr_cli::sstat::run),
    ("strigger", purr_cli::strigger::run),
];

const USAGE: &str = "\
usage: purr [--json[=v1]] COMMAND [ARGUMENT]...

The leading --json writes a versioned JSON stream for any command. On a link such
as squeue, use --purr-json. Each command's own --json keeps its usual meaning.

Run something
  run         run a command with the CPUs, memory, time and GPUs it needs, and wait for it
  batch       the same in the background; prints the id of the job
  group       submit dissimilar batch components for one atomic allocation
  image       verify and distribute image layers before launching a step
  service     supervise batch replicas, grow or shrink an elastic worker set
  shell       open a shell in a running job, or run a command there
  sdebug      open a shell alongside a live rank, defaulting to rank zero
  rerun       submit a job again as it was, or show what it was made of
  outcome     record what a job found, or print it
  artifact    publish or fetch an immutable output with verified outcomes
  sweep       have workers pull array indices or parameters inside an allocation
  pool        run short requests in pre-warmed workers on a partition
  progress    report completed steps from a job
  yield       ask a batch job to checkpoint and return its resources
  checkpoint  confirm a saved checkpoint for the current attempt
See what becomes of it
  queue       what runs, what waits, and for what
  why         why a job waits and what would let it start, or how it ended
  logs        what a job printed (-f to follow, --rank and --grep for indexed steps)
  wait        wait until jobs are over, and return their result
  status      all about one job, as JSON
  cancel      end jobs
  undo        bring back cancelled jobs
  history     what ran lately
Look around
  top         the queue, the GPUs and the nodes on one screen
  stacks      where every process of a job stands
  gpus        every GPU, who holds it and who leaves it idle
  fit         what jobs asked for against what they used
  events      what happens in the cluster, as lines of JSON (--follow)
  replay      what other configurations would have done with a job history
For programs that run jobs
  agent       scopes, one-call runs and answers in JSON (docs/agents.md)
  federation  submit once across configured sites, list, inspect or cancel
For whoever looks after the machine
  off, on     take this machine out of service for oneself, and put it back
  daemon      run the controller and this node's daemon
  ctld        run the controller only
  noded       run this node's daemon only
  mps-broker  serve managed GPU leases on a provisioned Linux node
  cxl-blocks  serve an exclusive hardware profile on a provisioned CXL region
  mig-layout  serve an exclusive instance layout on an enabled MIG board
  tenant-fabric  connect an isolated tenant to a named network gateway
  login       give a host that only submits jobs its way to the controller
  doctor      inspect host, config, links, cgroup/systemd and controller readiness
  init        generate starter slurm.conf and purr.conf templates
  check       read the configuration and report what is not honoured (--config)
  import-slurm import historical Slurm `sacct -P` records into purr's store
  plugin      try a configured plugin without a running cluster
  rest        Slurm REST service (Linux only, also as slurmrestd)
  adopt       attach an ssh login to a job on Linux
  hardware    describe this machine as `slurmd -C` does (-G: its GPUs)
  keygen FILE write a new cluster key
  links DIR   create links named after the Slurm commands in DIR
  completions print shell completions for bash, zsh, fish or powershell
  version     print the version
The commands of Slurm
  sacct sacctmgr salloc sattach sbatch sbcast scancel scontrol scrontab sdiag
  sinfo sprio squeue sreport sshare srun sstat strigger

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
    if matches!(name, "srun" | "salloc" | "sattach" | "sdebug") {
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
        "tenant-fabric" => explained(purr_node::tenant_fabric::HELP, args, || {
            report(purr_node::tenant_fabric::run(args))
        }),
        "cxl-blocks" => explained(purr_node::cxl::HELP, args, || {
            report(purr_node::cxl::run(args))
        }),
        "mig-layout" => explained(purr_node::mig::HELP, args, || {
            report(purr_node::mig::run(args))
        }),
        "mps-broker" => explained(purr_node::mps_broker::HELP, args, || {
            report(purr_node::mps_broker::run(args))
        }),
        "adopt" => purr_node::adopt::main(args.to_vec()),
        "rest" | "slurmrestd" => purr_cli::rest::run(args.to_vec()),
        "hardware" | "slurmd" => explained(admin::HARDWARE_HELP, args, || admin::hardware(args)),
        "import-slurm" => {
            explained(
                purr_ctld::import_slurm::HELP,
                args,
                || match purr_ctld::import_slurm::run_cli(args) {
                    Ok(rep) => {
                        if purr_cli::agent::structured::enabled() {
                            say(&purr_cli::json::Json::compact(|j| {
                                j.raw("imported_jobs", rep.imported_jobs);
                                j.raw("imported_steps", rep.imported_steps);
                                j.raw("skipped_existing", rep.skipped_existing);
                                j.raw("skipped_nonfinal", rep.skipped_nonfinal);
                                j.raw("max_job_id", rep.max_job_id);
                            }));
                        } else {
                            say(&format!(
                                "imported {} job(s) and {} step(s) ({} already present, {} non-final skipped; max job id {})\n",
                                rep.imported_jobs,
                                rep.imported_steps,
                                rep.skipped_existing,
                                rep.skipped_nonfinal,
                                rep.max_job_id,
                            ));
                        }
                        0
                    }
                    Err(e) => report(Err(e.to_string())),
                },
            )
        }
        // These helpers and `tunnel` are started by daemons and shepherds.
        "shepherd" => purr_node::shepherd::main(args.to_vec()),
        "bundle-exec" => purr_cli::provenance::run(args),
        "oci-exec" => report(purr_node::oci::run(args)),
        "meter" => purr_node::meter::main(args.to_vec()),
        "pmi" => purr_node::mpi::main(args.to_vec()),
        "receive" => purr_node::files::receive(args),
        "discard" => purr_node::files::discard(args),
        _ => return None,
    })
}

/// Says that it is not possible here, or returns `None` if it is something else.
#[cfg(target_os = "macos")]
fn on_a_node(what: &str, _: &[String]) -> Option<i32> {
    let known = matches!(
        what,
        "daemon"
            | "ctld"
            | "noded"
            | "mps-broker"
            | "cxl-blocks"
            | "mig-layout"
            | "tenant-fabric"
            | "hardware"
            | "import-slurm"
            | "slurmd"
            | "rest"
            | "slurmrestd"
            | "adopt"
    );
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
    let linked = command(&name).is_some() || matches!(name.as_str(), "slurmd" | "slurmrestd");
    let flag = if linked { "--purr-json" } else { "--json" };
    let version = args
        .first()
        .and_then(|arg| arg.strip_prefix(flag))
        .filter(|rest| rest.is_empty() || rest.starts_with('='));
    if let Some(version) = version {
        let supported = matches!(version, "" | "=v1");
        args.remove(0);
        let what = if linked {
            name.clone()
        } else {
            args.first().cloned().unwrap_or_default()
        };
        return exit_code(purr_cli::agent::structured::run(&what, supported, || {
            // A private launcher can exec another program or exchange binary
            // frames on stdio. Refuse only an explicit request to wrap one.
            if !linked
                && matches!(
                    (what.as_str(), args.get(1).map(String::as_str)),
                    (
                        "shepherd"
                            | "bundle-exec"
                            | "oci-exec"
                            | "meter"
                            | "pmi"
                            | "receive"
                            | "discard"
                            | "tunnel",
                        _
                    ) | ("pool", Some("_worker" | "_launch"))
                        | ("agent", Some("cache-exec" | "keep"))
                )
            {
                return purr_cli::agent::structured::private_helper();
            }
            dispatch(name, args)
        }));
    }
    exit_code(dispatch(name, args))
}

fn dispatch(name: String, mut args: Vec<String>) -> i32 {
    if let Some(run) = command(&name) {
        launched(&name, run, args)
    } else {
        let what = if matches!(&*name, "slurmd" | "slurmrestd") {
            name
        } else if args.is_empty() {
            String::new()
        } else {
            args.remove(0)
        };
        if let Some(status) = on_a_node(&what, &args) {
            return status;
        }
        match what.as_str() {
            "login" => explained(daemons::HELP, &args, || report(daemons::login(&args))),
            "tunnel" => report(daemons::carry()),
            "links" => explained(admin::LINKS_HELP, &args, || report(admin::links(&args))),
            "completions" => purr_cli::completions::run(&args),
            "doctor" => explained(doctor::HELP, &args, || doctor::run(&args)),
            "init" => explained(init_conf::HELP, &args, || report(init_conf::run(&args))),
            "check" => explained(admin::CHECK_HELP, &args, || admin::check(&args)),
            "plugin" => explained(plugin::HELP, &args, || report(plugin::test(&args))),
            "keygen" => explained(admin::KEYGEN_HELP, &args, || report(admin::keygen(&args))),
            // What a job prints goes through as it is, also in agent mode.
            "run" => plain::run(args),
            "logs" => plain::logs(args),
            "batch" => answer(|| plain::batch(args)),
            "wait" => answer(|| plain::wait(args)),
            "status" => answer(|| plain::status(args)),
            "group" => answer(|| purr_cli::sbatch::group(&args)),
            "image" => answer(|| purr_cli::image::run(&args)),
            "service" => answer(|| purr_cli::service::run(&args)),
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
            "outcome" => answer(|| purr_cli::outcome::run(args)),
            "artifact" => answer(|| purr_cli::artifact::run(&args)),
            "sweep" => purr_cli::sweep::run(&args),
            "pool" => purr_cli::pool::run(&args),
            "progress" | "yield" | "checkpoint" => answer(|| purr_cli::work::run(&what, &args)),
            "rerun" => answer(|| purr_cli::rerun::run(args)),
            "top" => purr_cli::top::run(args),
            "undo" => answer(|| purr_cli::undo::run(args)),
            "stacks" => answer(|| purr_cli::stacks::run(args)),
            "fit" => answer(|| purr_cli::fit::run(args)),
            "agent" => purr_cli::agent::run(args),
            "federation" => purr_cli::federation::run(args),
            "replay" => {
                let answer = purr_sim::whatif::command("purr replay", &args);
                report(answer.map(|out| say(&out)))
            }
            "version" | "--version" | "-V" => {
                if purr_cli::agent::structured::enabled() {
                    say(&purr_cli::json::Json::compact(|j| {
                        j.str("program", "purr");
                        j.str("version", env!("CARGO_PKG_VERSION"));
                        j.raw("protocol", purr_core::msg::PROTOCOL);
                    }));
                } else {
                    say(concat!("purr ", env!("CARGO_PKG_VERSION"), "\n"));
                }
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
    }
}

fn exit_code(status: i32) -> ExitCode {
    ExitCode::from(u8::try_from(status).unwrap_or(1))
}
