//! The controller and the node daemon: what runs on the hosts of a cluster, which run Linux.

use std::io;
use std::net::TcpListener;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use purr_conf::{DaemonConfig, Loaded};
use purr_core::cluster::{CommitMode, NodeConfig};
use purr_ctld::Settings;
use purr_net::paths;
use purr_net::poll::{Poller, Waker};
use purr_net::tunnel::Tunnel;

use super::ha_boot::{self, HaBootPlan, PromotionOutcome};
use super::tunnels::{
    Keys, Trust, once_free, open_gate, read_again, tunnel, ways_out, ways_to_peers,
};
use super::{
    Args, list_plugins, load_for, parse, run_directory, signal_waker, slurm_user, wait_for_end,
    warn,
};
use purr_node as node;

/// How long the controller of a single machine waits for its node before it starts without it.
const GREETING: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Roles {
    Both,
    Controller,
    Node,
}

/// The host name up to the first dot, which is what `NodeName` is matched against.
pub(crate) fn hostname() -> String {
    let uname = rustix::system::uname();
    let full = uname.nodename().to_string_lossy();
    full.split('.').next().unwrap_or_default().to_owned()
}

/// The cluster of one node that a machine without a configuration file is.
pub(super) fn this_machine() -> Loaded {
    let hardware = node::hardware::detect();
    let gpus = node::hardware::gpus().len() as u32;
    let cores = hardware.sockets.saturating_mul(hardware.cores_per_socket);
    purr_conf::single_node(
        &hostname(),
        cores,
        hardware.threads_per_core,
        hardware.mem_mb,
        gpus,
    )
}

fn settings(loaded: &Loaded, commit_mode: CommitMode) -> Settings {
    let mut notices: Vec<String> = loaded.notices.iter().map(ToString::to_string).collect();
    if loaded.daemon.commit_mode != commit_mode {
        notices.push("warning: CommitMode is fixed at startup and HA requires disk".to_owned());
    }
    let tokens = loaded.daemon.jwt.as_ref().and_then(|jwt| {
        let usual = || loaded.daemon.state_dir.join("jwt_hs256.key");
        let key_file = jwt.key_file.clone().unwrap_or_else(usual);
        // A site that had only `jwks` here was served without tokens so far, and is not to be
        // kept from starting.
        if jwt.key_file.is_none() && matches!(key_file.try_exists(), Ok(false)) {
            notices.push(format!(
                "warning: AuthAltTypes=auth/jwt is set, but there is no jwt_key and no {}: \
                 tokens are not used until there is one",
                key_file.display()
            ));
            return None;
        }
        Some(purr_ctld::TokenSettings {
            key_file,
            only_operators_mint: jwt.only_operators_mint,
            max_lifespan: jwt.max_lifespan,
        })
    });
    Settings {
        cluster: loaded.cluster.clone(),
        source: loaded.source.clone(),
        log_file: loaded.daemon.ctld_log.clone(),
        slurm_user: slurm_user(&loaded.daemon),
        notices,
        keep_history: loaded
            .cluster
            .params
            .keep_history
            .map(|kept| Duration::from_millis(kept.0.unsigned_abs())),
        commit_mode,
        tokens,
        federation_key: loaded.daemon.federation_key.clone(),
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

/// Returns `true` when the explicitly configured node declares no GPU or shard GRES
/// and no managed hardware profiles, so `noded` can skip spawning `purr meter --describe`.
fn configured_node_has_no_gpus(loaded: &Loaded, name: &str) -> bool {
    if !loaded.cluster.params.node.hardware.is_empty() {
        return false;
    }
    let Some(node_cfg) = loaded.cluster.nodes.iter().find(|n| n.name == name) else {
        return false;
    };
    let has_device_gpu = node_cfg.devices.iter().any(|d| {
        d.kind.eq_ignore_ascii_case("gpu")
            || d.kind.eq_ignore_ascii_case("shard")
            || d.shared_as
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case("gpu") || s.eq_ignore_ascii_case("shard"))
    });
    let has_count_gpu = node_cfg
        .counts
        .iter()
        .any(|c| c.kind.eq_ignore_ascii_case("gpu") || c.kind.eq_ignore_ascii_case("shard"));
    !has_device_gpu && !has_count_gpu
}

fn find_node_config<'a>(nodes: &'a [NodeConfig], name: &str) -> Result<&'a NodeConfig, String> {
    nodes.iter().find(|n| n.name == name).ok_or_else(|| {
        format!(
            "node {name} is not in the configuration; a host that only submits jobs runs \
             `purr login` instead"
        )
    })
}

