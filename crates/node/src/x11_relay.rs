//! Isolated per-job node X11 relay socket (`0700` directory, `0600` socket and `Xauthority`).
//!
//! Only the freshly minted per-job proxy cookie is written into the job's `Xauthority` file.
//! Every connecting Unix client must pass `SO_PEERCRED` UID verification against the job owner
//! and present the exact proxy cookie in its initial X11 connection setup frame (compared in
//! constant time). Valid setup packets have their 16-byte cookie rewritten in memory to the real
//! upstream cookie before forwarding to the upstream tunnel channel.

use std::fmt;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use purr_net::poll::Waker;
use rustix::event::{PollFd, PollFlags, Timespec, poll};

/// Xauthority family for local Unix connections (`FamilyLocal`).
const FAMILY_LOCAL: u16 = 256;
/// Required authorization protocol name.
const MIT_MAGIC_COOKIE_1: &[u8] = b"MIT-MAGIC-COOKIE-1";
/// Cookie byte length for `MIT-MAGIC-COOKIE-1`.
pub const X11_COOKIE_LEN: usize = 16;
/// Maximum allowed length for the X11 setup auth protocol name.
const MAX_AUTH_NAME_LEN: usize = 256;
/// Maximum allowed length for the X11 setup auth protocol data.
const MAX_AUTH_DATA_LEN: usize = 256;
/// Maximum wire size of a `SetupFailed` reply (`8` header + `255` reason + up to `3` pad bytes).
const MAX_SETUP_FRAME_BYTES: usize = 268;
/// Maximum concurrent active relay connections per job.
const MAX_ACTIVE_CONNS: usize = 64;
/// Maximum Unix socket path length accepted conservatively across Linux and macOS.
const MAX_UNIX_SOCKET_PATH_LEN: usize = 104;
/// Poll/splice timeout used so shutdown wakes cleanly without hanging.
const IO_POLL_TIMEOUT: Duration = Duration::from_millis(100);
/// Accept loop fallback wait interval.
const ACCEPT_POLL_TIMEOUT: Duration = Duration::from_millis(250);

/// A 16-byte `MIT-MAGIC-COOKIE-1` secret, redacted in `Debug` and zeroized on drop.
#[derive(Clone, PartialEq, Eq)]
pub struct RelayCookie([u8; X11_COOKIE_LEN]);

impl RelayCookie {
    /// Wraps raw 16-byte cookie material.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; X11_COOKIE_LEN]) -> Self {
        Self(bytes)
    }

    /// Returns the raw 16-byte slice.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; X11_COOKIE_LEN] {
        &self.0
    }

    /// Compares against `other` in constant time.
    #[must_use]
    pub fn ct_eq(&self, other: &[u8; X11_COOKIE_LEN]) -> bool {
        let mut diff = 0_u8;
        for (a, b) in self.0.iter().zip(other.iter()) {
            diff |= a ^ b;
        }
        std::hint::black_box(diff) == 0
    }
}

impl fmt::Debug for RelayCookie {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RelayCookie([REDACTED])")
    }
}

impl Drop for RelayCookie {
    fn drop(&mut self) {
        wipe_bytes(&mut self.0);
    }
}

/// Upstream tunnel endpoint receiving authenticated, cookie-rewritten X11 traffic.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpstreamTarget {
    /// Local Unix socket path representing the upstream X11 server or forwarded tunnel.
    Unix(PathBuf),
    /// Loopback/tunnel TCP socket address.
    Tcp(SocketAddr),
}

