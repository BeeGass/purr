//! The daemons of a host: their options and configuration, how they start, and their signals.
//! `purr login` is for every host, the controller and the node daemon are only for those of a
//! cluster, which run Linux.

#[cfg(target_os = "linux")]
mod ha_boot;
#[cfg(target_os = "linux")]
mod roles;
mod tunnels;

use std::fs::Permissions;
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use purr_conf::{DaemonConfig, Loaded, Notice};
use purr_net::paths;
use purr_net::poll::{Poller, Waker};
use purr_plugin::listing;
use rustix::process::Signal;

use tunnels::{Keys, Trust, read_again, tunnel, ways_out};

#[cfg(target_os = "linux")]
pub(crate) use roles::{Roles, hostname, run};
pub(crate) use tunnels::carry;

#[cfg(target_os = "linux")]
pub(crate) const HELP: &str = "\
usage: purr daemon|ctld|noded|login [OPTION]...
  --config=FILE     a .toml document or slurm.conf. Defaults to $SLURM_CONF or /etc/slurm/slurm.conf. A
                    daemon without any makes this machine a cluster of one node. For `login` on
                    a host of no cluster it is a purr.conf, see docs/installation.md
  --name=NODE       the node that this is, if its name is not that of the host
  --state-dir=DIR   where the controller keeps jobs and their history
  --spool-dir=DIR   where the node daemon keeps what runs here
  --run-dir=DIR     where the sockets are; commands find them there with $PURR_RUN_DIR
They run in the foreground and log to standard error, the controller to SlurmctldLogFile if there
is one.
";

#[cfg(target_os = "macos")]
pub(crate) const HELP: &str = "\
usage: purr login [OPTION]...
  --config=FILE     a .toml document, purr.conf or slurm.conf. Defaults to the first available of
                    $SLURM_CONF, /etc/slurm/slurm.conf, /etc/purr/purr.conf and
                    ~/.config/purr/purr.conf
  --run-dir=DIR     where the sockets are; commands find them there with $PURR_RUN_DIR
It runs in the foreground and logs to standard error.
";

/// The options of the daemons.
#[derive(Default)]
#[cfg_attr(target_os = "macos", allow(dead_code))]
struct Args {
    config: Option<PathBuf>,
    state_dir: Option<PathBuf>,
    spool_dir: Option<PathBuf>,
    run_dir: Option<PathBuf>,
    name: Option<String>,
}

fn parse(args: &[String]) -> Result<Args, String> {
    let mut parsed = Args::default();
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let (option, value) = match arg.split_once('=') {
            Some((option, value)) => (option, Some(value.to_owned())),
            None => (arg.as_str(), None),
        };
        let slot = match option {
            "--config" => &mut parsed.config,
            "--state-dir" => &mut parsed.state_dir,
            "--spool-dir" => &mut parsed.spool_dir,
            "--run-dir" => &mut parsed.run_dir,
            "--name" => {
                parsed.name = value.or_else(|| rest.next().cloned());
                continue;
            }
            _ => return Err(format!("unknown option {arg}")),
        };
        let value = value.or_else(|| rest.next().cloned());
        let value = value.filter(|v| !v.is_empty());
        let value = value.ok_or_else(|| format!("{option} needs a value"))?;
        // Kept absolute: hooks and jobs are given these paths and run elsewhere.
        *slot = Some(std::path::absolute(value).map_err(|e| e.to_string())?);
    }
    Ok(parsed)
}

/// Reads the configuration file: that of a cluster, or a `purr.conf` that stands alone and only
/// names others. Without a file, on Linux, this machine is a cluster of one node.
pub(crate) fn load(path: Option<&Path>) -> Result<Loaded, String> {
    match path {
        Some(path) => {
            let alone = purr_conf::stands_alone(path);
            let read = if alone {
                purr_conf::load_peers
            } else {
                purr_conf::load
            };
            read(path).map_err(|e| e.to_string())
        }
        #[cfg(target_os = "linux")]
        None => Ok(roles::this_machine()),
        #[cfg(target_os = "macos")]
        None => Err("there is no configuration here: name a cluster in \
                     ~/.config/purr/purr.conf (see docs/installation.md)"
            .into()),
    }
}

