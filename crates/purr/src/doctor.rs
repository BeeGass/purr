//! `purr doctor`: host, configuration, command-link, GPU/PMI, and controller readiness check.

use std::fmt::Write as _;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use crate::{daemons, say};

/// Help text for `purr doctor`.
pub(crate) const HELP: &str = "\
usage: purr doctor [--config FILE] [--strict]

Inspects this machine, its configuration, Slurm command links, cgroup/systemd
support, detected GPUs/PMI shims, and live controller reachability, and prints
concrete remedies for anything missing.

Options:
  --config=FILE   configuration file to validate instead of the default path
  --strict        exit with 1 if any check reports a warning
";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Level {
    Ok,
    Note,
    Warn,
}

impl Level {
    const fn tag(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Note => "note",
            Self::Warn => "warn",
        }
    }
}

#[derive(Clone, Debug)]
struct CheckItem {
    name: &'static str,
    level: Level,
    summary: String,
    remedy: Option<String>,
}

fn host_name() -> String {
    let raw = rustix::system::uname()
        .nodename()
        .to_string_lossy()
        .into_owned();
    if raw.is_empty() {
        "localhost".to_owned()
    } else {
        raw
    }
}

fn check_host() -> CheckItem {
    let host = host_name();
    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;
    let wsl = std::env::var_os("WSL_DISTRO_NAME").is_some()
        || Path::new("/proc/sys/fs/binfmt_misc/WSLInterop").exists();
    let container = Path::new("/.dockerenv").exists() || Path::new("/run/.containerenv").exists();
    let env_kind = if wsl {
        "WSL 2"
    } else if container {
        "container"
    } else if cfg!(target_os = "macos") {
        "macOS client"
    } else {
        "native Linux"
    };
    CheckItem {
        name: "host",
        level: Level::Ok,
        summary: format!("{os}/{arch} ({env_kind}) on {host}"),
        remedy: None,
    }
}