/// Configuration for starting one per-job [`X11Relay`].
// EXHAUSTIVE-CLOSED-DOMAIN: node X11 relay configuration
pub struct X11RelayConfig {
    /// Base run directory under which `x11-job-<job_id>` is created.
    pub run_dir: PathBuf,
    /// Numeric job identifier owning this relay.
    pub job_id: u32,
    /// UID permitted to connect to the Unix domain socket via `SO_PEERCRED`.
    pub owner_uid: u32,
    /// Local display number (`X<display>`).
    pub display: u16,
    /// Hostname recorded in the job's `0600` `Xauthority` entry.
    pub hostname: String,
    /// Proxy cookie written to the job's `Xauthority` and required from connecting clients.
    pub proxy_cookie: RelayCookie,
    /// Real upstream cookie substituted in memory during the initial X11 setup frame.
    pub upstream_cookie: RelayCookie,
    /// Upstream channel destination.
    pub upstream: UpstreamTarget,
    /// Read/write timeout enforced during initial client setup authentication.
    pub auth_timeout: Duration,
}

impl fmt::Debug for X11RelayConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("X11RelayConfig")
            .field("run_dir", &self.run_dir)
            .field("job_id", &self.job_id)
            .field("owner_uid", &self.owner_uid)
            .field("display", &self.display)
            .field("hostname", &self.hostname)
            .field("proxy_cookie", &"[REDACTED]")
            .field("upstream_cookie", &"[REDACTED]")
            .field("upstream", &self.upstream)
            .field("auth_timeout", &self.auth_timeout)
            .finish()
    }
}

/// Errors produced while starting, running, authenticating, or tearing down an [`X11Relay`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum X11RelayError {
    /// Underlying filesystem or socket I/O error.
    Io(String),
    /// The socket path exceeded the conservative Unix domain socket limit.
    SocketPathTooLong(PathBuf),
    /// The per-job relay directory already existed (refusing to reuse untrusted state).
    DirectoryExists(PathBuf),
    /// Connecting peer UID did not match the job owner UID.
    UnauthorizedPeer {
        /// Expected job owner UID.
        expected_uid: u32,
        /// Actual UID reported by `SO_PEERCRED`.
        actual_uid: u32,
    },
    /// Initial X11 connection setup packet was malformed or unsupported.
    InvalidSetup(String),
    /// Client presented a wrong cookie or unsupported auth protocol.
    AuthFailed,
    /// Platform lacks safe peer credential verification (`SO_PEERCRED`).
    UnsupportedPlatform,
}

impl fmt::Display for X11RelayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(reason) => write!(f, "X11 relay I/O error: {reason}"),
            Self::SocketPathTooLong(path) => {
                write!(f, "X11 relay socket path too long: {}", path.display())
            }
            Self::DirectoryExists(path) => {
                write!(f, "X11 relay directory already exists: {}", path.display())
            }
            Self::UnauthorizedPeer {
                expected_uid,
                actual_uid,
            } => write!(
                f,
                "rejected X11 client uid {actual_uid} (expected job owner uid {expected_uid})"
            ),
            Self::InvalidSetup(reason) => write!(f, "invalid X11 setup packet: {reason}"),
            Self::AuthFailed => f.write_str("X11 MIT-MAGIC-COOKIE-1 authentication failed"),
            Self::UnsupportedPlatform => {
                f.write_str("SO_PEERCRED peer UID verification is unsupported on this platform")
            }
        }
    }
}

impl std::error::Error for X11RelayError {}

/// Shared counters updated by the relay worker threads.
struct RelayCounters {
    accepted: AtomicU64,
    rejected_peers: AtomicU64,
    rejected_auth: AtomicU64,
}

/// Active per-job node X11 relay bound under `<run_dir>/x11-job-<job_id>/X<display>`.
pub struct X11Relay {
    job_dir: PathBuf,
    socket_path: PathBuf,
    xauth_path: PathBuf,
    display: u16,
    shutdown: Arc<AtomicBool>,
    waker: Waker,
    counters: Arc<RelayCounters>,
    accept_thread: Option<JoinHandle<()>>,
    torn_down: bool,
}

impl fmt::Debug for X11Relay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("X11Relay")
            .field("job_dir", &self.job_dir)
            .field("socket_path", &self.socket_path)
            .field("xauth_path", &self.xauth_path)
            .field("display", &self.display)
            .field("torn_down", &self.torn_down)
            .finish_non_exhaustive()
    }
}

