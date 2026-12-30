//! Per-step shepherd-side X11 proxy socket multiplexer driven by the shepherd's `Poller`.
//!
//! When a step requests X11 forwarding and this node matches [`X11Target`], [`StepX11Mux`]
//! creates a private `0700` directory with a short path (`<= 96` bytes), writes a `0600` binary
//! `Xauthority` file containing **only** the per-step `proxy_cookie`, and binds a non-blocking
//! `0600` Unix domain socket `X<display>` (selecting a free display in `60..=999`).
//!
//! Accepted connections are verified against the job owner UID via `SO_PEERCRED` and must present
//! the exact `proxy_cookie` in their initial X11 setup frame (compared in constant time) before
//! [`FromStep::X11Open`] is emitted to `srun`. Wrong cookies receive an X11 `SetupFailed` reply
//! without opening an upstream channel.

use std::collections::HashMap;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use purr_core::step::{FromStep, X11StepSpec};
use purr_net::poll::Ready;

use super::step::Step;
use super::{Shepherd, Source, Watcher};
use crate::env::Env;
use crate::x11_relay::{RelayCookie, X11_COOKIE_LEN};

/// First display number probed for per-step proxy sockets (avoids typical local displays).
const DISPLAY_MIN: u16 = 60;
/// Number of consecutive display numbers probed (`60..=999`).
const DISPLAY_COUNT: u16 = 940;
/// Xauthority family for local Unix connections (`FamilyLocal`).
const FAMILY_LOCAL: u16 = 256;
/// Xauthority wildcard family (`FamilyWild`).
const FAMILY_WILD: u16 = 65_535;
/// Required X11 authorization protocol name.
const MIT_MAGIC_COOKIE_1: &[u8] = b"MIT-MAGIC-COOKIE-1";
/// Maximum allowed X11 setup authorization protocol name length.
const MAX_AUTH_NAME_LEN: usize = 256;
/// Maximum allowed X11 setup authorization protocol data length.
const MAX_AUTH_DATA_LEN: usize = 256;
/// Maximum bytes buffered while awaiting the initial X11 setup request.
const MAX_SETUP_BUF_BYTES: usize = 16 << 10;
/// Maximum concurrent accepted X11 client connections per step.
const MAX_ACTIVE_CONNS: usize = 64;
/// Maximum queued downstream reply bytes per X11 client connection.
const MAX_CONN_OUT_BYTES: usize = 4 << 20;
/// Conservative Unix socket path length ceiling (`sun_path` safety margin).
const MAX_UNIX_SOCKET_PATH_LEN: usize = 96;
/// Bytes read per non-blocking socket read call.
const READ_CHUNK: usize = 16 << 10;
/// Upper bound on reads per poller readiness event so stdio and signals stay responsive.
const MAX_READS_PER_EVENT: usize = 4;
/// Timeout for completing the initial X11 setup authentication packet.
const AUTH_TIMEOUT: Duration = Duration::from_secs(5);
/// Standard X11 Unix socket directory.
const X11_UNIX_DIR: &str = "/tmp/.X11-unix";

/// Maximum retries when picking a fresh random per-step directory name.
const MAX_DIR_ATTEMPTS: usize = 8;

/// Zeroizes owned sensitive bytes on drop.
struct WipeGuard(Vec<u8>);

impl Drop for WipeGuard {
    fn drop(&mut self) {
        wipe_bytes(&mut self.0);
    }
}

fn wipe_bytes(bytes: &mut [u8]) {
    bytes.fill(0);
    std::hint::black_box(bytes);
}

const fn pad4(len: usize) -> usize {
    (4 - (len % 4)) % 4
}

/// Removes forwarded and submitter X11 variables from `env`.
pub(super) fn clear_env(env: &mut Env) {
    for key in [
        "DISPLAY",
        "XAUTHORITY",
        "PURR_X11_UNIX_SOCKET",
        "PURR_LOCAL_X11_SOCKET",
    ] {
        env.unset(key);
    }
}

enum ConnState {
    /// Accumulating the initial X11 setup packet before opening an upstream channel.
    Authenticating { buf: Vec<u8>, deadline: Instant },
    /// Proxy cookie verified; forwarding bidirectionally over `srun`.
    Open,
    /// Draining queued downstream bytes (e.g. `SetupFailed` or final reply) before closing.
    Closing,
}

struct X11Conn {
    token: u64,
    stream: UnixStream,
    state: ConnState,
    out: Vec<u8>,
    out_sent: usize,
    watching: (bool, bool),
}

impl X11Conn {
    fn remaining_out(&self) -> usize {
        self.out.len().saturating_sub(self.out_sent)
    }

