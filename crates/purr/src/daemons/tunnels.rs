//! How the daemons of a host reach those of others: the keys, the ports and doors, and the
//! tunnel processes.

use std::io;
use std::net::TcpListener;
use std::os::fd::AsFd;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use purr_conf::{DaemonConfig, Loaded, PeerCluster};
use purr_net::tunnel::{Key, Tunnel};
use purr_net::{Listener, paths};

use super::{Roles, controller_is_here, load};

/// Retries what fails because an address is still taken: the tunnel process of the daemon
/// before this one lets go of its sockets a moment after that daemon is gone.
fn once_free<T>(mut open: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        match open() {
            Err(e) if e.kind() == io::ErrorKind::AddrInUse && Instant::now() < until => {
                std::thread::sleep(Duration::from_millis(10));
            }
            opened => return opened,
        }
    }
}

fn listen(port: u16) -> Result<TcpListener, String> {
    let any = || TcpListener::bind(("::", port)).or_else(|_| TcpListener::bind(("0.0.0.0", port)));
    once_free(any).map_err(|e| format!("cannot listen on port {port}: {e}"))
}

fn door(path: &Path) -> Result<Listener, String> {
    let mode = if rustix::process::geteuid().is_root() {
        0o666
    } else {
        0o600
    };
    if let Some(dir) = path.parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o755)
            .create(dir)
            .map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    once_free(|| Listener::bind(path, mode)).map_err(|e| format!("{}: {e}", path.display()))
}

/// The keys that a daemon uses.
pub(super) struct Keys {
    /// That of this cluster, or a throwaway one if only other clusters have keys.
    own: Key,
    /// Those shared with other clusters, in the order of the configuration.
    pub(super) peers: Vec<Key>,
}

impl Keys {
    /// Reads them before anything is started that a mistake would leave behind. None if the
    /// daemon talks to no other host.
    pub(super) fn load(daemon: &DaemonConfig) -> Result<Option<Self>, String> {
        let own = match &daemon.key_file {
            Some(file) => Key::load(file),
            None if !daemon.peers.is_empty() => Key::generate(),
            None => return Ok(None),
        };
        let own = own.map_err(|e| format!("cluster key: {e}"))?;
        let of_peer = |peer: &PeerCluster| {
            let name = &peer.name;
            let key = Key::load(&peer.key_file).map_err(|e| format!("cluster {name}: {e}"))?;
            // With that one the other side would be taken for this one, and its users trusted
            // as its own.
            let why = "its KeyFile holds this cluster's key; a peer needs a key of its own";
            (key != own)
                .then_some(key)
                .ok_or_else(|| format!("cluster {name}: {why}"))
        };
        let peers = daemon.peers.iter().map(of_peer).collect::<Result<_, _>>()?;
        Ok(Some(Self { own, peers }))
    }
}

/// Starts a tunnel in a process of its own, so that what it carries survives this daemon.
pub(super) fn tunnel(keys: &Keys, loaded: &Loaded, run_dir: &Path) -> Result<Arc<Tunnel>, String> {
    let failed = |e: io::Error| format!("cannot start the tunnel: {e}");
    let mut program = Command::new(std::env::current_exe().map_err(failed)?);
    // The directory is not needed; it tells in a process list which daemon this belongs to.
    program.arg("tunnel").arg(run_dir);
    let ended = || {
        eprintln!("purr: error: the tunnel process ended");
        std::process::exit(1);
    };
    let tunnel = Arc::new(Tunnel::spawn(program, &keys.own, ended).map_err(failed)?);
    tunnel.silence(purr_ctld::silence(&loaded.cluster));
    // Never dropped: the process is to end after this one, and only an earlier end is news.
    std::mem::forget(Arc::clone(&tunnel));
    Ok(tunnel)
}

/// The tunnel process of a daemon, which tells it what to do over its standard input.
pub(crate) fn carry() -> Result<(), String> {
    let control = io::stdin().as_fd().try_clone_to_owned();
    let control = control.map_err(|e| e.to_string())?;
    let log = |line| eprintln!("purr: tunnel: {line}");
    purr_net::tunnel::serve(control, log).map_err(|e| format!("tunnel: {e}"))
}

/// Opens a way to every other cluster that has a controller.
fn ways_to_peers(
    tunnel: &Tunnel,
    keys: &Keys,
    daemon: &DaemonConfig,
    run_dir: &Path,
) -> Result<(), String> {
    for (peer, key) in daemon.peers.iter().zip(&keys.peers) {
        if let Some(host) = &peer.controller {
            let way = door(&paths::cluster(run_dir, &peer.name))?;
            tunnel.enter_cluster(way, host.clone(), key.clone());
        }
    }
    Ok(())
}