impl X11Relay {
    /// Creates the `0700` per-job directory, writes a `0600` `Xauthority` containing only
    /// `config.proxy_cookie`, binds `X<display>`, and starts the accept loop.
    ///
    /// # Errors
    /// Returns [`X11RelayError`] if directory creation refuses an existing path, the socket path
    /// is too long, binding or permissions fail, or spawning the relay thread fails.
    pub fn start(config: X11RelayConfig) -> Result<Self, X11RelayError> {
        let job_dir = config.run_dir.join(format!("x11-job-{}", config.job_id));
        let socket_path = job_dir.join(format!("X{}", config.display));
        let xauth_path = job_dir.join("Xauthority");

        if socket_path.as_os_str().as_encoded_bytes().len() >= MAX_UNIX_SOCKET_PATH_LEN {
            return Err(X11RelayError::SocketPathTooLong(socket_path));
        }

        match DirBuilder::new().mode(0o700).create(&job_dir) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                return Err(X11RelayError::DirectoryExists(job_dir));
            }
            Err(err) => return Err(X11RelayError::Io(err.to_string())),
        }

        if let Err(err) = fs::set_permissions(&job_dir, fs::Permissions::from_mode(0o700)) {
            discard_cleanup(&job_dir, &socket_path, &xauth_path);
            return Err(X11RelayError::Io(err.to_string()));
        }

        if let Err(err) = write_proxy_xauthority(
            &xauth_path,
            &config.hostname,
            config.display,
            &config.proxy_cookie,
        ) {
            discard_cleanup(&job_dir, &socket_path, &xauth_path);
            return Err(err);
        }

        let listener = match UnixListener::bind(&socket_path) {
            Ok(listener) => listener,
            Err(err) => {
                discard_cleanup(&job_dir, &socket_path, &xauth_path);
                return Err(X11RelayError::Io(err.to_string()));
            }
        };
        if let Err(err) = fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600))
            .and_then(|()| listener.set_nonblocking(true))
        {
            drop(listener);
            discard_cleanup(&job_dir, &socket_path, &xauth_path);
            return Err(X11RelayError::Io(err.to_string()));
        }

        let waker = match Waker::new() {
            Ok(waker) => waker,
            Err(err) => {
                drop(listener);
                discard_cleanup(&job_dir, &socket_path, &xauth_path);
                return Err(X11RelayError::Io(err.to_string()));
            }
        };
        let worker_waker = waker.clone();
        let shutdown = Arc::new(AtomicBool::new(false));
        let worker_shutdown = Arc::clone(&shutdown);
        let counters = Arc::new(RelayCounters {
            accepted: AtomicU64::new(0),
            rejected_peers: AtomicU64::new(0),
            rejected_auth: AtomicU64::new(0),
        });
        let worker_counters = Arc::clone(&counters);

        let X11RelayConfig {
            job_id,
            owner_uid,
            display,
            proxy_cookie,
            upstream_cookie,
            upstream,
            auth_timeout,
            ..
        } = config;

        let accept_thread = match thread::Builder::new()
            .name(format!("x11-relay-{job_id}"))
            .spawn(move || {
                accept_loop(
                    listener,
                    worker_waker,
                    worker_shutdown,
                    worker_counters,
                    owner_uid,
                    proxy_cookie,
                    upstream_cookie,
                    upstream,
                    auth_timeout,
                );
            }) {
            Ok(handle) => handle,
            Err(err) => {
                discard_cleanup(&job_dir, &socket_path, &xauth_path);
                return Err(X11RelayError::Io(err.to_string()));
            }
        };

        Ok(Self {
            job_dir,
            socket_path,
            xauth_path,
            display,
            shutdown,
            waker,
            counters,
            accept_thread: Some(accept_thread),
            torn_down: false,
        })
    }

    /// Path to the isolated `0700` per-job directory.
    #[must_use]
    pub fn job_dir(&self) -> &Path {
        &self.job_dir
    }

    /// Path to the per-job `X<display>` Unix domain socket.
    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Path to the per-job `0600` `Xauthority` file holding only the proxy cookie.
    #[must_use]
    pub fn xauthority_path(&self) -> &Path {
        &self.xauth_path
    }

    /// Local display number (`:D`).
    #[must_use]
    pub const fn display(&self) -> u16 {
        self.display
    }

    /// Number of client connections that passed UID and proxy-cookie verification.
    #[must_use]
    pub fn accepted_connections(&self) -> u64 {
        self.counters.accepted.load(Ordering::Relaxed)
    }

    /// Number of client connections rejected due to `SO_PEERCRED` UID mismatch.
    #[must_use]
    pub fn rejected_peers(&self) -> u64 {
        self.counters.rejected_peers.load(Ordering::Relaxed)
    }

    /// Number of client connections rejected due to malformed setup or wrong proxy cookie.
    #[must_use]
    pub fn rejected_auth(&self) -> u64 {
        self.counters.rejected_auth.load(Ordering::Relaxed)
    }

    /// Deterministically stops the relay, joins active handlers, unlinks the Unix socket, scrubs
    /// and removes the `Xauthority` file, and removes the `0700` per-job directory.
    ///
    /// # Errors
    /// Returns the first cleanup [`X11RelayError::Io`] encountered, if any, while still
    /// completing remaining cleanup steps.
    pub fn teardown(mut self) -> Result<(), X11RelayError> {
        self.cleanup()
    }

    fn cleanup(&mut self) -> Result<(), X11RelayError> {
        if self.torn_down {
            return Ok(());
        }
        self.torn_down = true;
        self.shutdown.store(true, Ordering::Release);
        self.waker.wake();
        if let Some(handle) = self.accept_thread.take()
            && handle.join().is_err()
        {
            let fallback = cleanup_paths(&self.job_dir, &self.socket_path, &self.xauth_path);
            return fallback
                .and_then(|()| Err(X11RelayError::Io("relay thread panicked".to_owned())));
        }
        cleanup_paths(&self.job_dir, &self.socket_path, &self.xauth_path)
    }
}