    fn flush_out(&mut self) -> io::Result<bool> {
        while self.out_sent < self.out.len() {
            match self.stream.write(&self.out[self.out_sent..]) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => self.out_sent += n,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(err) => return Err(err),
            }
        }
        self.out.clear();
        self.out_sent = 0;
        Ok(true)
    }

    fn update_watch(&mut self, watcher: &mut Watcher) {
        let want_read = !matches!(self.state, ConnState::Closing);
        let want_write = self.remaining_out() > 0;
        let want = (want_read, want_write);
        if want != self.watching
            && watcher
                .poller
                .change(&self.stream, self.token, self.watching, want)
                .is_ok()
        {
            self.watching = want;
        }
    }
}

impl Drop for X11Conn {
    fn drop(&mut self) {
        if let ConnState::Authenticating { buf, .. } = &mut self.state {
            wipe_bytes(buf);
        }
    }
}

/// Active shepherd-side X11 proxy listener and multiplexed client connections for one step.
pub(super) struct StepX11Mux {
    serial: u32,
    dir: PathBuf,
    socket_path: PathBuf,
    xauth_path: PathBuf,
    alias_path: Option<PathBuf>,
    display: u16,
    screen: u16,
    owner_uid: u32,
    proxy_cookie: RelayCookie,
    listener: UnixListener,
    listener_token: u64,
    next_channel: u32,
    conns: HashMap<u32, X11Conn>,
    torn_down: bool,
}

