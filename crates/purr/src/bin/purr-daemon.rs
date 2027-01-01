//! Slim daemon binary (`T9.2.1.2.1`).
//!
//! Exposes `daemon`, `ctld`, `noded`, `login`, and node helper entry points
//! (`shepherd`, `meter`, `pmi`, `receive`, `discard`, `tunnel`, `oci-exec`)
//! without referencing `purr_cli`, `purr_sim`, or `purr_plugin`, allowing LTO
//! to strip CLI formatting/parsing code so idle daemon PSS drops below 5 MB.

#[path = "../daemons/mod.rs"]
mod daemons;
#[cfg(target_os = "linux")]
#[path = "../links.rs"]
mod links;

use std::io::Write;
use std::process::ExitCode;

#[cfg(target_os = "linux")]
mod admin {
    use std::io;
    use std::path::Path;

    use super::{daemons, links, say};

    /// Links Slurm command names in `dir` to the sibling `purr` CLI binary when present.
    pub(crate) fn link(dir: &Path) -> io::Result<()> {
        let exe = std::env::current_exe()?;
        let target = exe.with_file_name("purr");
        if !target.is_file() {
            return Ok(());
        }
        links::link_commands_to(dir, &target)
    }

    pub(crate) const HARDWARE_HELP: &str = "\
usage: purr-daemon hardware [-C | -G]
Prints what this machine is, as a line for slurm.conf, or with -G its GPUs.
";

    pub(crate) fn hardware(args: &[String]) -> i32 {
        daemons::print_hardware("purr-daemon", args, say)
    }
}

/// Writes to standard output, ignoring broken pipes.
pub(crate) fn say(text: &str) {
    let mut out = std::io::stdout().lock();
    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort stdout write ignoring EPIPE on closed pipe
    let _ = out.write_all(text.as_bytes());
}

fn report(result: Result<(), String>) -> i32 {
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("purr-daemon: error: {e}");
            1
        }
    }
}

fn explained(help: &str, args: &[String], run: impl FnOnce() -> i32) -> i32 {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        say(help);
        return 0;
    }
    run()
}

#[cfg(target_os = "linux")]
fn run_daemon(what: &str, args: &[String]) -> i32 {
    use daemons::{HELP, Roles};
    let daemon = |role| explained(HELP, args, || report(daemons::run(role, args)));
    match what {
        "daemon" => daemon(Roles::Both),
        "ctld" => daemon(Roles::Controller),
        "noded" => daemon(Roles::Node),
        "login" => explained(HELP, args, || report(daemons::login(args))),
        "tunnel" => report(daemons::carry()),
        "shepherd" => purr_node::shepherd::main(args.to_vec()),
        "oci-exec" => report(purr_node::oci::run(args)),
        "meter" => purr_node::meter::main(args.to_vec()),
        "pmi" => purr_node::mpi::main(args.to_vec()),
        "receive" => purr_node::files::receive(args),
        "discard" => purr_node::files::discard(args),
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
        "hardware" | "slurmd" => explained(admin::HARDWARE_HELP, args, || admin::hardware(args)),
        "version" | "--version" | "-V" => {
            say(concat!("purr-daemon ", env!("CARGO_PKG_VERSION"), "\n"));
            0
        }
        "help" | "--help" | "-h" => {
            say(HELP);
            0
        }
        other => report(Err(format!("unknown daemon command \"{other}\""))),
    }
}

#[cfg(not(target_os = "linux"))]
fn run_daemon(what: &str, args: &[String]) -> i32 {
    match what {
        "login" => explained(daemons::HELP, args, || report(daemons::login(args))),
        "tunnel" => report(daemons::carry()),
        "version" | "--version" | "-V" => {
            say(concat!("purr-daemon ", env!("CARGO_PKG_VERSION"), "\n"));
            0
        }
        _ => report(Err(format!("`{what}` requires Linux"))),
    }
}

fn main() -> ExitCode {
    let mut args = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned());
    let what = args.next().unwrap_or_else(|| "daemon".to_owned());
    let rest: Vec<String> = args.collect();
    ExitCode::from(u8::try_from(run_daemon(&what, &rest)).unwrap_or(1))
}