impl Drop for X11Relay {
    fn drop(&mut self) {
        if self.cleanup().is_err() {
            // Best-effort cleanup during Drop cannot propagate errors.
        }
    }
}

struct WipeGuard(Vec<u8>);

impl Drop for WipeGuard {
    fn drop(&mut self) {
        wipe_bytes(&mut self.0);
    }
}

fn wipe_bytes(bytes: &mut [u8]) {
    for byte in bytes.iter_mut() {
        *byte = 0;
    }
    std::hint::black_box(bytes);
}

fn write_proxy_xauthority(
    path: &Path,
    hostname: &str,
    display: u16,
    proxy_cookie: &RelayCookie,
) -> Result<(), X11RelayError> {
    let number = display.to_string();
    let host_bytes = hostname.as_bytes();
    let num_bytes = number.as_bytes();
    let host_len = u16::try_from(host_bytes.len())
        .map_err(|_| X11RelayError::Io("hostname too long for Xauthority".to_owned()))?;
    let num_len = u16::try_from(num_bytes.len())
        .map_err(|_| X11RelayError::Io("display number too long for Xauthority".to_owned()))?;
    let name_len = u16::try_from(MIT_MAGIC_COOKIE_1.len())
        .map_err(|_| X11RelayError::Io("auth name too long".to_owned()))?;
    let data_len = u16::try_from(X11_COOKIE_LEN)
        .map_err(|_| X11RelayError::Io("cookie length overflow".to_owned()))?;

    let mut encoded = WipeGuard(Vec::with_capacity(
        10 + host_bytes.len() + num_bytes.len() + MIT_MAGIC_COOKIE_1.len() + X11_COOKIE_LEN,
    ));
    encoded.0.extend_from_slice(&FAMILY_LOCAL.to_be_bytes());
    encoded.0.extend_from_slice(&host_len.to_be_bytes());
    encoded.0.extend_from_slice(host_bytes);
    encoded.0.extend_from_slice(&num_len.to_be_bytes());
    encoded.0.extend_from_slice(num_bytes);
    encoded.0.extend_from_slice(&name_len.to_be_bytes());
    encoded.0.extend_from_slice(MIT_MAGIC_COOKIE_1);
    encoded.0.extend_from_slice(&data_len.to_be_bytes());
    encoded.0.extend_from_slice(proxy_cookie.as_bytes());

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|err| X11RelayError::Io(err.to_string()))?;
    file.write_all(&encoded.0)
        .and_then(|()| file.sync_all())
        .and_then(|()| fs::set_permissions(path, fs::Permissions::from_mode(0o600)))
        .map_err(|err| X11RelayError::Io(err.to_string()))
}

