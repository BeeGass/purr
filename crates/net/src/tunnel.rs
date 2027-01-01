//! Unix-socket connections that reach across hosts.
//!
//! Every daemon and command only ever talks to a unix socket on its own host. Where the other
//! side is on another host, that socket is one end of a tunnel: it accepts the connection,
//! carries its bytes over TCP to the tunnel of the other host, and connects to the real socket
//! there. So nothing else needs to know about networks or encryption.
//!
//! The TCP leg runs the Noise protocol `NNpsk0`: both sides prove that they hold the same key,
//! and everything after is encrypted, authenticated and protected against replay. The entering
//! side vouches for the user it got the connection from, the way munge does today; the leaving
//! side passes that on to the local socket, see [`crate::Endpoint::cred`].
//!
//! There are two kinds of keys. The hosts of one cluster share the cluster key. Whoever holds it
//! is trusted to name any user by number, so its file must be readable by the daemon only. Two
//! clusters that let each other in share a key of their own. It only admits *guests*: they are
//! known by user name, because numbers may differ between clusters, and never as root.
//!
//! A daemon runs its tunnel as a process of its own ([`Tunnel::spawn`]). The connections in it
//! belong to clients and jobs on both sides, and they go on when the daemon is restarted or
//! dies: the process then accepts nothing new and ends with its last connection.

mod hub;
mod pair;
mod process;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::io::{self, Read};
use std::net::TcpListener;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{Sender, channel};
use std::sync::{Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use purr_core::cluster::ClusterConfig;
use purr_core::spec::Cred;

use crate::conn::{Conn, Listener, Vouch};
use crate::poll::Waker;

pub use process::serve;

/// True if a key file with this mode and owner keeps the key to the daemon: whoever owns it
/// can read it and put another in its place.
const fn private(mode: u32, owner: u32, daemon: u32) -> bool {
    let shared = mode & 0o077 != 0;
    !shared && (owner == daemon || owner == 0)
}

/// A key shared by the hosts of a cluster, or by two clusters.
// Compared only to tell configured keys apart, never to check what arrives: that is the
// handshake's part.
#[derive(Clone, PartialEq, Eq)]
pub struct Key([u8; 32]);

impl std::fmt::Debug for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Key(..)")
    }
}

impl Drop for Key {
    fn drop(&mut self) {
        self.0.fill(0);
        let _ = std::hint::black_box(self.0.as_mut_slice());
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    }
}

impl Key {
    /// Draws a new key.
    pub fn generate() -> io::Result<Self> {
        let mut key = [0; 32];
        purr_sys::os::random(&mut key)?;
        Ok(Self(key))
    }

    /// Reads a key file: 64 hexadecimal digits, readable by its owner only.
    pub fn load(path: &Path) -> io::Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let bad = |why: &str| {
            let text = format!("{}: {why}", path.display());
            io::Error::new(io::ErrorKind::InvalidData, text)
        };
        let named = |e: io::Error| io::Error::new(e.kind(), format!("{}: {e}", path.display()));
        let mut file = std::fs::File::open(path).map_err(named)?;
        let meta = file.metadata()?;
        if !private(meta.mode(), meta.uid(), rustix::process::geteuid().as_raw()) {
            let why = "a key must be the daemon's or root's and readable by its owner only \
                       (mode 0600)";
            return Err(bad(why));
        }
        let mut text = String::new();
        file.read_to_string(&mut text)?;
        let (pairs, rest) = text.trim().as_bytes().as_chunks::<2>();
        let mut key = [0; 32];
        if pairs.len() != key.len() || !rest.is_empty() {
            return Err(bad("expected 64 hexadecimal digits"));
        }
        for (byte, pair) in key.iter_mut().zip(pairs) {
            let digits = std::str::from_utf8(pair).ok();
            let value = digits.and_then(|d| u8::from_str_radix(d, 16).ok());
            *byte = value.ok_or_else(|| bad("expected 64 hexadecimal digits"))?;
        }
        Ok(Self(key))
    }

    /// The contents of a key file.
    pub fn to_hex(&self) -> String {
        use std::fmt::Write;
        self.0.iter().fold(String::new(), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
    }
}

/// Whom a connection is meant for. Both ends mix it into the handshake, so that one which is
/// turned elsewhere on its way, to another node or back to where it came from, gets nowhere.
/// Like the handshake itself these names must stay as they are.
mod to {
    /// The controller, for the hosts of its own cluster.
    pub(super) const CONTROLLER: &str = "controller";

    /// The controller of a cluster, for the users of another one.
    pub(super) fn cluster(name: &str) -> String {
        format!("cluster {name}")
    }

    /// The daemon of a node.
    pub(super) fn node(name: &str) -> String {
        format!("node {name}")
    }
}

/// What a tunnel is told to do.
enum Order {
    /// Carry connections from other hosts to a local socket, those that are meant for whom
    /// it is; none if that cannot be told.
    Exit(TcpListener, PathBuf, Option<String>),
    /// Carry connections to a local socket to another host, with a key of its own if that host
    /// belongs to another cluster, meant for whom the last says.
    Enter(Listener, String, Option<Key>, Option<String>),
    /// Carry connections to a local socket to the node that each one names first.
    Gate(Listener),
    /// Where the nodes are, as `address:port` by name.
    Nodes(BTreeMap<String, String>),
    /// What this cluster is called.
    Cluster(String),
    /// Let holders of these keys in as guests.
    Guests(Vec<Key>),
    /// How long another host may be silent until it is taken to be gone.
    Silence(Duration),
    /// Carry one connection that someone else has accepted, to a host and meant for whom the
    /// last says.
    Adopt(UnixStream, Vec<u8>, Cred, String, String),
    /// Accept nothing more, and end with the last connection.
    Retire,
    /// End now.
    Stop,
    /// A connection attempt is over: whom it is for and what was read from them already,
    /// the host, and the connected TCP socket paired with its precomputed opening handshake.
    Connected(
        u64,
        (pair::Voucher, Vec<u8>),
        String,
        io::Result<pair::PreparedConn>,
    ),
    /// The name of a guest has been looked up.
    Admitted(u64, io::Result<Vouch>),
}

