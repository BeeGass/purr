//! The daemon roles: their options and configuration, where they keep their things, how they
//! start, and their signals.

mod tunnels;

use std::io;
use std::os::fd::AsFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use purr_conf::{DaemonConfig, Loaded, Notice};
use purr_core::cluster::NodeConfig;
use purr_ctld::Settings;
use purr_net::paths;
use purr_net::poll::{Poller, Waker};
use rustix::process::Signal;

use crate::node;
use tunnels::{Keys, Trust, read_again, tunnel, tunnels, ways_out};

pub(crate) use tunnels::carry;

/// Longest path of a Unix socket.
const SOCKET_PATH: usize = 107;
/// How long the controller of a single machine waits for its node before it starts without it.
const GREETING: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Roles {
    Both,
    Controller,
    Node,
}

pub(crate) const HELP: &str = "\
usage: purr daemon|ctld|noded|login [OPTION]...
  --config=FILE     slurm.conf; if not given that of $SLURM_CONF, or /etc/slurm/slurm.conf. A
                    daemon without any makes this machine a cluster of one node
  --name=NODE       the node that this is, if its name is not that of the host
  --state-dir=DIR   where the controller keeps jobs and their history
  --spool-dir=DIR   where the node daemon keeps what runs here
  --run-dir=DIR     where the sockets are; commands find them there with $PURR_RUN_DIR
They run in the foreground and log to standard error, the controller to SlurmctldLogFile if there
is one.
";

/// The options of the daemons.
#[derive(Default)]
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

/// The host name up to the first dot, which is what `NodeName` is matched against.
pub(crate) fn hostname() -> String {
    let uname = rustix::system::uname();
    let full = uname.nodename().to_string_lossy();
    full.split('.').next().unwrap_or_default().to_owned()
}