impl StepX11Mux {
    /// Creates the `0700` per-step directory, writes the `0600` proxy-only `Xauthority`, binds a
    /// non-blocking `0600` `X<display>` socket, optionally links `/tmp/.X11-unix/X<display>`, and
    /// registers the listener with `watcher`.
    ///
    /// # Errors
    /// Returns an `io::Error` if directory creation, random generation, socket binding, file
    /// permissions/ownership, or poller registration fails.
    #[allow(
        clippy::too_many_arguments,
        reason = "single internal constructor called from step start"
    )]
    pub(super) fn start(
        serial: u32,
        job_id: u32,
        step_num: u32,
        owner_uid: u32,
        owner_gid: u32,
        root: bool,
        hostname: &str,
        spec: X11StepSpec,
        watcher: &mut Watcher,
    ) -> io::Result<Self> {
        let dir = create_private_dir(owner_uid, job_id, step_num)?;
        let dir_fd = match open_dir_nofollow(&dir) {
            Ok(fd) => fd,
            Err(err) => {
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort empty directory cleanup on start error
                let _ = fs::remove_dir(&dir);
                return Err(err);
            }
        };
        if let Err(err) = rustix::fs::fchmod(&dir_fd, rustix::fs::Mode::from_raw_mode(0o700)) {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort empty directory cleanup on start error
            let _ = fs::remove_dir(&dir);
            return Err(err.into());
        }

        let owner = root.then_some((owner_uid, owner_gid));
        let (display, socket_path, listener, alias_path) = match pick_display_and_bind(&dir, owner)
        {
            Ok(bound) => bound,
            Err(err) => {
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort empty directory cleanup on start error
                let _ = fs::remove_dir(&dir);
                return Err(err);
            }
        };

        let proxy_cookie = RelayCookie::from_bytes(spec.proxy_cookie);
        let xauth_path = dir.join("Xauthority");
        let host = if hostname.is_empty() {
            "localhost"
        } else {
            hostname
        };
        if let Err(err) = write_proxy_xauthority(&xauth_path, host, display, &proxy_cookie, owner) {
            cleanup_paths(&dir, &socket_path, &xauth_path, alias_path.as_deref());
            return Err(err);
        }

        if let Some((uid, gid)) = owner
            && let Err(err) = rustix::fs::fchown(
                &dir_fd,
                Some(rustix::process::Uid::from_raw(uid)),
                Some(rustix::process::Gid::from_raw(gid)),
            )
        {
            cleanup_paths(&dir, &socket_path, &xauth_path, alias_path.as_deref());
            return Err(err.into());
        }
        drop(dir_fd);

        let listener_token = match watcher.add(&listener, Source::X11Listen(serial)) {
            Ok(token) => token,
            Err(err) => {
                drop(listener);
                cleanup_paths(&dir, &socket_path, &xauth_path, alias_path.as_deref());
                return Err(err);
            }
        };

        Ok(Self {
            serial,
            dir,
            socket_path,
            xauth_path,
            alias_path,
            display,
            screen: spec.screen,
            owner_uid,
            proxy_cookie,
            listener,
            listener_token,
            next_channel: 1,
            conns: HashMap::new(),
            torn_down: false,
        })
    }

    /// Exports `DISPLAY`, `XAUTHORITY`, and `PURR_X11_UNIX_SOCKET` into `env`, clearing any
    /// submitter override variable.
    pub(super) fn apply_env(&self, env: &mut Env) {
        clear_env(env);
        env.set("DISPLAY", format!(":{}.{}", self.display, self.screen));
        env.set("XAUTHORITY", self.xauth_path.as_os_str().as_encoded_bytes());
        env.set(
            "PURR_X11_UNIX_SOCKET",
            self.socket_path.as_os_str().as_encoded_bytes(),
        );
    }

    fn alloc_channel(&mut self) -> Option<u32> {
        for _ in 0..u32::MAX {
            let candidate = self.next_channel;
            self.next_channel = self.next_channel.wrapping_add(1).max(1);
            if candidate != 0 && !self.conns.contains_key(&candidate) {
                return Some(candidate);
            }
        }
        None
    }

    fn accept(&mut self, watcher: &mut Watcher) {
        loop {
            match self.listener.accept() {
                Ok((stream, _addr)) => {
                    if !verify_peer_uid(&stream, self.owner_uid) {
                        continue;
                    }
                    if self.conns.len() >= MAX_ACTIVE_CONNS {
                        continue;
                    }
                    if stream.set_nonblocking(true).is_err() {
                        continue;
                    }
                    let Some(channel) = self.alloc_channel() else {
                        return;
                    };
                    let Ok(token) = watcher.add(&stream, Source::X11Conn(self.serial, channel))
                    else {
                        continue;
                    };
                    self.conns.insert(
                        channel,
                        X11Conn {
                            token,
                            stream,
                            state: ConnState::Authenticating {
                                buf: Vec::new(),
                                deadline: Instant::now() + AUTH_TIMEOUT,
                            },
                            out: Vec::new(),
                            out_sent: 0,
                            watching: (true, false),
                        },
                    );
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return,
            }
        }
    }

    fn close_conn(&mut self, channel: u32, watcher: &mut Watcher) {
        if let Some(conn) = self.conns.remove(&channel) {
            watcher.remove(conn.token, &conn.stream);
        }
    }

    fn conn_ready(&mut self, channel: u32, event: Ready, watcher: &mut Watcher) -> Vec<FromStep> {
        let mut emitted = Vec::new();
        let mut close_now = false;
        let Some(conn) = self.conns.get_mut(&channel) else {
            return emitted;
        };

        if event.writable {
            match conn.flush_out() {
                Ok(true) if matches!(conn.state, ConnState::Closing) => close_now = true,
                Ok(_) => {}
                Err(_) => close_now = true,
            }
        }

        if !close_now && event.readable && !matches!(conn.state, ConnState::Closing) {
            let mut scratch = [0_u8; READ_CHUNK];
            for _ in 0..MAX_READS_PER_EVENT {
                match conn.stream.read(&mut scratch) {
                    Ok(0) => {
                        if matches!(conn.state, ConnState::Open) {
                            emitted.push(FromStep::X11Close { channel });
                        }
                        close_now = true;
                        break;
                    }
                    Ok(n) => {
                        let chunk = &scratch[..n];
                        let mut reject: Option<u8> = None;
                        let mut accepted: Option<Vec<u8>> = None;
                        match &mut conn.state {
                            ConnState::Authenticating { buf, .. } => {
                                if buf.len().saturating_add(chunk.len()) > MAX_SETUP_BUF_BYTES {
                                    wipe_bytes(buf);
                                    buf.clear();
                                    reject = Some(b'l');
                                } else {
                                    buf.extend_from_slice(chunk);
                                    match verify_setup_prefix(buf, &self.proxy_cookie) {
                                        SetupCheck::NeedMore => {}
                                        SetupCheck::Accepted => {
                                            accepted = Some(std::mem::take(buf));
                                        }
                                        SetupCheck::Rejected(byte_order) => {
                                            wipe_bytes(buf);
                                            buf.clear();
                                            reject = Some(byte_order);
                                        }
                                    }
                                }
                            }
                            ConnState::Open => {
                                emitted.push(FromStep::X11Data {
                                    channel,
                                    data: chunk.to_vec(),
                                });
                            }
                            ConnState::Closing => break,
                        }
                        if let Some(initial) = accepted {
                            conn.state = ConnState::Open;
                            emitted.push(FromStep::X11Open { channel });
                            emitted.push(FromStep::X11Data {
                                channel,
                                data: initial,
                            });
                        } else if let Some(byte_order) = reject {
                            queue_setup_failed(conn, byte_order, "Access denied");
                            if matches!(conn.flush_out(), Ok(true) | Err(_)) {
                                close_now = true;
                            }
                            break;
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => {
                        if matches!(conn.state, ConnState::Open) {
                            emitted.push(FromStep::X11Close { channel });
                        }
                        close_now = true;
                        break;
                    }
                }
            }
        }

        if close_now {
            self.close_conn(channel, watcher);
        } else if let Some(conn) = self.conns.get_mut(&channel) {
            conn.update_watch(watcher);
        }
        emitted
    }

    fn down_data(&mut self, channel: u32, data: &[u8], watcher: &mut Watcher) -> bool {
        let mut close_err = false;
        let Some(conn) = self.conns.get_mut(&channel) else {
            return false;
        };
        if !matches!(conn.state, ConnState::Open) {
            return false;
        }
        if conn.remaining_out().saturating_add(data.len()) > MAX_CONN_OUT_BYTES {
            close_err = true;
        } else {
            conn.out.extend_from_slice(data);
            if conn.flush_out().is_err() {
                close_err = true;
            } else {
                conn.update_watch(watcher);
            }
        }
        if close_err {
            self.close_conn(channel, watcher);
            return true;
        }
        false
    }

    fn down_close(&mut self, channel: u32, watcher: &mut Watcher) {
        let Some(conn) = self.conns.get_mut(&channel) else {
            return;
        };
        if conn.remaining_out() == 0 || matches!(conn.flush_out(), Ok(true) | Err(_)) {
            self.close_conn(channel, watcher);
        } else {
            conn.state = ConnState::Closing;
            conn.update_watch(watcher);
        }
    }

    fn prune_timeouts(&mut self, watcher: &mut Watcher, now: Instant) {
        let expired: Vec<u32> = self
            .conns
            .iter()
            .filter_map(|(&channel, conn)| match conn.state {
                ConnState::Authenticating { deadline, .. } if deadline <= now => Some(channel),
                ConnState::Authenticating { .. } | ConnState::Open | ConnState::Closing => None,
            })
            .collect();
        for channel in expired {
            self.close_conn(channel, watcher);
        }
    }

    fn teardown(&mut self, watcher: &mut Watcher) {
        if self.torn_down {
            return;
        }
        self.torn_down = true;
        watcher.remove(self.listener_token, &self.listener);
        let channels: Vec<u32> = self.conns.keys().copied().collect();
        for channel in channels {
            self.close_conn(channel, watcher);
        }
        cleanup_paths(
            &self.dir,
            &self.socket_path,
            &self.xauth_path,
            self.alias_path.as_deref(),
        );
    }
}

impl Drop for StepX11Mux {
    fn drop(&mut self) {
        if !self.torn_down {
            self.torn_down = true;
            cleanup_paths(
                &self.dir,
                &self.socket_path,
                &self.xauth_path,
                self.alias_path.as_deref(),
            );
        }
    }
}

impl Step {
    /// Stops the step's X11 proxy listener, closes active channels, and deletes its files.
    pub(in crate::shepherd) fn close_x11(&mut self, watcher: &mut Watcher) {
        if let Some(mut mux) = self.x11.take() {
            mux.teardown(watcher);
        }
    }

    /// Closes accepted X11 connections that failed to finish setup before their deadline.
    pub(super) fn prune_x11_timeouts(&mut self, watcher: &mut Watcher, now: Instant) {
        if let Some(mux) = &mut self.x11 {
            mux.prune_timeouts(watcher, now);
        }
    }
}

impl Shepherd {
    pub(super) fn x11_accept(&mut self, serial: u32) {
        let Some(step) = self.steps.get_mut(&serial) else {
            return;
        };
        if step.client.is_none() {
            return step.close_x11(&mut self.watcher);
        }
        if let Some(mux) = &mut step.x11 {
            mux.accept(&mut self.watcher);
        }
    }

    pub(super) fn x11_conn_ready(&mut self, serial: u32, channel: u32, event: Ready) {
        let Some(step) = self.steps.get_mut(&serial) else {
            return;
        };
        if step.client.is_none() {
            return step.close_x11(&mut self.watcher);
        }
        let emitted = match &mut step.x11 {
            Some(mux) => mux.conn_ready(channel, event, &mut self.watcher),
            None => return,
        };
        for message in emitted {
            step.send(&mut self.watcher, &message);
        }
    }

    pub(super) fn x11_down_data(&mut self, serial: u32, channel: u32, data: &[u8]) {
        let Some(step) = self.steps.get_mut(&serial) else {
            return;
        };
        let closed = step
            .x11
            .as_mut()
            .is_some_and(|mux| mux.down_data(channel, data, &mut self.watcher));
        if closed {
            step.send(&mut self.watcher, &FromStep::X11Close { channel });
        }
    }

    pub(super) fn x11_down_close(&mut self, serial: u32, channel: u32) {
        let Some(step) = self.steps.get_mut(&serial) else {
            return;
        };
        if let Some(mux) = &mut step.x11 {
            mux.down_close(channel, &mut self.watcher);
        }
    }
}

enum SetupCheck {
    NeedMore,
    Accepted,
    Rejected(u8),
}

fn verify_setup_prefix(buf: &[u8], proxy_cookie: &RelayCookie) -> SetupCheck {
    if buf.len() < 12 {
        return SetupCheck::NeedMore;
    }
    let byte_order = buf[0];
    let (name_len, data_len) = match byte_order {
        b'B' => (
            usize::from(u16::from_be_bytes([buf[6], buf[7]])),
            usize::from(u16::from_be_bytes([buf[8], buf[9]])),
        ),
        b'l' => (
            usize::from(u16::from_le_bytes([buf[6], buf[7]])),
            usize::from(u16::from_le_bytes([buf[8], buf[9]])),
        ),
        _ => return SetupCheck::Rejected(b'l'),
    };
    if name_len > MAX_AUTH_NAME_LEN || data_len > MAX_AUTH_DATA_LEN {
        return SetupCheck::Rejected(byte_order);
    }
    let name_padded = name_len + pad4(name_len);
    let data_padded = data_len + pad4(data_len);
    let Some(total) = 12_usize
        .checked_add(name_padded)
        .and_then(|n| n.checked_add(data_padded))
    else {
        return SetupCheck::Rejected(byte_order);
    };
    if buf.len() < total {
        return SetupCheck::NeedMore;
    }
    let Some(name_slice) = buf.get(12..12 + name_len) else {
        return SetupCheck::Rejected(byte_order);
    };
    if name_slice != MIT_MAGIC_COOKIE_1 || data_len != X11_COOKIE_LEN {
        return SetupCheck::Rejected(byte_order);
    }
    let data_offset = 12 + name_padded;
    let Some(cookie_slice) = buf.get(data_offset..data_offset + X11_COOKIE_LEN) else {
        return SetupCheck::Rejected(byte_order);
    };
    let mut presented = [0_u8; X11_COOKIE_LEN];
    presented.copy_from_slice(cookie_slice);
    let matched = proxy_cookie.ct_eq(&presented);
    wipe_bytes(&mut presented);
    if matched {
        SetupCheck::Accepted
    } else {
        SetupCheck::Rejected(byte_order)
    }
}

fn queue_setup_failed(conn: &mut X11Conn, byte_order: u8, reason: &str) {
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
    conn.out.clear();
    conn.out_sent = 0;
    conn.out.push(0); // X11 SetupFailed
    conn.out.push(r_len as u8);
    conn.out.extend_from_slice(&encode_u16(11));
    conn.out.extend_from_slice(&encode_u16(0));
    conn.out.extend_from_slice(&encode_u16(extra_words));
    conn.out.extend_from_slice(&reason_bytes[..r_len]);
    conn.out.resize(8 + r_len + pad, 0);
    conn.state = ConnState::Closing;
}

fn create_private_dir(owner_uid: u32, job_id: u32, step_num: u32) -> io::Result<PathBuf> {
    for _ in 0..MAX_DIR_ATTEMPTS {
        let mut tag_bytes = [0_u8; 4];
        purr_sys::os::random(&mut tag_bytes)?;
        let tag = u32::from_ne_bytes(tag_bytes);
        let candidate = PathBuf::from(format!(
            "/tmp/purr-x11-{owner_uid}-{job_id}-{step_num}-{tag:08x}"
        ));
        // Leave headroom for `/X999` or `/Xauthority`.
        if candidate.as_os_str().as_encoded_bytes().len() + "/Xauthority".len()
            > MAX_UNIX_SOCKET_PATH_LEN
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "X11 step directory path exceeds Unix socket length limit",
            ));
        }
        match DirBuilder::new().mode(0o700).create(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate a unique X11 step directory",
    ))
}