pub(crate) fn run(roles: Roles, args: &[String]) -> Result<(), String> {
    let args = parse(args)?;
    let path = args.config.clone().or_else(purr_conf::find);
    if let Some(path) = path.as_deref().filter(|p| purr_conf::stands_alone(p)) {
        let path = path.display();
        return Err(format!(
            "{path} names other clusters and describes none of its own: a host like this runs \
             `purr login`"
        ));
    }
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
    let mut ready_tx = None;
    let mut early_node_tunnel: Option<(Arc<Tunnel>, &NodeConfig)> = None;
    let node = if roles == Roles::Controller {
        None
    } else {
        // `srun` is told which node this host is: host names need not say.
        paths::set_local_node(&run_dir, &name)
            .map_err(|e| format!("{}: {e}", run_dir.display()))?;
        let mut options =
            node_options(&args, path.is_some(), daemon, name.clone(), run_dir.clone());
        if path.is_some() && configured_node_has_no_gpus(&loaded, &name) {
            node::hardware::set_no_gpu_probe(&options.spool_dir);
        }
        // Wait to register with the controller until the node's tunnel exit
        // port is bound, so clients notified of registration never hit EOF.
        let node_cfg = if roles == Roles::Node && keys.is_some() {
            let node_cfg = find_node_config(&loaded.cluster.nodes, &name)?;
            let (tx, rx) = std::sync::mpsc::channel();
            options.ready = Some(rx);
            ready_tx = Some(tx);
            Some(node_cfg)
        } else {
            None
        };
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
        // Overlap `purr tunnel` subprocess startup with `noded` initialization.
        if let (Some(keys), Some(node_cfg)) = (keys.as_ref(), node_cfg) {
            early_node_tunnel = Some((tunnel(keys, &loaded, &run_dir)?, node_cfg));
        }
        if !listening(&node, &paths::node(&run_dir)) {
            return joined(node);
        }
        if let Some(link) = &own_node {
            greeted(&node, link)?;
        }
        Some(node)
    };
    let trust = Trust::of(daemon);
    let mut ways = if let Some((tun, node_cfg)) = early_node_tunnel {
        Ways {
            controller: None,
            gate: finish_node_tunnel(tun, node_cfg, keys.as_ref(), &loaded, &name, &run_dir)?,
        }
    } else if roles == Roles::Controller {
        Ways::default()
    } else {
        keys.as_ref()
            .map(|keys| tunnels(roles, keys, &loaded, &name, &run_dir))
            .transpose()?
            .unwrap_or_default()
    };
    if let Some(ready_tx) = ready_tx {
        ready_tx
            .send(())
            .map_err(|_| "node daemon stopped before its tunnel started".to_owned())?;
    }

    let ran = if let (Roles::Node, Some(node)) = (roles, &node) {
        warn(list_plugins(&run_dir, &loaded));
        drop(loaded);
        drop(args);
        purr_sys::os::sd_notify("READY=1");
        purr_sys::os::release_cold_startup_pages();
        let reload = || {
            read_again(path.as_deref(), ways.gate.as_deref(), &trust);
            if let Ok(loaded) = load_for(me, path.as_deref()) {
                warn(list_plugins(&run_dir, &loaded));
            }
        };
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
        let ha_plan = ha_boot::prepare(path.as_deref(), &loaded, &name, &run_dir, &state_dir)?;
        let commit_mode = ha_plan.commit_mode(loaded.daemon.commit_mode);
        let ha_bridge = match ha_plan {
            HaBootPlan::Disabled => None,
            HaBootPlan::Active(bridge) => bridge,
            HaBootPlan::Standby(standby) => {
                match ha_boot::wait_for_promotion(standby, &signals, node.as_ref())? {
                    PromotionOutcome::Shutdown => {
                        node_stop.wake();
                        return node.map_or(Ok(()), joined);
                    }
                    PromotionOutcome::Promoted(bridge) => bridge,
                }
            }
        };
        if roles == Roles::Controller {
            ways = keys
                .as_ref()
                .map(|keys| tunnels(roles, keys, &loaded, &name, &run_dir))
                .transpose()?
                .unwrap_or_default();
        }
        drop(loaded);
        drop(args);
        let commands = run_dir.join("bin");
        crate::admin::link(&commands).map_err(|e| format!("{}: {e}", commands.display()))?;
        let (tunnel, port) = ways.controller.unzip();
        let listed_in = run_dir.clone();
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
            let mut settings = settings(&loaded, commit_mode);
            let changed = trust.changed(&loaded.daemon);
            settings.notices.extend(changed.map(str::to_owned));
            settings
                .notices
                .extend(list_plugins(&listed_in, &loaded).err());
            Ok(settings)
        };
        let ran = purr_ctld::run(load, options, ctl_stop, Some(signals)).map_err(|e| e.to_string());
        if let Some(bridge) = ha_bridge {
            bridge.stop();
        }
        ran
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
        ready: None,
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
        .stack_size(384 << 10)
        .spawn(move || {
            let result = node::run(options, stop);
            finished.wake();
            result
        })
        .map_err(|e| e.to_string())
}