fn scrub_and_remove_file(path: &Path) -> Result<(), X11RelayError> {
    match OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
    {
        Ok(mut file) => {
            let len = file
                .metadata()
                .map_err(|err| X11RelayError::Io(err.to_string()))?
                .len();
            let zeros = [0_u8; 4096];
            let mut remaining = len;
            while remaining > 0 {
                let chunk = remaining.min(zeros.len() as u64) as usize;
                file.write_all(&zeros[..chunk])
                    .map_err(|err| X11RelayError::Io(err.to_string()))?;
                remaining -= chunk as u64;
            }
            file.sync_all()
                .map_err(|err| X11RelayError::Io(err.to_string()))?;
            drop(file);
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(X11RelayError::Io(err.to_string())),
    }
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(X11RelayError::Io(err.to_string())),
    }
}

fn cleanup_paths(
    job_dir: &Path,
    socket_path: &Path,
    xauth_path: &Path,
) -> Result<(), X11RelayError> {
    let mut first_err: Option<X11RelayError> = None;
    if let Err(err) = fs::remove_file(socket_path)
        && err.kind() != io::ErrorKind::NotFound
    {
        first_err = Some(X11RelayError::Io(err.to_string()));
    }
    if let Err(err) = scrub_and_remove_file(xauth_path)
        && first_err.is_none()
    {
        first_err = Some(err);
    }
    if let Err(err) = fs::remove_dir(job_dir)
        && err.kind() != io::ErrorKind::NotFound
        && first_err.is_none()
    {
        first_err = Some(X11RelayError::Io(err.to_string()));
    }
    first_err.map_or(Ok(()), Err)
}

fn discard_cleanup(job_dir: &Path, socket_path: &Path, xauth_path: &Path) {
    if cleanup_paths(job_dir, socket_path, xauth_path).is_err() {
        // Original start error is more specific and returned to caller.
    }
}