fn open_dir_nofollow(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
}

fn pick_display_and_bind(
    dir: &Path,
    owner: Option<(u32, u32)>,
) -> io::Result<(u16, PathBuf, UnixListener, Option<PathBuf>)> {
    let mut seed = [0_u8; 2];
    purr_sys::os::random(&mut seed)?;
    let start = u16::from_ne_bytes(seed) % DISPLAY_COUNT;
    for offset in 0..DISPLAY_COUNT {
        let display = DISPLAY_MIN + (start + offset) % DISPLAY_COUNT;
        let alias_candidate = Path::new(X11_UNIX_DIR).join(format!("X{display}"));
        if fs::symlink_metadata(&alias_candidate).is_ok() {
            continue;
        }
        let socket_path = dir.join(format!("X{display}"));
        if socket_path.as_os_str().as_encoded_bytes().len() > MAX_UNIX_SOCKET_PATH_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "X11 socket path exceeds conservative limit",
            ));
        }
        let listener = listen_unix_private(&socket_path, 0o600, owner)?;
        match try_create_x11_alias(&socket_path, &alias_candidate) {
            Ok(alias) => return Ok((display, socket_path, listener, alias)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                drop(listener);
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort unlink before retrying next display slot
                let _ = fs::remove_file(&socket_path);
            }
            Err(err) => {
                drop(listener);
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort unlink on bind error
                let _ = fs::remove_file(&socket_path);
                return Err(err);
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AddrNotAvailable,
        "no free X11 display number in 60..=999",
    ))
}