#[cfg(target_os = "linux")]
fn check_cgroup() -> CheckItem {
    let controllers_path = Path::new("/sys/fs/cgroup/cgroup.controllers");
    let Ok(raw) = std::fs::read_to_string(controllers_path) else {
        return CheckItem {
            name: "cgroup_v2",
            level: Level::Warn,
            summary: "/sys/fs/cgroup/cgroup.controllers not found (cgroup v2 unavailable)"
                .to_owned(),
            remedy: Some(
                "boot with systemd.unified_cgroup_hierarchy=1 (or run with --privileged in containers)"
                    .to_owned(),
            ),
        };
    };
    let present: Vec<&str> = raw.split_whitespace().collect();
    let missing: Vec<&str> = ["cpu", "memory", "pids"]
        .into_iter()
        .filter(|want| !present.contains(want))
        .collect();
    if missing.is_empty() {
        CheckItem {
            name: "cgroup_v2",
            level: Level::Ok,
            summary: format!("unified cgroup v2 active ({})", present.join(" ")),
            remedy: None,
        }
    } else {
        CheckItem {
            name: "cgroup_v2",
            level: Level::Warn,
            summary: format!(
                "cgroup v2 mounted, missing controllers: {}",
                missing.join(", ")
            ),
            remedy: Some(
                "enable Delegate=yes in systemd unit or enable cgroup controllers in kernel cmdline"
                    .to_owned(),
            ),
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn check_cgroup() -> CheckItem {
    CheckItem {
        name: "cgroup_v2",
        level: Level::Note,
        summary: "client-only host (compute jobs and cgroup v2 isolation run on Linux nodes)"
            .to_owned(),
        remedy: None,
    }
}

fn check_service_manager() -> CheckItem {
    if cfg!(target_os = "macos") {
        return CheckItem {
            name: "service",
            level: Level::Note,
            summary: "macOS launchd / brew services available for `purr login`".to_owned(),
            remedy: Some(
                "run `brew services start beegass/purr/purr` or `purr login` after configuring purr.conf"
                    .to_owned(),
            ),
        };
    }
    let is_root = rustix::process::geteuid().is_root();
    let system_sd = Path::new("/run/systemd/system").is_dir();
    let user_sd = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .is_some_and(|d| d.join("systemd").is_dir());
    if system_sd {
        let hint = if is_root {
            "systemctl enable --now purr"
        } else {
            "sudo systemctl enable --now purr (or `systemctl --user enable --now purr` rootless)"
        };
        CheckItem {
            name: "service",
            level: Level::Ok,
            summary: format!("systemd active (start service with `{hint}`)"),
            remedy: None,
        }
    } else if user_sd {
        CheckItem {
            name: "service",
            level: Level::Ok,
            summary: "user systemd session active (`systemctl --user enable --now purr`)"
                .to_owned(),
            remedy: None,
        }
    } else {
        CheckItem {
            name: "service",
            level: Level::Note,
            summary: "systemd runtime directory not detected; foreground `purr daemon` supported"
                .to_owned(),
            remedy: None,
        }
    }
}

fn check_key_permissions(key_path: &Path) -> Option<String> {
    let Ok(meta) = std::fs::metadata(key_path) else {
        return Some(format!(
            "key file {} does not exist yet; generate one with `purr keygen {}`",
            key_path.display(),
            key_path.display()
        ));
    };
    let mode = meta.permissions().mode() & 0o777;
    if (mode & 0o077) != 0 {
        return Some(format!(
            "key file {} has mode {:04o}; restrict it with `chmod 600 {}`",
            key_path.display(),
            mode,
            key_path.display()
        ));
    }
    None
}

fn check_config(explicit: Option<&Path>) -> Result<CheckItem, String> {
    let discovered = explicit.map(Path::to_path_buf).or_else(|| {
        if cfg!(target_os = "macos") {
            purr_conf::find_for_login()
        } else {
            purr_conf::find()
        }
    });
    let Some(path) = discovered else {
        return Ok(if cfg!(target_os = "macos") {
            CheckItem {
                name: "config",
                level: Level::Note,
                summary: "no ~/.config/purr/purr.conf yet (needed to reach a Linux cluster)"
                    .to_owned(),
                remedy: Some(
                    "generate a starter client config with `purr init --mode=client --cluster=lab --controller=HOST:6817`"
                        .to_owned(),
                ),
            }
        } else {
            CheckItem {
                name: "config",
                level: Level::Ok,
                summary: "no slurm.conf found; zero-config single-machine mode ready".to_owned(),
                remedy: Some("optional: run `purr init` to print a starter slurm.conf".to_owned()),
            }
        });
    };

    let loaded = match daemons::load(Some(&path)) {
        Ok(loaded) => loaded,
        Err(err) => {
            if explicit.is_some() {
                return Err(err);
            }
            return Ok(CheckItem {
                name: "config",
                level: Level::Warn,
                summary: format!("{}: {err}", path.display()),
                remedy: Some(format!(
                    "inspect with `purr check --config {}`",
                    path.display()
                )),
            });
        }
    };

    let severe = loaded.notices.iter().filter(|n| n.severe).count();
    let notices = loaded.notices.len();
    let mut key_warn = None;
    if let Some(key_file) = &loaded.daemon.key_file {
        key_warn = check_key_permissions(key_file);
    }
    if key_warn.is_none() {
        for peer in &loaded.daemon.peers {
            if let Some(issue) = check_key_permissions(&peer.key_file) {
                key_warn = Some(issue);
                break;
            }
        }
    }

    if severe > 0 {
        Ok(CheckItem {
            name: "config",
            level: Level::Warn,
            summary: format!(
                "{} loaded (cluster {}, {severe} severe notice(s) of {notices})",
                path.display(),
                loaded.cluster.name
            ),
            remedy: Some(format!(
                "run `purr check --config {}` for full details",
                path.display()
            )),
        })
    } else if let Some(issue) = key_warn {
        Ok(CheckItem {
            name: "config",
            level: Level::Warn,
            summary: format!("{} loaded, key issue: {issue}", path.display()),
            remedy: Some(issue),
        })
    } else {
        Ok(CheckItem {
            name: "config",
            level: Level::Ok,
            summary: format!(
                "{} valid (cluster {}, {} node(s), {} partition(s), {notices} notice(s))",
                path.display(),
                loaded.cluster.name,
                loaded.cluster.nodes.len(),
                loaded.cluster.partitions.len()
            ),
            remedy: None,
        })
    }
}

fn check_command_links() -> CheckItem {
    let Ok(own_exe) = std::env::current_exe() else {
        return CheckItem {
            name: "commands",
            level: Level::Note,
            summary: "could not determine current executable path".to_owned(),
            remedy: None,
        };
    };
    let Ok(own_meta) = std::fs::metadata(&own_exe) else {
        return CheckItem {
            name: "commands",
            level: Level::Note,
            summary: "could not stat current executable".to_owned(),
            remedy: None,
        };
    };
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    let probe_cmds = ["sbatch", "srun", "squeue", "sinfo", "scontrol", "sacct"];
    let mut linked = 0usize;
    let mut foreign = Vec::new();
    for cmd in probe_cmds {
        let found = std::env::split_paths(&path_var)
            .map(|dir| dir.join(cmd))
            .find(|p| p.is_file());
        if let Some(bin) = found {
            if let Ok(meta) = std::fs::metadata(&bin)
                && (meta.dev(), meta.ino()) == (own_meta.dev(), own_meta.ino())
            {
                linked += 1;
            } else {
                foreign.push(format!("{cmd} ({})", bin.display()));
            }
        }
    }
    let link_target = if rustix::process::geteuid().is_root() {
        "purr links /usr/local/bin"
    } else {
        "purr links ~/.local/bin"
    };
    if linked == probe_cmds.len() {
        CheckItem {
            name: "commands",
            level: Level::Ok,
            summary: "Slurm command links in PATH resolve to this purr binary".to_owned(),
            remedy: None,
        }
    } else if !foreign.is_empty() {
        CheckItem {
            name: "commands",
            level: Level::Note,
            summary: format!(
                "{linked}/{} commands link to purr; other binaries ahead in PATH: {}",
                probe_cmds.len(),
                foreign.join(", ")
            ),
            remedy: Some(format!(
                "run `{link_target}` and place that directory ahead in PATH when ready to switch"
            )),
        }
    } else {
        CheckItem {
            name: "commands",
            level: Level::Note,
            summary: format!(
                "{linked}/{} Slurm command links found in PATH",
                probe_cmds.len()
            ),
            remedy: Some(format!(
                "create Slurm command symlinks with `{link_target}`"
            )),
        }
    }
}

#[cfg(target_os = "linux")]
fn check_hardware_and_pmi() -> CheckItem {
    let hw = purr_node::hardware::detect();
    let gpus = purr_node::hardware::gpus();
    let cpus =
        u32::from(hw.sockets) * u32::from(hw.cores_per_socket) * u32::from(hw.threads_per_core);
    let pmi_present = ["/usr/lib/purr/libpmi2.so", "/usr/local/lib/purr/libpmi2.so"]
        .into_iter()
        .any(|p| Path::new(p).is_file())
        || std::env::current_exe()
            .ok()
            .and_then(|e| e.parent()?.parent().map(|p| p.join("lib/purr/libpmi2.so")))
            .is_some_and(|p| p.is_file());
    let pmi_note = if pmi_present {
        "libpmi/libpmi2 shims installed"
    } else {
        "built-in `srun --mpi=pmi2|pmix` active"
    };
    CheckItem {
        name: "hardware",
        level: Level::Ok,
        summary: format!(
            "{cpus} CPU thread(s), {} MiB RAM, {} GPU(s); {pmi_note}",
            hw.mem_mb,
            gpus.len()
        ),
        remedy: None,
    }
}

#[cfg(not(target_os = "linux"))]
fn check_hardware_and_pmi() -> CheckItem {
    CheckItem {
        name: "hardware",
        level: Level::Ok,
        summary: "client binaries and shell completions available locally".to_owned(),
        remedy: None,
    }
}

fn check_controller() -> CheckItem {
    let run_dir = purr_net::paths::find_run_dir();
    let sock = purr_net::paths::controller(&run_dir);
    if UnixStream::connect(&sock).is_ok() {
        return CheckItem {
            name: "controller",
            level: Level::Ok,
            summary: format!("reachable at {}", sock.display()),
            remedy: None,
        };
    }
    let start_cmd = if cfg!(target_os = "macos") {
        "start `purr login` (or `brew services start beegass/purr/purr`)"
    } else if rustix::process::geteuid().is_root() {
        "start `systemctl enable --now purr` (or `purr daemon`)"
    } else {
        "start `sudo systemctl enable --now purr`, `systemctl --user enable --now purr`, or `purr daemon`"
    };
    CheckItem {
        name: "controller",
        level: Level::Note,
        summary: format!("no local daemon listening at {} yet", sock.display()),
        remedy: Some(start_cmd.to_owned()),
    }
}

fn parse_args(args: &[String]) -> Result<(Option<PathBuf>, bool), String> {
    let mut config = None;
    let mut strict = false;
    let mut idx = 0;
    while idx < args.len() {
        let arg = &args[idx];
        if arg == "--strict" {
            strict = true;
        } else if arg == "--config" {
            idx += 1;
            let Some(val) = args.get(idx) else {
                return Err("--config requires a FILE argument".to_owned());
            };
            config = Some(PathBuf::from(val));
        } else if let Some(val) = arg.strip_prefix("--config=") {
            config = Some(PathBuf::from(val));
        } else {
            return Err(format!(
                "unknown option \"{arg}\" (try `purr doctor --help`)"
            ));
        }
        idx += 1;
    }
    Ok((config, strict))
}

/// Runs `purr doctor`.
pub(crate) fn run(args: &[String]) -> i32 {
    let (config_path, strict) = match parse_args(args) {
        Ok(parsed) => parsed,
        Err(err) => {
            eprintln!("purr: error: {err}");
            return 1;
        }
    };
    let config_item = match check_config(config_path.as_deref()) {
        Ok(item) => item,
        Err(err) => {
            eprintln!("purr: error: {err}");
            return 1;
        }
    };

    let items = [
        check_host(),
        check_cgroup(),
        check_service_manager(),
        config_item,
        check_command_links(),
        check_hardware_and_pmi(),
        check_controller(),
    ];
    let warnings = items.iter().filter(|i| i.level == Level::Warn).count();

    if purr_cli::agent::structured::enabled() {
        say(&purr_cli::json::Json::compact(|j| {
            j.raw("ok", warnings == 0);
            j.raw("warnings", warnings);
            j.arr("checks", |arr| {
                for item in &items {
                    arr.obj("", |o| {
                        o.str("name", item.name);
                        o.str("status", item.level.tag());
                        o.str("summary", &item.summary);
                        if let Some(rem) = &item.remedy {
                            o.str("remedy", rem);
                        }
                    });
                }
            });
        }));
        return i32::from(strict && warnings > 0);
    }

    let mut out = String::new();
    let _ = writeln!(out, "purr {} readiness check\n", env!("CARGO_PKG_VERSION"));
    for item in &items {
        let _ = writeln!(
            out,
            "  [{:<4}] {:<12} {}",
            item.level.tag(),
            item.name,
            item.summary
        );
        if let Some(rem) = &item.remedy {
            let _ = writeln!(out, "         -> {rem}");
        }
    }
    let _ = writeln!(
        out,
        "\nsummary: {} ok, {} note(s), {warnings} warning(s)",
        items.iter().filter(|i| i.level == Level::Ok).count(),
        items.iter().filter(|i| i.level == Level::Note).count()
    );
    say(&out);
    i32::from(strict && warnings > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_doctor_flags_and_validates_explicit_config() {
        let (cfg, strict) =
            parse_args(&["--strict".to_owned(), "--config=/tmp/a.conf".to_owned()]).unwrap();
        assert!(strict);
        assert_eq!(cfg, Some(PathBuf::from("/tmp/a.conf")));
        assert!(parse_args(&["--unknown".to_owned()]).is_err());

        let dir = tempfile::tempdir().unwrap();
        let conf = dir.path().join("slurm.conf");
        std::fs::write(
            &conf,
            "ClusterName=doccheck\nSlurmctldHost=localhost\nNodeName=n1 CPUs=4 RealMemory=2048\nPartitionName=main Nodes=ALL Default=YES\n",
        )
        .unwrap();
        let item = check_config(Some(&conf)).unwrap();
        assert_eq!(item.level, Level::Ok);
        assert!(item.summary.contains("doccheck"));
    }
}