#[cfg(target_os = "linux")]
fn verify_peer_uid(stream: &UnixStream, expected_uid: u32) -> Result<(), X11RelayError> {
    let cred = rustix::net::sockopt::socket_peercred(stream)
        .map_err(|err| X11RelayError::Io(err.to_string()))?;
    let actual_uid = cred.uid.as_raw();
    if actual_uid != expected_uid {
        return Err(X11RelayError::UnauthorizedPeer {
            expected_uid,
            actual_uid,
        });
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn verify_peer_uid(_stream: &UnixStream, _expected_uid: u32) -> Result<(), X11RelayError> {
    Err(X11RelayError::UnsupportedPlatform)
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal accept thread receives owned relay parameters without extra wrapper allocation"
)]
fn accept_loop(
    listener: UnixListener,
    waker: Waker,
    shutdown: Arc<AtomicBool>,
    counters: Arc<RelayCounters>,
    owner_uid: u32,
    proxy_cookie: RelayCookie,
    upstream_cookie: RelayCookie,
    upstream: UpstreamTarget,
    auth_timeout: Duration,
) {
    let mut handlers: Vec<JoinHandle<()>> = Vec::with_capacity(MAX_ACTIVE_CONNS.min(16));
    let timeout = Timespec::try_from(ACCEPT_POLL_TIMEOUT).ok();

    // spin-bounded: blocks in poll() for up to ACCEPT_POLL_TIMEOUT per iteration until shutdown.
    loop {
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        prune_finished(&mut handlers);
        {
            let mut fds = [
                PollFd::new(&listener, PollFlags::IN),
                PollFd::new(&waker, PollFlags::IN),
            ];
            if poll(&mut fds, timeout.as_ref()).is_err() {
                continue;
            }
            if !fds[1].revents().is_empty() {
                waker.clear();
                if shutdown.load(Ordering::Acquire) {
                    break;
                }
            }
        }
        loop {
            if shutdown.load(Ordering::Acquire) {
                break;
            }
            match listener.accept() {
                Ok((stream, _addr)) => {
                    if verify_peer_uid(&stream, owner_uid).is_err() {
                        counters.rejected_peers.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    prune_finished(&mut handlers);
                    if handlers.len() >= MAX_ACTIVE_CONNS {
                        continue;
                    }
                    let proxy = proxy_cookie.clone();
                    let real = upstream_cookie.clone();
                    let target = upstream.clone();
                    let conn_shutdown = Arc::clone(&shutdown);
                    let conn_counters = Arc::clone(&counters);
                    if let Ok(handle) =
                        thread::Builder::new()
                            .name("x11-conn".to_owned())
                            .spawn(move || {
                                handle_client(
                                    stream,
                                    &proxy,
                                    &real,
                                    &target,
                                    auth_timeout,
                                    &conn_shutdown,
                                    &conn_counters,
                                );
                            })
                    {
                        handlers.push(handle);
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return,
            }
        }
    }

    for handle in handlers {
        if handle.join().is_err() {
            // Worker threads stay panic-free; ignore unexpected join errors during shutdown.
        }
    }
}

fn prune_finished(handlers: &mut Vec<JoinHandle<()>>) {
    let mut idx = 0;
    while idx < handlers.len() {
        if handlers[idx].is_finished() {
            let handle = handlers.swap_remove(idx);
            if handle.join().is_err() {
                // Keep pruning remaining workers cleanly.
            }
        } else {
            idx += 1;
        }
    }
}

const fn pad4(len: usize) -> usize {
    (4 - (len % 4)) % 4
}

/// Reads an initial X11 connection setup request, validates its `MIT-MAGIC-COOKIE-1` against
/// `proxy_cookie` in constant time, and rewrites the 16-byte cookie in place to `upstream_cookie`.
///
/// # Errors
/// Returns [`X11RelayError::InvalidSetup`] on truncated or malformed frames and
/// [`X11RelayError::AuthFailed`] when the authorization protocol or cookie does not match.
pub fn read_and_rewrite_setup(
    client: &mut impl Read,
    proxy_cookie: &RelayCookie,
    upstream_cookie: &RelayCookie,
) -> Result<(Vec<u8>, u8), X11RelayError> {
    let mut header = [0_u8; 12];
    client
        .read_exact(&mut header)
        .map_err(|err| X11RelayError::InvalidSetup(err.to_string()))?;
    let byte_order = header[0];
    let read_u16 = |hi_lo: [u8; 2]| match byte_order {
        b'B' => Ok(u16::from_be_bytes(hi_lo)),
        b'l' => Ok(u16::from_le_bytes(hi_lo)),
        _ => Err(X11RelayError::InvalidSetup(format!(
            "unsupported X11 byte order {byte_order:#x}"
        ))),
    };
    let name_len = usize::from(read_u16([header[6], header[7]])?);
    let data_len = usize::from(read_u16([header[8], header[9]])?);
    if name_len > MAX_AUTH_NAME_LEN || data_len > MAX_AUTH_DATA_LEN {
        return Err(X11RelayError::InvalidSetup(
            "X11 auth field exceeds limit".to_owned(),
        ));
    }
    let name_pad = pad4(name_len);
    let data_pad = pad4(data_len);
    let tail_len = name_len + name_pad + data_len + data_pad;
    let mut packet = WipeGuard(vec![0_u8; 12 + tail_len]);
    packet.0[..12].copy_from_slice(&header);
    if tail_len > 0 {
        client
            .read_exact(&mut packet.0[12..])
            .map_err(|err| X11RelayError::InvalidSetup(err.to_string()))?;
    }
    let name_slice = &packet.0[12..12 + name_len];
    if name_slice != MIT_MAGIC_COOKIE_1 || data_len != X11_COOKIE_LEN {
        return Err(X11RelayError::AuthFailed);
    }
    let data_offset = 12 + name_len + name_pad;
    let mut client_cookie = [0_u8; X11_COOKIE_LEN];
    client_cookie.copy_from_slice(&packet.0[data_offset..data_offset + X11_COOKIE_LEN]);
    let matched = proxy_cookie.ct_eq(&client_cookie);
    wipe_bytes(&mut client_cookie);
    if !matched {
        return Err(X11RelayError::AuthFailed);
    }
    packet.0[data_offset..data_offset + X11_COOKIE_LEN].copy_from_slice(upstream_cookie.as_bytes());
    let result = std::mem::take(&mut packet.0);
    Ok((result, byte_order))
}

fn write_setup_failed(client: &mut UnixStream, byte_order: u8, reason: &str) {
    let reason_bytes = reason.as_bytes();
    let r_len = reason_bytes.len().min(255);
    let pad = pad4(r_len);
    let extra_words = u16::try_from((r_len + pad) / 4).unwrap_or(0);
    let encode_u16 = |val: u16| {
        if byte_order == b'B' {
            val.to_be_bytes()
        } else {
            val.to_le_bytes()
        }
    };
    let mut reply = Vec::with_capacity((8 + r_len + pad).min(MAX_SETUP_FRAME_BYTES));
    reply.push(0); // SetupFailed
    reply.push(r_len as u8);
    reply.extend_from_slice(&encode_u16(11));
    reply.extend_from_slice(&encode_u16(0));
    reply.extend_from_slice(&encode_u16(extra_words));
    reply.extend_from_slice(&reason_bytes[..r_len]);
    reply.resize(8 + r_len + pad, 0);
    if client.write_all(&reply).is_err() || client.flush().is_err() {
        // Client already closed while rejecting auth.
    }
}

enum UpstreamStream {
    Unix(UnixStream),
    Tcp(TcpStream),
}

impl UpstreamStream {
    fn connect(target: &UpstreamTarget, timeout: Duration) -> io::Result<Self> {
        match target {
            UpstreamTarget::Unix(path) => UnixStream::connect(path).map(Self::Unix),
            UpstreamTarget::Tcp(addr) => TcpStream::connect_timeout(addr, timeout).map(Self::Tcp),
        }
    }

    fn try_clone(&self) -> io::Result<Self> {
        match self {
            Self::Unix(stream) => stream.try_clone().map(Self::Unix),
            Self::Tcp(stream) => stream.try_clone().map(Self::Tcp),
        }
    }

    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Unix(stream) => stream.set_read_timeout(timeout),
            Self::Tcp(stream) => stream.set_read_timeout(timeout),
        }
    }

    fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Unix(stream) => stream.set_write_timeout(timeout),
            Self::Tcp(stream) => stream.set_write_timeout(timeout),
        }
    }

    fn shutdown_write(&self) {
        let res = match self {
            Self::Unix(stream) => stream.shutdown(Shutdown::Write),
            Self::Tcp(stream) => stream.shutdown(Shutdown::Write),
        };
        if res.is_err() {
            // Peer already closed its read end.
        }
    }
}