fn listen_unix_private(
    path: &Path,
    mode: u32,
    owner: Option<(u32, u32)>,
) -> io::Result<UnixListener> {
    use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType};
    let socket = rustix::net::socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC,
        None,
    )?;
    rustix::fs::fchmod(&socket, rustix::fs::Mode::from_raw_mode(mode))?;
    rustix::net::bind(&socket, &SocketAddrUnix::new(path)?)?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    if let Some((uid, gid)) = owner {
        rustix::fs::chown(
            path,
            Some(rustix::process::Uid::from_raw(uid)),
            Some(rustix::process::Gid::from_raw(gid)),
        )?;
    }
    rustix::net::listen(&socket, -1)?;
    let listener = UnixListener::from(socket);
    listener.set_nonblocking(true)?;
    Ok(listener)
}

fn try_create_x11_alias(socket_path: &Path, alias: &Path) -> io::Result<Option<PathBuf>> {
    let Ok(meta) = fs::symlink_metadata(X11_UNIX_DIR) else {
        return Ok(None);
    };
    if !meta.is_dir() {
        return Ok(None);
    }
    match std::os::unix::fs::symlink(socket_path, alias) {
        Ok(()) => Ok(Some(alias.to_path_buf())),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Err(err),
        Err(_) => Ok(None),
    }
}

