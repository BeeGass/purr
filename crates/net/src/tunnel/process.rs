//! The tunnel as a process of its own.
//!
//! The daemon tells it over a socket what to do, and passes the sockets it has opened along.
//! Both are always the same program, so these messages can change between versions.

use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::net::TcpListener;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use purr_core::spec::Cred;
use serde::{Deserialize, Serialize};

use super::{Key, Order, Tunnel};
use crate::conn::{Conn, Listener};

/// An [`Order`] without its descriptor, which travels along.
#[derive(Serialize, Deserialize)]
enum Message {
    /// Comes first.
    Key([u8; 32]),
    Exit(PathBuf, Option<String>),
    Enter(String, Option<[u8; 32]>, Option<String>),
    Gate,
    Nodes(BTreeMap<String, String>),
    Cluster(String),
    Guests(Vec<[u8; 32]>),
    Silence(Duration),
    Adopt(Vec<u8>, Cred, String, String),
}

impl Message {
    fn has_descriptor(&self) -> bool {
        matches!(
            self,
            Self::Exit(..) | Self::Enter(..) | Self::Gate | Self::Adopt(..)
        )
    }
}

pub(super) fn spawn(
    mut program: Command,
    key: &Key,
    ended: impl FnOnce() + Send + 'static,
) -> io::Result<Conn> {
    let (ours, theirs) = UnixStream::pair()?;
    program
        .stdin(OwnedFd::from(theirs))
        .stdout(Stdio::null())
        // What a terminal sends to the daemon is not meant for its connections.
        .process_group(0);
    let mut child = program.spawn()?;
    // The command holds a copy of the other end, which would hide that the process is gone.
    drop(program);
    std::thread::Builder::new()
        .name("tunnel-watch".into())
        .spawn(move || {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=watcher reaps tunnel child before calling ended callback regardless of exit status
            let _ = child.wait();
            ended();
        })?;
    let mut conn = Conn::new(ours);
    introduce(&mut conn, key)?;
    Ok(conn)
}

/// The first message to the process.
pub(super) fn introduce(conn: &mut Conn, key: &Key) -> io::Result<()> {
    conn.send(&Message::Key(key.0))
}

/// Sends an order to the process.
pub(super) fn pass_on(conn: &mut Conn, order: Order) -> io::Result<()> {
    let (message, fd): (Message, Option<OwnedFd>) = match order {
        Order::Exit(listener, target, meant) => {
            (Message::Exit(target, meant), Some(listener.into()))
        }
        Order::Enter(door, host, key, meant) => (
            Message::Enter(host, key.map(|k| k.0), meant),
            Some(door.into()),
        ),
        Order::Gate(door) => (Message::Gate, Some(door.into())),
        Order::Nodes(hosts) => (Message::Nodes(hosts), None),
        Order::Cluster(name) => (Message::Cluster(name), None),
        Order::Guests(keys) => (Message::Guests(keys.iter().map(|k| k.0).collect()), None),
        Order::Silence(limit) => (Message::Silence(limit), None),
        Order::Adopt(stream, received, cred, host, meant) => {
            let message = Message::Adopt(received, cred, host, meant);
            (message, Some(stream.into()))
        }
        // The process retires when we are gone; the others exist only within it.
        Order::Retire | Order::Stop | Order::Connected(..) | Order::Admitted(..) => return Ok(()),
    };
    let fds: Vec<_> = fd.iter().map(AsFd::as_fd).collect();
    conn.send_with(&message, &fds)?;
    // On macOS a descriptor that is closed here while it is on its way can be dead when it
    // arrives, so the process says when it has it.
    #[cfg(target_os = "macos")]
    if !fds.is_empty() {
        conn.recv::<Arrived>()?
            .ok_or(io::ErrorKind::UnexpectedEof)?;
    }
    Ok(())
}

/// Says that a descriptor has arrived.
#[cfg(target_os = "macos")]
#[derive(Serialize, Deserialize)]
struct Arrived;

#[cfg(all(test, target_os = "macos"))]
#[test]
fn closing_the_socket_does_not_acknowledge_a_descriptor() {
    let (ours, theirs) = UnixStream::pair().unwrap();
    let peer = std::thread::spawn(move || {
        let mut conn = Conn::new(theirs);
        assert!(matches!(conn.recv().unwrap(), Some(Message::Gate)));
        assert_eq!(conn.take_fds().len(), 1);
    });
    let dir = tempfile::tempdir().unwrap();
    let gate = Listener::bind(&dir.path().join("gate"), 0o600).unwrap();
    let error = pass_on(&mut Conn::new(ours), Order::Gate(gate)).unwrap_err();
    peer.join().unwrap();
    assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
}

/// The order that a message and its descriptor stand for.
fn unpack(message: Message, fd: Option<OwnedFd>) -> Option<Order> {
    Some(match (message, fd) {
        (Message::Exit(target, meant), Some(fd)) => {
            Order::Exit(TcpListener::from(fd), target, meant)
        }
        (Message::Enter(host, key, meant), Some(fd)) => {
            Order::Enter(Listener::from(fd), host, key.map(Key), meant)
        }
        (Message::Gate, Some(fd)) => Order::Gate(Listener::from(fd)),
        (Message::Nodes(hosts), _) => Order::Nodes(hosts),
        (Message::Cluster(name), _) => Order::Cluster(name),
        (Message::Guests(keys), _) => Order::Guests(keys.into_iter().map(Key).collect()),
        (Message::Silence(limit), _) => Order::Silence(limit),
        (Message::Adopt(received, cred, host, meant), Some(fd)) => {
            Order::Adopt(UnixStream::from(fd), received, cred, host, meant)
        }
        _ => return None,
    })
}

/// The whole life of a tunnel process. `control` is its end of the socket to the daemon.
///
/// # Errors
/// If it cannot start, or gets something that does not come from a daemon.
pub fn serve(control: OwnedFd, log: impl Fn(String) + Send + 'static) -> io::Result<()> {
    let mut conn = Conn::new(UnixStream::from(control));
    let Some(Message::Key(key)) = conn.recv()? else {
        return Err(io::ErrorKind::InvalidData.into());
    };
    let (tunnel, thread) = Tunnel::thread(Key(key), log, super::pair::admit)?;
    // One read can bring several messages and their descriptors, which come in the same order.
    let mut fds = VecDeque::new();
    // An error is as good a sign as an orderly end that the daemon is gone.
    while let Ok(Some(message)) = conn.recv::<Message>() {
        fds.extend(conn.take_fds());
        let fd = if message.has_descriptor() {
            fds.pop_front()
        } else {
            None
        };
        #[cfg(target_os = "macos")]
        if fd.is_some() && conn.send(&Arrived).is_err() {
            break;
        }
        if let Some(order) = unpack(message, fd) {
            tunnel.order(order);
        }
    }
    tunnel.order(Order::Retire);
    thread
        .join()
        .map_err(|_| io::Error::other("the tunnel failed"))
}