/// The ways out of a host without a controller: to the controller, to the other clusters and
/// to the daemons of the other nodes.
pub(super) fn ways_out(
    tunnel: &Tunnel,
    keys: &Keys,
    loaded: &Loaded,
    run_dir: &Path,
) -> Result<(), String> {
    let daemon = &loaded.daemon;
    ways_to_peers(tunnel, keys, daemon, run_dir)?;
    let address = daemon
        .controller_addr
        .as_ref()
        .unwrap_or(&daemon.controller_host);
    tunnel.enter(
        door(&paths::controller(run_dir))?,
        purr_ctld::address(address, daemon.controller_port),
    );
    open_gate(tunnel, loaded, run_dir)
}

/// Opens the way to the daemons of other nodes. The gate is told where they are before it
/// takes anybody, who would be turned away otherwise.
fn open_gate(tunnel: &Tunnel, loaded: &Loaded, run_dir: &Path) -> Result<(), String> {
    tunnel.nodes(purr_ctld::node_addresses(&loaded.cluster));
    tunnel.gate(door(&paths::gate(run_dir))?);
    Ok(())
}

/// The keys and peers that a daemon's tunnels were set up with. Reading the configuration
/// again does not change them, so whoever changes them has to be told to start it again.
pub(super) struct Trust {
    key_file: Option<PathBuf>,
    peers: Vec<PeerCluster>,
    /// What the key files hold: the cluster's, then each peer's.
    keys: Vec<Option<Key>>,
}

impl Trust {
    pub(super) fn of(daemon: &DaemonConfig) -> Self {
        let peers = daemon.peers.iter().map(|peer| &peer.key_file);
        let files = daemon.key_file.iter().chain(peers);
        Self {
            key_file: daemon.key_file.clone(),
            peers: daemon.peers.clone(),
            keys: files.map(|file| Key::load(file).ok()).collect(),
        }
    }

    /// What to say if `daemon` asks for other keys or peers than these.
    pub(super) fn changed(&self, daemon: &DaemonConfig) -> Option<&'static str> {
        let new = Self::of(daemon);
        let same = self.key_file == new.key_file && self.peers == new.peers;
        (!same || self.keys != new.keys).then_some(
            "the cluster key or the peer clusters have changed, which takes effect when this \
             daemon is started again; running jobs are not touched",
        )
    }
}

/// Reads the configuration again for a daemon without a controller, whose gate, if it has
/// one, is told where the nodes are now.
pub(super) fn read_again(config: Option<&Path>, gate: Option<&Tunnel>, trust: &Trust) {
    match load(config) {
        Ok(loaded) => {
            if let Some(why) = trust.changed(&loaded.daemon) {
                eprintln!("purr: warning: {why}");
            }
            if let Some(tunnel) = gate {
                tunnel.nodes(purr_ctld::node_addresses(&loaded.cluster));
                tunnel.silence(purr_ctld::silence(&loaded.cluster));
            }
        }
        Err(e) => eprintln!("purr: error: the configuration was not changed: {e}"),
    }
}

/// A port on which other hosts reach a daemon, and the tunnel that carries them there.
type Exit = (Arc<Tunnel>, TcpListener);

/// What the controller and the main thread need of the tunnels of a daemon.
#[derive(Default)]
pub(super) struct Ways {
    /// The controller's way in, opened once its socket is there.
    pub(super) controller: Option<Exit>,
    /// The tunnel whose gate has to be told where the nodes are when that changes. The
    /// controller looks after its own.
    pub(super) gate: Option<Arc<Tunnel>>,
}

/// Starts the tunnels of a daemon in a cluster with a key. The controller and the node daemon
/// each have one, with the same key, because only the controller's lets guests in. The node
/// daemon must be listening already.
pub(super) fn tunnels(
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
        let node = nodes.iter().find(|n| n.name == name).ok_or_else(|| {
            format!(
                "node {name} is not in the configuration; a host that only submits jobs runs \
                 `purr login` instead"
            )
        })?;
        let tunnel = tunnel(keys, loaded, run_dir)?;
        if roles == Roles::Node && !controller_is_here(daemon, name, nodes) {
            ways_out(&tunnel, keys, loaded, run_dir)?;
            ways.gate = Some(Arc::clone(&tunnel));
        }
        tunnel.exit(listen(node.port)?, paths::node(run_dir));
    }
    Ok(ways)
}