/// Reads the configuration file, and without one describes a one-node cluster made of this
/// machine.
pub(crate) fn load(path: Option<&Path>) -> Result<Loaded, String> {
    if let Some(path) = path {
        return purr_conf::load(path).map_err(|e| e.to_string());
    }
    let hardware = node::hardware::detect();
    let gpus = node::hardware::gpus().len() as u32;
    let cores = hardware.sockets.saturating_mul(hardware.cores_per_socket);
    Ok(purr_conf::single_node(
        &hostname(),
        cores,
        hardware.threads_per_core,
        hardware.mem_mb,
        gpus,
    ))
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

/// `SlurmUser` and their group, if the file names one who exists here.
fn slurm_user(daemon: &DaemonConfig) -> Option<(u32, u32)> {
    let name = daemon.slurm_user.as_deref()?;
    let user = purr_sys::user::by_name(name);
    let user = user.or_else(|| purr_sys::user::by_uid(name.parse().ok()?));
    user.map(|u| (u.uid, u.gid))
}

fn settings(loaded: &Loaded) -> Settings {
    Settings {
        cluster: loaded.cluster.clone(),
        log_file: loaded.daemon.ctld_log.clone(),
        slurm_user: slurm_user(&loaded.daemon),
        notices: loaded.notices.iter().map(ToString::to_string).collect(),
        keep_history: loaded
            .cluster
            .params
            .keep_history
            .map(|kept| Duration::from_millis(kept.0.unsigned_abs())),
    }
}

/// Where a user without root keeps state.
fn user_state() -> PathBuf {
    let absolute = |name| {
        let path = PathBuf::from(std::env::var_os(name)?);
        path.is_absolute().then_some(path)
    };
    let base = absolute("XDG_STATE_HOME").or_else(|| Some(absolute("HOME")?.join(".local/state")));
    match base {
        Some(base) => base.join("purr"),
        None => std::env::temp_dir().join(format!("purr-{}", rustix::process::geteuid().as_raw())),
    }
}

/// The directory for the controller's state or a node's spool: the one given, else the one
/// configured, else one that fits whoever runs the daemon. Defaults that only root can
/// write are no use to an ordinary user.
fn directory(
    given: Option<&PathBuf>,
    configured: Option<&Path>,
    default: &Path,
    system: &str,
    user: PathBuf,
) -> PathBuf {
    let root = rustix::process::geteuid().is_root();
    match (given, configured) {
        (Some(dir), _) => dir.clone(),
        (None, Some(dir)) if root || dir != default => dir.join("purr"),
        _ if root => system.into(),
        _ => user,
    }
}

/// The node that this daemon is: the name given, else the configured node of this host.
fn node_name(given: Option<&str>, nodes: &[NodeConfig]) -> String {
    if let Some(name) = given {
        return name.to_owned();
    }
    let host = hostname();
    let found = nodes.iter().find(|n| n.name == host);
    let found = found.or_else(|| nodes.iter().find(|n| n.hostname == host));
    let found = found.or_else(|| nodes.iter().find(|n| n.hostname == "localhost"));
    found.map_or(host, |n| n.name.clone())
}

/// True if the controller of the cluster runs on this node's host.
fn controller_is_here(daemon: &DaemonConfig, node: &str, nodes: &[NodeConfig]) -> bool {
    let host = daemon.controller_host.as_str();
    let of_node = nodes.iter().find(|n| n.name == node);
    host == "localhost"
        || host == node
        || host == hostname()
        || of_node.is_some_and(|n| n.hostname == host)
}

/// The run directory, made if it does not exist yet. Kept absolute: hooks and jobs are
/// given it and run elsewhere.
fn run_directory(given: Option<PathBuf>) -> Result<PathBuf, String> {
    let root = rustix::process::geteuid().is_root();
    let dir = given.unwrap_or_else(|| paths::own_run_dir(root));
    let dir = std::path::absolute(dir).map_err(|e| e.to_string())?;
    if paths::node(&dir).as_os_str().len() > SOCKET_PATH {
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
    purr_sys::signal::watch(&caught, waker.as_fd()).map_err(|e| e.to_string())?;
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
/// clusters, and nothing else: it is not a node.
pub(crate) fn login(args: &[String]) -> Result<(), String> {
    let args = parse(args)?;
    let path = args.config.clone().or_else(purr_conf::find);
    let loaded = load(path.as_deref())?;
    let keys = Keys::load(&loaded.daemon)?.filter(|_| loaded.daemon.key_file.is_some());
    let keys = keys
        .ok_or("a host that only submits jobs needs the cluster key: set KeyFile in purr.conf")?;
    let run_dir = run_directory(args.run_dir)?;
    let signals = signal_waker()?;
    let tunnel = tunnel(&keys, &loaded, &run_dir)?;
    ways_out(&tunnel, &keys, &loaded, &run_dir)?;
    purr_ctld::sd_notify("READY=1");
    let trust = Trust::of(&loaded.daemon);
    let reload = || read_again(path.as_deref(), Some(&tunnel), &trust);
    wait_for_end(&signals, || false, reload)
}

pub(crate) fn run(roles: Roles, args: &[String]) -> Result<(), String> {
    let args = parse(args)?;
    let path = args.config.clone().or_else(purr_conf::find);
    let me = rustix::process::geteuid().as_raw();
    let loaded = load_for(me, path.as_deref())?;
    let daemon = &loaded.daemon;
    let name = node_name(args.name.as_deref(), &loaded.cluster.nodes);
    let keys = Keys::load(daemon)?;
    let run_dir = run_directory(args.run_dir.clone())?;
    // The controller reads them itself; without it the main thread does.
    let signals = signal_waker()?;
    let waker = || Waker::new().map_err(|e| e.to_string());
    let (node_stop, ctl_stop) = (waker()?, waker()?);

    // The node daemon comes first. It moves this process into control groups of its own,
    // which no other process may have been started from before.
    let mut own_node = None;
    let node = if roles == Roles::Controller {
        None
    } else {
        // `srun` is told which node this host is: host names need not say.
        paths::set_local_node(&run_dir, &name)
            .map_err(|e| format!("{}: {e}", run_dir.display()))?;
        let mut options =
            node_options(&args, path.is_some(), daemon, name.clone(), run_dir.clone());
        // Without its node daemon a single machine can run nothing: end both.
        let finished = if roles == Roles::Both {
            // The first job that comes finds the node there.
            let (link, other) = UnixStream::pair().map_err(|e| e.to_string())?;
            (options.link, own_node) = (Some(link), Some(other));
            &ctl_stop
        } else {
            &signals
        };
        let node = spawn_node(options, &node_stop, finished.clone())?;
        if !listening(&node, &paths::node(&run_dir)) {
            return joined(node);
        }
        if let Some(link) = &own_node {
            greeted(&node, link)?;
        }
        Some(node)
    };
    let trust = Trust::of(daemon);
    let ways = keys.map(|keys| tunnels(roles, &keys, &loaded, &name, &run_dir));
    let ways = ways.transpose()?.unwrap_or_default();

    let ran = if let (Roles::Node, Some(node)) = (roles, &node) {
        purr_ctld::sd_notify("READY=1");
        let reload = || read_again(path.as_deref(), ways.gate.as_deref(), &trust);
        wait_for_end(&signals, || node.is_finished(), reload)
    } else {
        let defaults = DaemonConfig::default();
        let state_dir = directory(
            args.state_dir.as_ref(),
            path.is_some().then_some(daemon.state_dir.as_path()),
            &defaults.state_dir,
            "/var/lib/purr",
            user_state(),
        );
        let commands = run_dir.join("bin");
        crate::admin::link(&commands).map_err(|e| format!("{}: {e}", commands.display()))?;
        let (tunnel, port) = ways.controller.unzip();
        let options = purr_ctld::Options {
            run_dir,
            state_dir,
            commands,
            tunnel,
            port,
            node: own_node,
        };
        let load = move || {
            let loaded = load_for(me, path.as_deref())?;
            let mut settings = settings(&loaded);
            let changed = trust.changed(&loaded.daemon);
            settings.notices.extend(changed.map(str::to_owned));
            Ok(settings)
        };
        purr_ctld::run(load, options, ctl_stop, Some(signals)).map_err(|e| e.to_string())
    };
    // The node daemon ends before this process does.
    node_stop.wake();
    ran.and(node.map_or(Ok(()), joined))
}

fn node_options(
    args: &Args,
    configured: bool,
    daemon: &DaemonConfig,
    name: String,
    run_dir: PathBuf,
) -> node::NodeOptions {
    let spool = daemon.spool_dir.to_string_lossy();
    let spool = PathBuf::from(spool.replace("%n", &name).replace("%h", &hostname()));
    node::NodeOptions {
        spool_dir: directory(
            args.spool_dir.as_ref(),
            configured.then_some(spool.as_path()),
            &DaemonConfig::default().spool_dir,
            "/var/spool/purr",
            // What a trial leaves behind is in one place.
            args.state_dir
                .clone()
                .unwrap_or_else(user_state)
                .join("spool"),
        ),
        name,
        controller: paths::controller(&run_dir),
        run_dir,
        link: None,
    }
}

/// Runs the node daemon on a thread of its own, waking `finished` when it returns.
fn spawn_node(
    options: node::NodeOptions,
    stop: &Waker,
    finished: Waker,
) -> Result<JoinHandle<io::Result<()>>, String> {
    let stop = stop.clone();
    std::thread::Builder::new()
        .name("noded".into())
        .spawn(move || {
            let result = node::run(options, stop);
            finished.wake();
            result
        })
        .map_err(|e| e.to_string())
}

/// Waits until the node daemon listens, which it does not say otherwise. False if it ended.
fn listening(node: &JoinHandle<io::Result<()>>, socket: &Path) -> bool {
    while UnixStream::connect(socket).is_err() {
        if node.is_finished() {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

/// Waits until the node daemon has said hello to the controller that is about to start. Before
/// that it takes up the jobs that it had.
fn greeted(node: &JoinHandle<io::Result<()>>, link: &UnixStream) -> Result<(), String> {
    let poller = Poller::new().map_err(|e| e.to_string())?;
    poller.add(link, 0, false).map_err(|e| e.to_string())?;
    let (until, mut ready) = (Instant::now() + GREETING, Vec::new());
    while ready.is_empty() && !node.is_finished() && Instant::now() < until {
        let turn = Some(Duration::from_millis(100));
        poller.wait(turn, &mut ready).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn joined(node: JoinHandle<io::Result<()>>) -> Result<(), String> {
    let result = node
        .join()
        .map_err(|_| "the node daemon failed".to_owned())?;
    result.map_err(|e| format!("node daemon: {e}"))
}

#[cfg(test)]
mod tests;