fn build_xauthority_bytes(
    hostname: &str,
    display: u16,
    proxy_cookie: &RelayCookie,
) -> io::Result<WipeGuard> {
    let number = display.to_string();
    let unix_host = format!("{hostname}/unix");
    let entries: [(u16, &[u8]); 3] = [
        (FAMILY_LOCAL, hostname.as_bytes()),
        (FAMILY_LOCAL, unix_host.as_bytes()),
        (FAMILY_WILD, b""),
    ];
    let mut encoded = WipeGuard(Vec::with_capacity(192));
    let num_bytes = number.as_bytes();
    let num_len = u16::try_from(num_bytes.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "display number too long"))?;
    let name_len = u16::try_from(MIT_MAGIC_COOKIE_1.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "auth name too long"))?;
    let data_len = u16::try_from(X11_COOKIE_LEN)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "cookie length overflow"))?;
    for (family, addr) in entries {
        let addr_len = u16::try_from(addr.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "hostname too long"))?;
        encoded.0.extend_from_slice(&family.to_be_bytes());
        encoded.0.extend_from_slice(&addr_len.to_be_bytes());
        encoded.0.extend_from_slice(addr);
        encoded.0.extend_from_slice(&num_len.to_be_bytes());
        encoded.0.extend_from_slice(num_bytes);
        encoded.0.extend_from_slice(&name_len.to_be_bytes());
        encoded.0.extend_from_slice(MIT_MAGIC_COOKIE_1);
        encoded.0.extend_from_slice(&data_len.to_be_bytes());
        encoded.0.extend_from_slice(proxy_cookie.as_bytes());
    }
    Ok(encoded)
}

fn write_proxy_xauthority(
    path: &Path,
    hostname: &str,
    display: u16,
    proxy_cookie: &RelayCookie,
    owner: Option<(u32, u32)>,
) -> io::Result<()> {
    let encoded = build_xauthority_bytes(hostname, display, proxy_cookie)?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    file.write_all(&encoded.0)?;
    file.sync_all()?;
    rustix::fs::fchmod(&file, rustix::fs::Mode::from_raw_mode(0o600))?;
    if let Some((uid, gid)) = owner {
        rustix::fs::fchown(
            &file,
            Some(rustix::process::Uid::from_raw(uid)),
            Some(rustix::process::Gid::from_raw(gid)),
        )?;
    }
    Ok(())
}

fn scrub_and_remove_file(path: &Path) {
    if let Ok(mut file) = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        && let Ok(meta) = file.metadata()
    {
        let zeros = [0_u8; 4096];
        let mut remaining = meta.len();
        while remaining > 0 {
            let chunk = remaining.min(zeros.len() as u64) as usize;
            if file.write_all(&zeros[..chunk]).is_err() {
                break;
            }
            remaining -= chunk as u64;
        }
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort sync during Xauthority scrub cleanup
        let _ = file.sync_all();
    }
    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort file removal during X11 step teardown
    let _ = fs::remove_file(path);
}

fn cleanup_paths(dir: &Path, socket_path: &Path, xauth_path: &Path, alias_path: Option<&Path>) {
    if let Some(alias) = alias_path
        && fs::read_link(alias).ok().as_deref() == Some(socket_path)
    {
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort alias removal during X11 step teardown
        let _ = fs::remove_file(alias);
    }
    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort socket removal during X11 step teardown
    let _ = fs::remove_file(socket_path);
    scrub_and_remove_file(xauth_path);
    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort empty X11 directory removal during teardown
    let _ = fs::remove_dir(dir);
}

#[cfg(target_os = "linux")]
fn verify_peer_uid(stream: &UnixStream, expected_uid: u32) -> bool {
    rustix::net::sockopt::socket_peercred(stream)
        .is_ok_and(|cred| cred.uid.as_raw() == expected_uid)
}