/// Reads the configuration for a daemon run by `me`.
///
/// An ordinary user who tries purr beside an installed Slurm does so with the site's file. The
/// programs in it are not for them: an epilog may end every process of the user whose job is
/// over, or tell others about it. They run if the daemon belongs to root or the file's
/// `SlurmUser`, or if the file is the user's own. Nor are the site's log and directories.
fn load_for(me: u32, path: Option<&Path>) -> Result<Loaded, String> {
    let mut loaded = load(path)?;
    let owner = |path: &Path| std::fs::metadata(path).map(|m| m.uid());
    let of_site = me == 0 || slurm_user(&loaded.daemon).is_some_and(|(uid, _)| uid == me);
    let foreign = |path: &&Path| !of_site && owner(path).is_ok_and(|uid| uid != me);
    let Some(path) = path.filter(foreign) else {
        return Ok(loaded);
    };
    let usual = DaemonConfig::default();
    loaded.daemon.ctld_log = None;
    loaded.daemon.state_dir = usual.state_dir;
    loaded.daemon.spool_dir = usual.spool_dir;
    loaded.daemon.jwt = None;
    let params = &mut loaded.cluster.params;
    let mut left_out = Vec::new();
    for (key, programs) in [
        ("PrologSlurmctld", &mut params.ctld_prolog),
        ("EpilogSlurmctld", &mut params.ctld_epilog),
        ("Prolog", &mut params.node.prolog),
        ("Epilog", &mut params.node.epilog),
    ] {
        if !std::mem::take(programs).is_empty() {
            left_out.push(key);
        }
    }
    if params.node.health_check.take().is_some() {
        left_out.push("HealthCheckProgram");
    }
    params.node.plugins.clear();
    if !std::mem::take(&mut params.plugins).is_empty() {
        left_out.push("Plugin");
    }
    if !left_out.is_empty() {
        loaded.notices.push(Notice {
            place: path.display().to_string(),
            key: left_out.join(", "),
            text: "not run, since the file belongs to somebody else; start the daemon with a copy \
                   of your own (--config) if you want that"
                .into(),
            severe: false,
        });
    }
    Ok(loaded)
}

/// Leaves in the run directory which plugins the commands of this host have to do with, or takes
/// away what an earlier configuration left there.
fn list_plugins(run_dir: &Path, loaded: &Loaded) -> Result<(), String> {
    let file = run_dir.join(listing::FILE);
    let done = match listing::write(&loaded.cluster.params.plugins) {
        Some(list) => {
            // All at once, for everybody to read.
            let new = file.with_extension("new");
            std::fs::write(&new, list)
                .and_then(|()| std::fs::set_permissions(&new, Permissions::from_mode(0o644)))
                .and_then(|()| std::fs::rename(&new, &file))
        }
        None => match std::fs::remove_file(&file) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        },
    };
    done.map_err(|e| {
        let file = file.display();
        format!("{file}: {e}; the commands do not take part in the configured plugins")
    })
}

/// `SlurmUser` and their group, if the file names one who exists here.
fn slurm_user(daemon: &DaemonConfig) -> Option<(u32, u32)> {
    let name = daemon.slurm_user.as_deref()?;
    let user = purr_sys::user::by_name(name);
    let user = user.or_else(|| purr_sys::user::by_uid(name.parse().ok()?));
    user.map(|u| (u.uid, u.gid))
}

fn warn(done: Result<(), String>) {
    if let Err(why) = done {
        eprintln!("purr: warning: {why}");
    }
}

