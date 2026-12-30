//! The sockets that are listened on, and who is at the other end of a connection.

use std::io;
use std::net::{TcpListener, TcpStream};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::FileTypeExt;
use std::path::PathBuf;
use std::sync::Arc;

use purr_core::spec::Cred;
use purr_net::Endpoint;
use purr_net::tls13::Tls13ServerConfig;
use rustix::net::AddressFamily;

use super::stream::Stream;
use crate::rest::auth::Peer;
use crate::rest::options::Listen;

/// A listening socket.
#[derive(Debug)]
pub(super) enum Listener {
    Unix(purr_net::Listener, PathBuf),
    Tcp(TcpListener),
    Https(TcpListener, Arc<Tls13ServerConfig>),
}

impl AsFd for Listener {
    fn as_fd(&self) -> BorrowedFd<'_> {
        match self {
            Self::Unix(s, _) => s.as_fd(),
            Self::Tcp(s) | Self::Https(s, _) => s.as_fd(),
        }
    }
}

/// Who is at the other end of a Unix socket, as the kernel tells.
fn local(end: Endpoint) -> io::Result<(Stream, Peer)> {
    let cred = end.cred().clone();
    let (stream, ..) = end.into_parts();
    stream.set_nonblocking(false)?;
    Ok((Stream::Unix(stream), Peer::Local(cred)))
}

fn bind_tcp(address: &str, warn_unencrypted: bool) -> io::Result<TcpListener> {
    let listener = match address.strip_prefix(':') {
        Some(port) => TcpListener::bind(format!("[::]:{port}"))
            .or_else(|_| TcpListener::bind(format!("0.0.0.0:{port}")))?,
        None => TcpListener::bind(address)?,
    };
    let ip = listener.local_addr()?.ip();
    if warn_unencrypted && !ip.is_loopback() {
        crate::complain!(
            "slurmrestd",
            "warning: {address} is open to the network and nothing here is encrypted: \
             use https:// with --tls-cert/--tls-key or put a proxy that speaks TLS in front"
        );
    }
    listener.set_nonblocking(true)?;
    Ok(listener)
}

pub(super) fn bind(listen: &Listen, tls: Option<&Arc<Tls13ServerConfig>>) -> io::Result<Listener> {
    match listen {
        Listen::Unix(path) => {
            // A socket left behind is replaced; whatever else the path names stays.
            if std::fs::symlink_metadata(path).is_ok_and(|m| !m.file_type().is_socket()) {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            // Anyone may connect: who is let in is decided request by request, by the
            // kernel's word or a token.
            let listener = purr_net::Listener::bind(path, 0o666)?;
            Ok(Listener::Unix(listener, path.clone()))
        }
        Listen::Tcp(address) => Ok(Listener::Tcp(bind_tcp(address, true)?)),
        Listen::Https(address) => {
            let Some(tls) = tls else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "missing TLS configuration for https:// listener",
                ));
            };
            Ok(Listener::Https(bind_tcp(address, false)?, Arc::clone(tls)))
        }
    }
}

impl Listener {
    /// The next connection that waits, if there is one.
    pub(super) fn accept(&self) -> io::Result<Option<(Stream, Peer)>> {
        match self {
            Self::Unix(listener, _) => listener.accept()?.map(local).transpose(),
            Self::Tcp(listener) => match listener.accept() {
                Ok((s, address)) => {
                    s.set_nonblocking(false)?;
                    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort TCP_NODELAY optimization on accepted socket
                    let _ = s.set_nodelay(true);
                    Ok(Some((Stream::Tcp(s), Peer::Net(address))))
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
                Err(e) => Err(e),
            },
            Self::Https(listener, tls) => match listener.accept() {
                Ok((s, address)) => {
                    s.set_nonblocking(false)?;
                    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort TCP_NODELAY optimization on accepted socket
                    let _ = s.set_nodelay(true);
                    Ok(Some((
                        Stream::PendingTls(s, Arc::clone(tls)),
                        Peer::Net(address),
                    )))
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
                Err(e) => Err(e),
            },
        }
    }
}

/// What comes in on standard input, as inetd and socket activation hand it over.
pub(super) fn standard_input() -> io::Result<(Stream, Peer)> {
    let input = io::stdin().as_fd().try_clone_to_owned()?;
    match rustix::net::getsockname(&input) {
        Ok(name) if name.address_family() == AddressFamily::UNIX => {
            local(Endpoint::new(input.into())?)
        }
        Ok(_) => {
            let stream = TcpStream::from(input);
            let address = stream.peer_addr()?;
            Ok((Stream::Tcp(stream), Peer::Net(address)))
        }
        // No socket: who started us is who asks.
        Err(_) => {
            let groups = rustix::process::getgroups().unwrap_or_default();
            let cred = Cred {
                uid: rustix::process::geteuid().as_raw(),
                gid: rustix::process::getegid().as_raw(),
                groups: groups.iter().map(|g| g.as_raw()).collect(),
            };
            let output = io::stdout().as_fd().try_clone_to_owned()?;
            let stream = Stream::Pipe(input.into(), output.into());
            Ok((stream, Peer::Local(cred)))
        }
    }
}