#[cfg(not(target_os = "linux"))]
fn verify_peer_uid(_stream: &UnixStream, _expected_uid: u32) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::error::Error;
    use std::io::{Read, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    use purr_core::step::{FromStep, X11StepSpec, X11Target};
    use purr_net::poll::Poller;

    use super::{
        DISPLAY_MIN, FAMILY_LOCAL, FAMILY_WILD, MAX_UNIX_SOCKET_PATH_LEN, MIT_MAGIC_COOKIE_1,
        SetupCheck, StepX11Mux, Watcher, X11_COOKIE_LEN, build_xauthority_bytes,
        verify_setup_prefix,
    };
    use crate::x11_relay::RelayCookie;

    fn build_setup(byte_order: u8, cookie: &[u8; X11_COOKIE_LEN]) -> Vec<u8> {
        let enc = |v: u16| {
            if byte_order == b'B' {
                v.to_be_bytes()
            } else {
                v.to_le_bytes()
            }
        };
        let mut pkt = Vec::with_capacity(48);
        pkt.push(byte_order);
        pkt.push(0);
        pkt.extend_from_slice(&enc(11));
        pkt.extend_from_slice(&enc(0));
        pkt.extend_from_slice(&enc(MIT_MAGIC_COOKIE_1.len() as u16));
        pkt.extend_from_slice(&enc(X11_COOKIE_LEN as u16));
        pkt.extend_from_slice(&[0, 0]);
        pkt.extend_from_slice(MIT_MAGIC_COOKIE_1);
        pkt.resize(12 + 20, 0);
        pkt.extend_from_slice(cookie);
        pkt
    }

    type XauthRecord = (u16, Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>);

    fn parse_records(bytes: &[u8]) -> Result<Vec<XauthRecord>, &'static str> {
        let mut out = Vec::new();
        let mut at = 0_usize;
        let read_u16 = |b: &[u8], i: &mut usize| -> Result<u16, &'static str> {
            let s = b.get(*i..*i + 2).ok_or("truncated u16")?;
            *i += 2;
            Ok(u16::from_be_bytes([s[0], s[1]]))
        };
        let read_field = |b: &[u8], i: &mut usize| -> Result<Vec<u8>, &'static str> {
            let n = usize::from(read_u16(b, i)?);
            let s = b.get(*i..*i + n).ok_or("truncated field")?;
            *i += n;
            Ok(s.to_vec())
        };
        while at < bytes.len() {
            let fam = read_u16(bytes, &mut at)?;
            let addr = read_field(bytes, &mut at)?;
            let num = read_field(bytes, &mut at)?;
            let name = read_field(bytes, &mut at)?;
            let data = read_field(bytes, &mut at)?;
            out.push((fam, addr, num, name, data));
        }
        Ok(out)
    }

    #[test]
    fn build_xauthority_contains_only_proxy_cookie_for_local_and_wild() -> Result<(), Box<dyn Error>>
    {
        let proxy = [0x3C_u8; X11_COOKIE_LEN];
        let cookie = RelayCookie::from_bytes(proxy);
        let encoded = build_xauthority_bytes("node01", 73, &cookie)?;
        let entries = parse_records(&encoded.0)?;
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].0, FAMILY_LOCAL);
        assert_eq!(entries[0].1, b"node01");
        assert_eq!(entries[1].0, FAMILY_LOCAL);
        assert_eq!(entries[1].1, b"node01/unix");
        assert_eq!(entries[2].0, FAMILY_WILD);
        assert_eq!(entries[2].1.len(), 0);
        for entry in entries {
            assert_eq!(entry.2, b"73");
            assert_eq!(entry.3, MIT_MAGIC_COOKIE_1);
            assert_eq!(entry.4, proxy);
        }
        Ok(())
    }

    #[test]
    fn verify_setup_prefix_handles_endianness_fragmentation_and_rejection() {
        let proxy = RelayCookie::from_bytes([0x5A_u8; X11_COOKIE_LEN]);
        let wrong = [0xA5_u8; X11_COOKIE_LEN];

        let mut le = build_setup(b'l', proxy.as_bytes());
        assert!(matches!(
            verify_setup_prefix(&le[..10], &proxy),
            SetupCheck::NeedMore
        ));
        assert!(matches!(
            verify_setup_prefix(&le[..30], &proxy),
            SetupCheck::NeedMore
        ));
        le.extend_from_slice(b"ping");
        assert!(matches!(
            verify_setup_prefix(&le, &proxy),
            SetupCheck::Accepted
        ));

        let be = build_setup(b'B', proxy.as_bytes());
        assert!(matches!(
            verify_setup_prefix(&be, &proxy),
            SetupCheck::Accepted
        ));

        let bad = build_setup(b'B', &wrong);
        assert!(matches!(
            verify_setup_prefix(&bad, &proxy),
            SetupCheck::Rejected(b'B')
        ));
        assert!(matches!(
            verify_setup_prefix(b"X01234567890", &proxy),
            SetupCheck::Rejected(b'l')
        ));
    }

    #[test]
    fn shepherd_x11_relay_mux_wired() -> Result<(), Box<dyn Error>> {
        let uid = rustix::process::geteuid().as_raw();
        let gid = rustix::process::getegid().as_raw();
        let proxy_cookie = [0x42_u8; X11_COOKIE_LEN];
        let wrong_cookie = [0xEE_u8; X11_COOKIE_LEN];
        let mut watcher = Watcher {
            poller: Poller::new()?,
            sources: HashMap::new(),
            token: 0,
        };
        let mut mux = StepX11Mux::start(
            7,
            99,
            1,
            uid,
            gid,
            false,
            "node-test",
            X11StepSpec {
                target: X11Target::First,
                screen: 2,
                proxy_cookie,
            },
            &mut watcher,
        )?;
        assert!(mux.display >= DISPLAY_MIN);
        assert_eq!(mux.screen, 2);
        assert_eq!(
            std::fs::metadata(&mux.dir)?.permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&mux.socket_path)?.permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(&mux.xauth_path)?.permissions().mode() & 0o777,
            0o600
        );
        assert!(mux.socket_path.as_os_str().as_encoded_bytes().len() <= MAX_UNIX_SOCKET_PATH_LEN);

        let disk_xauth = std::fs::read(&mux.xauth_path)?;
        let records = parse_records(&disk_xauth)?;
        assert_eq!(records.len(), 3);
        assert!(records.iter().all(|r| r.4 == proxy_cookie));

        let mut env = crate::env::Env::default();
        env.set("PURR_LOCAL_X11_SOCKET", "/should/be/removed");
        mux.apply_env(&mut env);
        assert_eq!(
            env.get("DISPLAY"),
            Some(format!(":{}.2", mux.display).as_bytes())
        );
        assert_eq!(
            env.get("XAUTHORITY"),
            Some(mux.xauth_path.as_os_str().as_encoded_bytes())
        );
        assert_eq!(
            env.get("PURR_X11_UNIX_SOCKET"),
            Some(mux.socket_path.as_os_str().as_encoded_bytes())
        );
        assert_eq!(env.get("PURR_LOCAL_X11_SOCKET"), None);

        // Wrong cookie must receive SetupFailed without emitting X11Open.
        let mut bad_client = UnixStream::connect(&mux.socket_path)?;
        bad_client.set_read_timeout(Some(Duration::from_secs(2)))?;
        bad_client.write_all(&build_setup(b'l', &wrong_cookie))?;
        mux.accept(&mut watcher);
        let bad_ch = *mux.conns.keys().next().ok_or("missing bad conn")?;
        let emitted = mux.conn_ready(
            bad_ch,
            purr_net::poll::Ready {
                token: 0,
                readable: true,
                writable: false,
            },
            &mut watcher,
        );
        assert_eq!(emitted.len(), 0);
        let mut reply = [0_u8; 8];
        bad_client.read_exact(&mut reply)?;
        assert_eq!(reply[0], 0);
        assert!(!mux.conns.contains_key(&bad_ch));

        // Valid proxy cookie opens a channel, forwards setup + data, and drains downstream close.
        let mut good_client = UnixStream::connect(&mux.socket_path)?;
        good_client.set_read_timeout(Some(Duration::from_secs(2)))?;
        let mut setup = build_setup(b'B', &proxy_cookie);
        setup.extend_from_slice(b"ping");
        good_client.write_all(&setup)?;
        mux.accept(&mut watcher);
        let good_ch = *mux.conns.keys().next().ok_or("missing good conn")?;
        let emitted = mux.conn_ready(
            good_ch,
            purr_net::poll::Ready {
                token: 0,
                readable: true,
                writable: false,
            },
            &mut watcher,
        );
        assert_eq!(emitted.len(), 2);
        assert_eq!(emitted[0], FromStep::X11Open { channel: good_ch });
        assert_eq!(
            emitted[1],
            FromStep::X11Data {
                channel: good_ch,
                data: setup,
            }
        );

        assert!(!mux.down_data(
            good_ch,
            b"\x01\x00\x00\x0b\x00\x00\x00\x00pong",
            &mut watcher
        ));
        mux.down_close(good_ch, &mut watcher);
        let mut ok_reply = [0_u8; 12];
        good_client.read_exact(&mut ok_reply)?;
        assert_eq!(ok_reply[0], 1);
        assert_eq!(&ok_reply[8..12], b"pong");

        let dir = mux.dir.clone();
        let sock = mux.socket_path.clone();
        let xauth = mux.xauth_path.clone();
        let alias = mux.alias_path.clone();
        mux.teardown(&mut watcher);
        assert!(!sock.exists());
        assert!(!xauth.exists());
        assert!(!dir.exists());
        if let Some(alias) = alias {
            assert!(!alias.exists());
        }
        Ok(())
    }
}