enum Way {
    /// A thread of this process, which ends with the value.
    Thread { orders: Sender<Order>, waker: Waker },
    /// Another process.
    Process(Mutex<Conn>),
}

/// The way to other hosts.
pub struct Tunnel {
    way: Way,
}

impl std::fmt::Debug for Tunnel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self.way {
            Way::Thread { .. } => "Tunnel(thread)",
            Way::Process(_) => "Tunnel(process)",
        })
    }
}

impl Tunnel {
    /// Starts a tunnel in this process. `log` receives one line for everything an administrator
    /// should see.
    pub fn start(key: Key, log: impl Fn(String) + Send + 'static) -> io::Result<Self> {
        Self::thread(key, log, pair::admit).map(|(tunnel, _)| tunnel)
    }

    fn thread(
        key: Key,
        log: impl Fn(String) + Send + 'static,
        admit: hub::Admit,
    ) -> io::Result<(Self, JoinHandle<()>)> {
        let (orders, inbox) = channel();
        let waker = Waker::new()?;
        let mut hub = hub::Hub::new(key, Box::new(log), &waker, &orders, admit)?;
        let thread = std::thread::Builder::new()
            .name("tunnel".into())
            .spawn(move || hub.run(&inbox))?;
        let way = Way::Thread { orders, waker };
        Ok((Self { way }, thread))
    }

    /// Starts a tunnel in a process of its own. `program` must call [`serve`] with its
    /// standard input. `ended` is called should that process end before this one.
    pub fn spawn(
        program: Command,
        key: &Key,
        ended: impl FnOnce() + Send + 'static,
    ) -> io::Result<Self> {
        let way = Way::Process(Mutex::new(process::spawn(program, key, ended)?));
        Ok(Self { way })
    }

    fn order(&self, order: Order) {
        match &self.way {
            Way::Thread { orders, waker } => {
                // The thread ends only after an order to do so.
                let _ = orders.send(order);
                waker.wake();
            }
            Way::Process(conn) => {
                let mut conn = conn.lock().unwrap_or_else(PoisonError::into_inner);
                // If it is gone, whoever started it hears about that.
                let _ = process::pass_on(&mut conn, order);
            }
        }
    }

    /// Carries every connection that other hosts make to `listener` to the socket at `target`,
    /// which is the controller's or, if it is called like one, that of a node daemon. Only a
    /// connection that was meant for this one is carried. A controller lets no guest in before
    /// it has been told its name, see [`Self::cluster`].
    pub fn exit(&self, listener: TcpListener, target: PathBuf) {
        let meant = if target.ends_with("node.sock") {
            let daemon = target.parent().and_then(crate::paths::local_node);
            daemon.map(|name| to::node(&name))
        } else {
            Some(to::CONTROLLER.to_owned())
        };
        self.order(Order::Exit(listener, target, meant));
    }

    /// Carries every connection to `door` to the controller of this cluster on `host`, given as
    /// `address:port`.
    pub fn enter(&self, door: Listener, host: String) {
        let meant = Some(to::CONTROLLER.to_owned());
        self.order(Order::Enter(door, host, None, meant));
    }

    /// Carries every connection to `door` to the controller of another cluster, with which this
    /// one shares `key`. The door is named after that cluster, see [`crate::paths::cluster`].
    pub fn enter_cluster(&self, door: Listener, host: String, key: Key) {
        let path = door.path();
        let name = path.as_deref().and_then(|p| p.file_stem()?.to_str());
        let meant = name.map(to::cluster);
        self.order(Order::Enter(door, host, Some(key), meant));
    }

    /// Carries every connection to `door` to the node daemon of the node that it names in its
    /// first frame, one of those given to [`Self::nodes`].
    pub fn gate(&self, door: Listener) {
        self.order(Order::Gate(door));
    }

    /// Says where the nodes are: `address:port` by name. Replaces what was said before.
    pub fn nodes(&self, hosts: BTreeMap<String, String>) {
        self.order(Order::Nodes(hosts));
    }

    /// Says what this cluster is called. A guest has to have meant it by that name.
    pub fn cluster(&self, name: &str) {
        self.order(Order::Cluster(name.to_owned()));
    }

    /// Lets holders of these keys in as guests, instead of those named before.
    pub fn guests(&self, keys: Vec<Key>) {
        self.order(Order::Guests(keys));
    }

    /// Says for how long another host may be silent until it is taken to be gone. It applies to
    /// connections that are made from now on.
    pub fn silence(&self, limit: Duration) {
        self.order(Order::Silence(limit));
    }

    /// Carries a connection that was accepted elsewhere to the daemon of `node` on `host`.
    /// `received` are the bytes read from it already, `cred` the user it belongs to.
    pub fn adopt(
        &self,
        stream: UnixStream,
        received: Vec<u8>,
        cred: Cred,
        host: String,
        node: &str,
    ) {
        let meant = to::node(node);
        self.order(Order::Adopt(stream, received, cred, host, meant));
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        if matches!(self.way, Way::Thread { .. }) {
            self.order(Order::Stop);
        }
    }
}

/// `host:port`, with the brackets that an IPv6 address needs.
pub fn address(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// Where the nodes of a cluster are, as [`Tunnel::nodes`] wants to be told.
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
