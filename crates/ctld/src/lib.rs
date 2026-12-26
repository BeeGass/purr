//! The controller process: one thread that owns the state machine and feeds it from sockets,
//! the store that makes its decisions durable, threads that answer large questions from
//! snapshots, and the controller's hooks.
//!
//! Nothing that the state machine asks for is done before the events that justify it are on
//! disk. Events and effects of a batch are queued together; the effects are carried out in
//! order once the store says that the commit is durable.

use std::collections::BTreeMap;
use std::io;
use std::net::TcpListener;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use purr_core::cluster::ClusterConfig;
use purr_net::poll::Waker;
use purr_net::tunnel::Tunnel;

mod absent;
mod admit;
mod feed;
mod hooks;
mod log;
mod query;
mod quota;
mod reader;
mod requests;
mod server;
mod shares;
mod sight;

/// What the controller takes from the configuration files.
#[derive(Clone, Debug, Default)]
pub struct Settings {
    /// The cluster.
    pub cluster: ClusterConfig,
    /// `SlurmctldLogFile`; standard error if absent.
    pub log_file: Option<PathBuf>,
    /// Ids of `SlurmUser`, who has an operator's rights and runs the hooks of a root
    /// controller.
    pub slurm_user: Option<(u32, u32)>,
    /// Things the administrator should be told about.
    pub notices: Vec<String>,
    /// `KeepHistory`: for how long the records of finished jobs are kept, for ever if absent.
    pub keep_history: Option<Duration>,
}

/// Where the controller lives and what it reaches other hosts with.
#[derive(Debug)]
pub struct Options {
    /// Directory of the controller's socket.
    pub run_dir: PathBuf,
    /// Directory of the store.
    pub state_dir: PathBuf,
    /// Directory with links to the commands, put first in the `PATH` of hooks.
    pub commands: PathBuf,
    /// Carries clients on to the daemons of other hosts; without it that is refused. The
    /// controller's doors must have been opened on it; it is told where the nodes are.
    pub tunnel: Option<Arc<Tunnel>>,
    /// Where other hosts connect. The tunnel carries them to the controller's socket from the
    /// moment that socket is there.
    pub port: Option<TcpListener>,
    /// The connection of a node daemon in the same process, which is heard before anybody else.
    pub node: Option<UnixStream>,
}

/// `host:port`, with the brackets that an IPv6 address needs.
pub fn address(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// Where the nodes are, as the gate of a tunnel wants to be told.
pub fn node_addresses(cluster: &ClusterConfig) -> BTreeMap<String, String> {
    let nodes = cluster.nodes.iter();
    nodes
        .map(|n| (n.name.clone(), address(&n.addr, n.port)))
        .collect()
}

/// How long another host may say nothing until it is taken to be gone. `SlurmdTimeout` begins
/// after that for a node that was cut off, so it is small beside that, but not less than a
/// network may need to recover.
pub fn silence(cluster: &ClusterConfig) -> Duration {
    let part = u64::try_from(cluster.params.node_timeout.0).unwrap_or(0) / 6;
    Duration::from_millis(part).clamp(Duration::from_secs(5), Duration::from_secs(50))
}

/// Runs the controller until `stop` is woken, or a client with the right asks it to stop.
///
/// `load` reads the configuration, at the start and again for every reconfiguration. A
/// process that wants `SIGHUP`, `SIGUSR2`, `SIGTERM` and `SIGINT` handled here watches them
/// with [`purr_sys::signal::watch`] and passes the waker it gave that as `signals`.
///
/// # Errors
/// If the controller cannot start: the configuration cannot be read, the store cannot be
/// opened, or the socket cannot be created.
pub fn run(
    load: impl FnMut() -> Result<Settings, String> + 'static,
    options: Options,
    stop: Waker,
    signals: Option<Waker>,
) -> io::Result<()> {
    server::Server::new(Box::new(load), options, stop, signals)?.run()
}

/// Tells systemd how the process is doing, if it asked to be told: `READY=1`, `STOPPING=1`.
pub fn sd_notify(state: &str) {
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::{SocketAddr, UnixDatagram};
    let Some(path) = std::env::var_os("NOTIFY_SOCKET") else {
        return;
    };
    let send = || {
        let address = match path.as_encoded_bytes().strip_prefix(b"@") {
            Some(name) => SocketAddr::from_abstract_name(name)?,
            None => SocketAddr::from_pathname(&path)?,
        };
        UnixDatagram::unbound()?.send_to_addr(state.as_bytes(), &address)
    };
    // There is no one to tell if this fails.
    let _ = send();
}