/// The run directory, made if it does not exist yet. Kept absolute: hooks and jobs are
/// given it and run elsewhere.
fn run_directory(given: Option<PathBuf>) -> Result<PathBuf, String> {
    let root = rustix::process::geteuid().is_root();
    let dir = given.unwrap_or_else(|| paths::own_run_dir(root));
    let dir = std::path::absolute(dir).map_err(|e| e.to_string())?;
    if paths::node(&dir).as_os_str().len() > paths::SOCKET_PATH {
        let why = "too long for the path of a socket, choose another with --run-dir";
        return Err(format!("{}: {why}", dir.display()));
    }
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(if root { 0o755 } else { 0o700 })
        .create(&dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?;
    Ok(dir)
}

/// Catches the signals a daemon gets. The waker fires when one has arrived.
fn signal_waker() -> Result<Waker, String> {
    let waker = Waker::new().map_err(|e| e.to_string())?;
    let caught = [Signal::TERM, Signal::INT, Signal::HUP, Signal::USR2].map(Signal::as_raw);
    purr_sys::signal::watch(&caught, waker.writer()).map_err(|e| e.to_string())?;
    Ok(waker)
}

/// Waits for SIGTERM or SIGINT, or until `over` says that there is nothing left to wait
/// for. The other signals that daemons get must not end them; SIGHUP calls `reload`.
fn wait_for_end(signals: &Waker, over: impl Fn() -> bool, reload: impl Fn()) -> Result<(), String> {
    let poller = Poller::new().map_err(|e| e.to_string())?;
    poller.add(signals, 0, false).map_err(|e| e.to_string())?;
    let has = |arrived: u64, signal: Signal| arrived & (1 << signal.as_raw()) != 0;
    let mut ready = Vec::new();
    while !over() {
        poller.wait(None, &mut ready).map_err(|e| e.to_string())?;
        signals.clear();
        let arrived = purr_sys::signal::take();
        if has(arrived, Signal::TERM) || has(arrived, Signal::INT) {
            break;
        }
        if has(arrived, Signal::HUP) {
            reload();
        }
    }
    Ok(())
}

/// A host that only submits gets a way to the controller, to the nodes and to other
/// clusters, and nothing else: it is not a node. One that belongs to no cluster, as a laptop
/// does, has ways to others only.
pub(crate) fn login(args: &[String]) -> Result<(), String> {
    let args = parse(args)?;
    let path = args.config.clone().or_else(purr_conf::find_for_login);
    let me = rustix::process::geteuid().as_raw();
    let loaded = load_for(me, path.as_deref())?;
    let alone = loaded.cluster.nodes.is_empty();
    if alone && loaded.daemon.peers.iter().all(|p| p.controller.is_none()) {
        return Err(
            "there is no cluster to use: name one in a PeerCluster line with \
                    Controller and KeyFile"
                .into(),
        );
    }
    // A host of a cluster has to prove that with its key.
    let keys = Keys::load(&loaded.daemon)?;
    let keys = keys.filter(|_| alone || loaded.daemon.key_file.is_some());
    let keys = keys
        .ok_or("a host that only submits jobs needs the cluster key: set KeyFile in purr.conf")?;
    let run_dir = run_directory(args.run_dir)?;
    let signals = signal_waker()?;
    let tunnel = tunnel(&keys, &loaded, &run_dir)?;
    ways_out(&tunnel, &keys, &loaded, &run_dir)?;
    warn(list_plugins(&run_dir, &loaded));
    purr_sys::os::sd_notify("READY=1");
    let trust = Trust::of(&loaded.daemon);
    let reload = || {
        read_again(path.as_deref(), Some(&tunnel), &trust);
        if let Ok(loaded) = load_for(me, path.as_deref()) {
            warn(list_plugins(&run_dir, &loaded));
        }
    };
    wait_for_end(&signals, || false, reload)
}

/// Prints the node's `slurm.conf` line (`-C`) or its GPUs (`-G`) using `say`.
#[cfg(target_os = "linux")]
pub(crate) fn print_hardware(prog: &str, args: &[String], say: fn(&str)) -> i32 {
    use std::fmt::Write as _;
    let hw = purr_node::hardware::detect();
    let gpus = purr_node::hardware::gpus();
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
                hostname(),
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
            // For gres.conf, where MIG has divided a card.
            lines.push_str(&purr_node::hardware::slice_lines());
            lines
        }
        Some(_) => {
            eprintln!("usage: {prog} hardware [-C | -G]");
            return 1;
        }
    };
    say(&text);
    0
}

#[cfg(test)]
mod tests;