impl Read for UpstreamStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Unix(stream) => stream.read(buf),
            Self::Tcp(stream) => stream.read(buf),
        }
    }
}

impl Write for UpstreamStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Unix(stream) => stream.write(buf),
            Self::Tcp(stream) => stream.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Unix(stream) => stream.flush(),
            Self::Tcp(stream) => stream.flush(),
        }
    }
}

fn handle_client(
    mut client: UnixStream,
    proxy_cookie: &RelayCookie,
    upstream_cookie: &RelayCookie,
    target: &UpstreamTarget,
    auth_timeout: Duration,
    shutdown: &Arc<AtomicBool>,
    counters: &Arc<RelayCounters>,
) {
    if client.set_nonblocking(false).is_err()
        || client.set_read_timeout(Some(auth_timeout)).is_err()
        || client.set_write_timeout(Some(auth_timeout)).is_err()
    {
        return;
    }

    let (rewritten_bytes, _byte_order) =
        match read_and_rewrite_setup(&mut client, proxy_cookie, upstream_cookie) {
            Ok(pair) => pair,
            Err(X11RelayError::AuthFailed) => {
                counters.rejected_auth.fetch_add(1, Ordering::Relaxed);
                write_setup_failed(&mut client, b'l', "Invalid MIT-MAGIC-COOKIE-1");
                return;
            }
            Err(X11RelayError::InvalidSetup(_)) => {
                counters.rejected_auth.fetch_add(1, Ordering::Relaxed);
                write_setup_failed(&mut client, b'l', "Invalid X11 setup");
                return;
            }
            Err(_) => {
                counters.rejected_auth.fetch_add(1, Ordering::Relaxed);
                return;
            }
        };
    let rewritten = WipeGuard(rewritten_bytes);

    let Ok(mut upstream) = UpstreamStream::connect(target, auth_timeout) else {
        write_setup_failed(&mut client, b'l', "Upstream X11 tunnel unavailable");
        return;
    };
    if upstream.set_write_timeout(Some(auth_timeout)).is_err()
        || upstream.write_all(&rewritten.0).is_err()
        || upstream.flush().is_err()
    {
        return;
    }
    drop(rewritten);

    if client.set_read_timeout(Some(IO_POLL_TIMEOUT)).is_err()
        || client.set_write_timeout(None).is_err()
        || upstream.set_read_timeout(Some(IO_POLL_TIMEOUT)).is_err()
        || upstream.set_write_timeout(None).is_err()
    {
        return;
    }

    counters.accepted.fetch_add(1, Ordering::Relaxed);

    let (Ok(mut c_read), Ok(mut u_read)) = (client.try_clone(), upstream.try_clone()) else {
        return;
    };
    let shutdown_c2u = Arc::clone(shutdown);
    let shutdown_u2c = Arc::clone(shutdown);

    let c2u = thread::Builder::new()
        .name("x11-c2u".to_owned())
        .spawn(move || {
            copy_until_shutdown(&mut c_read, &mut upstream, &shutdown_c2u);
            upstream.shutdown_write();
        });
    let u2c = thread::Builder::new()
        .name("x11-u2c".to_owned())
        .spawn(move || {
            copy_until_shutdown(&mut u_read, &mut client, &shutdown_u2c);
            if client.shutdown(Shutdown::Write).is_err() {
                // Client already closed.
            }
        });

    if let Ok(handle) = c2u
        && handle.join().is_err()
    {
        // Ignore unexpected panic join error during splice teardown.
    }
    if let Ok(handle) = u2c
        && handle.join().is_err()
    {
        // Ignore unexpected panic join error during splice teardown.
    }
}

fn copy_until_shutdown(reader: &mut impl Read, writer: &mut impl Write, shutdown: &AtomicBool) {
    let mut buf = [0_u8; 8192];
    // spin-bounded: blocks in socket read() for up to IO_POLL_TIMEOUT per iteration until EOF or shutdown.
    loop {
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if writer.write_all(&buf[..n]).is_err() || writer.flush().is_err() {
                    break;
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) => {}
            Err(_) => break,
        }
    }
    wipe_bytes(&mut buf);
}