/// Waits until the node daemon listens, which it does not say otherwise. False if it ended.
fn listening(node: &JoinHandle<io::Result<()>>, socket: &Path) -> bool {
    let mut wait = Duration::from_micros(200);
    let max_wait = Duration::from_millis(2);
    while UnixStream::connect(socket).is_err() {
        if node.is_finished() {
            return false;
        }
        std::thread::sleep(wait);
        wait = (wait * 2).min(max_wait);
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

fn listen(port: u16) -> Result<TcpListener, String> {
    let any = || TcpListener::bind(("::", port)).or_else(|_| TcpListener::bind(("0.0.0.0", port)));
    once_free(any).map_err(|e| format!("cannot listen on port {port}: {e}"))
}

/// A port on which other hosts reach a daemon, and the tunnel that carries them there.
type Exit = (Arc<Tunnel>, TcpListener);

/// What the controller and the main thread need of the tunnels of a daemon.
#[derive(Default)]
struct Ways {
    /// The controller's way in, opened once its socket is there.
    controller: Option<Exit>,
    /// The tunnel whose gate has to be told where the nodes are when that changes. The
    /// controller looks after its own.
    gate: Option<Arc<Tunnel>>,
}

fn finish_node_tunnel(
    tun: Arc<Tunnel>,
    node_cfg: &NodeConfig,
    wire_gate: Option<&Keys>,
    loaded: &Loaded,
    name: &str,
    run_dir: &Path,
) -> Result<Option<Arc<Tunnel>>, String> {
    let mut gate = None;
    if let Some(keys) = wire_gate
        && !controller_is_here(&loaded.daemon, name, &loaded.cluster.nodes)
    {
        ways_out(&tun, keys, loaded, run_dir)?;
        gate = Some(Arc::clone(&tun));
    }
    tun.exit(listen(node_cfg.port)?, paths::node(run_dir));
    Ok(gate)
}

/// Starts the tunnels of a daemon in a cluster with a key. The controller and the node daemon
/// each have one, with the same key, because only the controller's lets guests in. The node
/// daemon must be listening already.
fn tunnels(
    roles: Roles,
    keys: &Keys,
    loaded: &Loaded,
    name: &str,
    run_dir: &Path,
) -> Result<Ways, String> {
    let (daemon, nodes) = (&loaded.daemon, &loaded.cluster.nodes);
    let mut ways = Ways::default();
    if roles != Roles::Node {
        let tunnel = tunnel(keys, loaded, run_dir)?;
        ways_to_peers(&tunnel, keys, daemon, run_dir)?;
        // Whoever has one of their keys comes in as a guest.
        tunnel.guests(keys.peers.clone());
        open_gate(&tunnel, loaded, run_dir)?;
        ways.controller = Some((tunnel, listen(daemon.controller_port)?));
    }
    if roles != Roles::Controller {
        let node = find_node_config(nodes, name)?;
        let tun = tunnel(keys, loaded, run_dir)?;
        let wire_gate = (roles == Roles::Node).then_some(keys);
        ways.gate = finish_node_tunnel(tun, node, wire_gate, loaded, name, run_dir)?;
    }
    Ok(ways)
}
