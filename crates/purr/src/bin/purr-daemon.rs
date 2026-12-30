//! Slim daemon binary (`T9.2.1.2.1`).
//!
//! Exposes `daemon`, `ctld`, `noded`, `login`, and node helper entry points
//! (`shepherd`, `meter`, `pmi`, `receive`, `discard`, `tunnel`, `oci-exec`)
//! without referencing `purr_cli`, `purr_sim`, or `purr_plugin`, allowing LTO
//! to strip CLI formatting/parsing code so idle daemon PSS drops below 5 MB.

#[path = "../daemons/mod.rs"]
mod daemons;

use std::io::Write;
use std::process::ExitCode;

#[cfg(target_os = "linux")]
mod admin {
    use std::fmt::Write as _;
    use std::io;
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

    use super::{daemons, say};
    use purr_node as node;

    const LINKS: &[&str] = &[
        "purr",
        "sacct",
        "sacctmgr",
        "salloc",
        "sattach",
        "sbatch",
        "sbcast",
        "scancel",
        "scontrol",
        "scrontab",
        "sdebug",
        "sdiag",
        "sinfo",
        "slurmd",
        "slurmrestd",
        "sprio",
        "squeue",
        "sreport",
        "sshare",
        "srun",
        "sstat",
        "strigger",
    ];

    /// Links Slurm command names in `dir` to the sibling `purr` CLI binary when present.
    pub(crate) fn link(dir: &Path) -> io::Result<()> {
        let exe = std::env::current_exe()?;
        let target = exe.with_file_name("purr");
        if !target.is_file() {
            return Ok(());
        }
        let own = std::fs::metadata(&target)?;
        std::fs::create_dir_all(dir)?;
        for name in LINKS {
            let link = dir.join(name);
            match std::fs::symlink_metadata(&link) {
                Ok(meta) if (meta.dev(), meta.ino()) == (own.dev(), own.ino()) => continue,
                Ok(meta) if meta.is_symlink() => std::fs::remove_file(&link)?,
                Ok(_) => {
                    let why = format!("{} exists and is not a link", link.display());
                    return Err(io::Error::other(why));
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            std::os::unix::fs::symlink(&target, &link)?;
        }
        Ok(())
    }

    pub(crate) const HARDWARE_HELP: &str = "\
usage: purr-daemon hardware [-C | -G]
Prints what this machine is, as a line for slurm.conf, or with -G its GPUs.
";

    pub(crate) fn hardware(args: &[String]) -> i32 {
        let hw = node::hardware::detect();
        let gpus = node::hardware::gpus();
        let text = match args.first().map(String::as_str) {
            None | Some("-C") => {
                let cpus = u32::from(hw.sockets)
                    * u32::from(hw.cores_per_socket)
                    * u32::from(hw.threads_per_core);
                let gres = match gpus.len() {
                    0 => String::new(),
                    n => format!(" Gres=gpu:{n}"),
                };
                format!(
                    "NodeName={} CPUs={cpus} Boards=1 SocketsPerBoard={} CoresPerSocket={} \
                     ThreadsPerCore={} RealMemory={}{gres}\n",
                    daemons::hostname(),
                    hw.sockets,
                    hw.cores_per_socket,
                    hw.threads_per_core,
                    hw.mem_mb
                )
            }
            Some("-G") => {
                let mut lines = String::new();
                for (i, file) in gpus.iter().enumerate() {
                    let file = file.display();
                    let line = "Gres Name=gpu Type=(null) Count=1";
                    let _ = writeln!(lines, "{line} Index={i} File={file}");
                }
                lines.push_str(&node::hardware::slice_lines());
                lines
            }
            Some(_) => {
                eprintln!("usage: purr-daemon hardware [-C | -G]");
                return 1;
            }
        };
        say(&text);
        0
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
    let mut args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let what = if args.is_empty() {
        "daemon".to_owned()
    } else {
        args.remove(0)
    };
    ExitCode::from(u8::try_from(run_daemon(&what, &args)).unwrap_or(1))
}
