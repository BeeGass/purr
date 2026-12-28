// GUARDRAIL-ALLOW(DESIGN-PARSE-DONT-VALIDATE): owner=API-DESIGN reason=adjacent methods check emptiness on distinct byte buffers, fd slices, and paths
//! Connections over unix sockets.

use std::collections::VecDeque;
use std::io::{self, IoSlice, IoSliceMut};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};

use purr_core::spec::Cred;
use rustix::io::Errno;
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::wire::{Inbox, WireError, encode};

/// Most descriptors that travel with one frame.
const MAX_FDS: usize = 8;

/// Bytes read at once.
const CHUNK: usize = 64 << 10;

/// Most read by one [`Endpoint::fill`], so that a sender that never pauses is heard in turns.
const FILL: usize = 4 << 20;

/// Longest message taken from a peer that is neither root nor our own user: nothing a user has
/// to say comes near it.
const USER_FRAME: usize = 16 << 20;

/// Most that is kept of what such a peer has sent and nobody has taken.
const USER_HELD: usize = 2 * USER_FRAME;

/// Descriptors that are received are not for what this process starts. Linux sees to that as
/// they come in; macOS has to be told right after.
#[cfg(target_os = "linux")]
const ARRIVING: RecvFlags = RecvFlags::CMSG_CLOEXEC;
#[cfg(target_os = "macos")]
const ARRIVING: RecvFlags = RecvFlags::empty();

/// Sending to a side that has gone is an error and never a signal. Linux is told with every
/// call; on macOS the standard library has the process ignore `SIGPIPE` from its start.
#[cfg(target_os = "linux")]
pub(crate) const NO_SIGNAL: SendFlags = SendFlags::NOSIGNAL;
#[cfg(target_os = "macos")]
pub(crate) const NO_SIGNAL: SendFlags = SendFlags::empty();

/// Reads what is there into `inbox`. Returns false at the end of the stream.
fn receive(
    stream: &UnixStream,
    inbox: &mut Inbox,
    fds: &mut VecDeque<OwnedFd>,
    want: usize,
    flags: RecvFlags,
) -> Result<bool, Errno> {
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let got = loop {
        let mut iov = [IoSliceMut::new(inbox.space(want))];
        let flags = flags | ARRIVING;
        let result = recvmsg(stream, &mut iov, &mut control, flags);
        inbox.filled(result.as_ref().map_or(0, |m| m.bytes));
        match result {
            Err(Errno::INTR) => {}
            Err(e) => return Err(e),
            Ok(m) => break m.bytes,
        }
    };
    for msg in control.drain() {
        if let RecvAncillaryMessage::ScmRights(rights) = msg {
            fds.extend(rights);
        }
    }
    // Saying it twice does no harm.
    #[cfg(target_os = "macos")]
    for fd in &*fds {
        rustix::io::fcntl_setfd(fd, rustix::io::FdFlags::CLOEXEC)?;
    }
    Ok(got > 0)
}

/// Sends some of `bytes`, and with the first of them the descriptors.
fn transmit(
    stream: &UnixStream,
    bytes: &[u8],
    fds: &[BorrowedFd<'_>],
    flags: SendFlags,
) -> Result<usize, Errno> {
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    if !fds.is_empty() && !control.push(SendAncillaryMessage::ScmRights(fds)) {
        return Err(Errno::TOOBIG);
    }
    loop {
        let flags = flags | NO_SIGNAL;
        match sendmsg(stream, &[IoSlice::new(bytes)], &mut control, flags) {
            Err(Errno::INTR) => {}
            result => return result,
        }
    }
}

/// Marks a frame that says whom a connection belongs to.
const VOUCH: u32 = 1 << 31;

/// Stands for a user that does not exist on this host.
pub(crate) const NOBODY: Cred = Cred {
    uid: u32::MAX,
    gid: u32::MAX,
    groups: Vec::new(),
};

/// What a trusted process says about a connection it passes on for someone else.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Vouch {
    pub(crate) cred: Cred,
    pub(crate) guest: bool,
}

/// The frame that carries a [`Vouch`]. It comes before anything else on a connection.
pub(crate) fn vouch_frame(vouch: &Vouch) -> Vec<u8> {
    let mut frame = Vec::new();
    encode(vouch, &mut frame);
    // The length is little-endian, so this is its highest bit.
    frame[3] |= (VOUCH >> 24) as u8;
    frame
}

/// Identity of the process that opened the other end.
#[cfg(target_os = "linux")]
fn peer_cred(stream: &UnixStream) -> io::Result<Cred> {
    let c = rustix::net::sockopt::socket_peercred(stream)?;
    Ok(Cred {
        uid: c.uid.as_raw(),
        gid: c.gid.as_raw(),
        groups: purr_sys::user::peer_groups(stream.as_fd())?,
    })
}

/// Identity of whoever opened the other end. macOS tells the user and their group; the other
/// groups they are in are those that the group database has for them.
#[cfg(target_os = "macos")]
fn peer_cred(stream: &UnixStream) -> io::Result<Cred> {
    let (uid, gid) = purr_sys::user::peer_ids(stream.as_fd())?;
    let user = purr_sys::user::by_uid(uid);
    let groups = user.map_or_else(|| vec![gid], |user| purr_sys::user::groups_of(&user));
    Ok(Cred { uid, gid, groups })
}

/// The blocking end of a connection.
#[derive(Debug)]
pub struct Conn {
    stream: UnixStream,
    inbox: Inbox,
    out: Vec<u8>,
    fds: VecDeque<OwnedFd>,
}

impl Conn {
    /// Connects to a socket.
    ///
    /// # Errors
    /// Returns an I/O error if connecting to `path` fails.
    pub fn connect(path: &Path) -> io::Result<Self> {
        UnixStream::connect(path).map(Self::new)
    }

    /// Wraps a connected stream, which must be in blocking mode.
    #[must_use]
    pub fn new(stream: UnixStream) -> Self {
        Self {
            stream,
            inbox: Inbox::default(),
            out: Vec::new(),
            fds: VecDeque::new(),
        }
    }

    /// The stream, for polling and timeouts.
    #[must_use]
    pub const fn stream(&self) -> &UnixStream {
        &self.stream
    }

    /// Says that what follows comes from `cred` and not from this process, which the other side
    /// believes from root and from its own user. Before anything is queued.
    pub fn vouch(&mut self, cred: Cred) {
        debug_assert!(self.out.is_empty(), "a vouch comes first");
        let frame = vouch_frame(&Vouch { cred, guest: false });
        self.out.extend_from_slice(&frame);
    }

    /// Adds a message to the ones sent by the next [`Self::send`] or [`Self::flush`].
    pub fn queue<T: Serialize + ?Sized>(&mut self, msg: &T) {
        encode(msg, &mut self.out);
    }

    /// Sends a message, after the queued ones.
    ///
    /// # Errors
    /// Returns an I/O error if writing queued or encoded bytes fails.
    pub fn send<T: Serialize + ?Sized>(&mut self, msg: &T) -> io::Result<()> {
        self.send_with(msg, &[])
    }

    /// Sends a message together with descriptors.
    ///
    /// # Errors
    /// Returns an I/O error if flushing, descriptor limits, or sending fails.
    pub fn send_with<T: Serialize + ?Sized>(
        &mut self,
        msg: &T,
        fds: &[BorrowedFd<'_>],
    ) -> io::Result<()> {
        if !fds.is_empty() {
            // Descriptors belong to the first byte they are sent with.
            self.flush()?;
        }
        encode(msg, &mut self.out);
        self.flush_with(fds)
    }

    /// Sends the queued messages.
    ///
    /// # Errors
    /// Returns an I/O error if writing queued bytes fails.
    pub fn flush(&mut self) -> io::Result<()> {
        self.flush_with(&[])
    }

    fn flush_with(&mut self, mut fds: &[BorrowedFd<'_>]) -> io::Result<()> {
        let mut sent = 0;
        while sent < self.out.len() {
            sent += transmit(&self.stream, &self.out[sent..], fds, SendFlags::empty())?;
            fds = &[];
        }
        self.out.clear();
        Ok(())
    }

    /// Waits for the next message. `None` if the other side closed the connection.
    ///
    /// # Errors
    /// `InvalidData` for anything that is not a message of type `T`, `UnexpectedEof` if the
    /// connection ends within a message.
    pub fn recv<T: DeserializeOwned>(&mut self) -> io::Result<Option<T>> {
        loop {
            if let Some(msg) = self.inbox.next()? {
                return Ok(Some(msg));
            }
            let want = self.inbox.missing()?.max(CHUNK);
            let flags = RecvFlags::empty();
            if !receive(&self.stream, &mut self.inbox, &mut self.fds, want, flags)? {
                return if self.inbox.take_rest().is_empty() {
                    Ok(None)
                } else {
                    Err(io::ErrorKind::UnexpectedEof.into())
                };
            }
        }
    }

    /// Descriptors received so far and not yet taken.
    pub fn take_fds(&mut self) -> Vec<OwnedFd> {
        self.fds.drain(..).collect()
    }
}

// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=internal connection flags (fresh, vouched, guest) tracking peer vouch state
/// The non-blocking end of a connection, for event loops.
#[derive(Debug)]
pub struct Endpoint {
    stream: UnixStream,
    cred: Cred,
    /// Nothing was received yet, so a vouch may follow.
    fresh: bool,
    vouched: bool,
    guest: bool,
    inbox: Inbox,
    fds_in: VecDeque<OwnedFd>,
    /// Encoded frames. Descriptors go with the first byte of their entry.
    out: VecDeque<(Vec<u8>, Vec<OwnedFd>)>,
    /// Bytes of the first entry that were sent already.
    sent: usize,
    queued: usize,
}

impl Endpoint {
    /// Wraps a connected stream and switches it to non-blocking mode.
    ///
    /// # Errors
    /// Returns an I/O error if setting non-blocking mode or querying peer credentials fails.
    pub fn new(stream: UnixStream) -> io::Result<Self> {
        stream.set_nonblocking(true)?;
        Ok(Self {
            cred: peer_cred(&stream)?,
            fresh: true,
            vouched: false,
            guest: false,
            stream,
            inbox: Inbox::default(),
            fds_in: VecDeque::new(),
            out: VecDeque::new(),
            sent: 0,
            queued: 0,
        })
    }

    /// Wraps a stream of which `received` was read before, with descriptors that came along.
    /// For connections passed on by another process.
    ///
    /// # Errors
    /// Returns an I/O error if setting non-blocking mode or querying peer credentials fails.
    pub fn resume(stream: UnixStream, received: &[u8], fds: Vec<OwnedFd>) -> io::Result<Self> {
        let mut end = Self::new(stream)?;
        end.inbox.put_back(received);
        // Whoever passed the connection on has already looked at its beginning.
        end.fresh = false;
        end.fds_in.extend(fds);
        Ok(end)
    }

    /// Gives the connection up for another process to resume. Queued output must have been
    /// flushed.
    #[must_use]
    pub fn into_parts(mut self) -> (UnixStream, Vec<u8>, Vec<OwnedFd>) {
        debug_assert!(self.out.is_empty());
        let rest = self.inbox.take_rest();
        (self.stream, rest, self.fds_in.into())
    }

    /// Who is at the other end: the process that connected, or whoever it vouched for. A
    /// vouch comes first on a connection, so ask after the first [`Self::fill`].
    #[must_use]
    pub const fn cred(&self) -> &Cred {
        &self.cred
    }

    /// True if the connection comes from another host through a tunnel.
    #[must_use]
    pub const fn is_vouched(&self) -> bool {
        self.vouched
    }

    /// True if it comes from another cluster. A guest has no rights beyond those of the user it
    /// was matched with, whose id is `u32::MAX` if there is no such user here.
    #[must_use]
    pub const fn is_guest(&self) -> bool {
        self.guest
    }

    /// Accepts a vouch at the beginning of the connection, but only from root or from our own
    /// user. Returns false if more bytes are needed to tell.
    fn check_vouch(&mut self) -> io::Result<bool> {
        let Some(len) = self.inbox.peek_len() else {
            return Ok(false);
        };
        if len & VOUCH != 0 {
            let own = rustix::process::geteuid().as_raw();
            if self.cred.uid != 0 && self.cred.uid != own {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            let Some(vouch) = self.inbox.take_masked::<Vouch>(VOUCH)? else {
                return Ok(false);
            };
            self.cred = vouch.cred;
            self.guest = vouch.guest;
            self.vouched = true;
        }
        self.fresh = false;
        Ok(true)
    }

    /// True for root and our own user, who are taken at their word about sizes.
    fn trusted(&self) -> bool {
        let uid = self.cred.uid;
        !self.guest && (uid == 0 || uid == rustix::process::geteuid().as_raw())
    }

    /// Reads what has arrived, up to a few megabytes. Returns false once the other side has
    /// closed; the messages received before can still be taken.
    ///
    /// # Errors
    /// `InvalidData` if someone we do not trust announces a message longer than any it could
    /// mean, or passes more descriptors than come with one.
    pub fn fill(&mut self) -> io::Result<bool> {
        self.fill_up_to(FILL)
    }

    /// [`Self::fill`] that stops after about `limit` bytes, so that a sender that never
    /// pauses cannot keep an event loop to itself. What is left stays readable.
    ///
    /// # Errors
    /// Returns `InvalidData` if an untrusted peer exceeds frame or descriptor limits,
    /// `PermissionDenied` on an unauthorized vouch, or any underlying socket error.
    pub fn fill_up_to(&mut self, limit: usize) -> io::Result<bool> {
        let until = self.inbox.buffered().saturating_add(limit);
        loop {
            let more = if self.fresh && !self.check_vouch()? {
                0
            } else {
                self.inbox.missing()?
            };
            // Who we do not trust can make us hold neither much memory nor many descriptors.
            let trusted = self.trusted();
            let announced = self.inbox.peek_len().map_or(0, |n| n as usize);
            if !trusted && (announced > USER_FRAME || self.fds_in.len() > MAX_FDS) {
                let why = "sends more than it may";
                return Err(io::Error::new(io::ErrorKind::InvalidData, why));
            }
            if self.inbox.buffered() >= until || (!trusted && self.inbox.buffered() >= USER_HELD) {
                return Ok(true);
            }
            let want = more.clamp(CHUNK, 4 << 20);
            let flags = RecvFlags::DONTWAIT;
            match receive(&self.stream, &mut self.inbox, &mut self.fds_in, want, flags) {
                Ok(true) => {}
                Ok(false) | Err(Errno::CONNRESET) => return Ok(false),
                Err(Errno::AGAIN) => return Ok(true),
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Bytes received and not yet taken as messages.
    #[must_use]
    pub fn buffered(&self) -> usize {
        self.inbox.buffered()
    }

    /// Takes the next complete message, if there is one.
    ///
    /// # Errors
    /// Returns a [`WireError`] if the next frame exceeds `MAX_FRAME` or cannot be decoded as `T`.
    pub fn take<T: DeserializeOwned>(&mut self) -> Result<Option<T>, WireError> {
        self.inbox.next()
    }

    /// Takes the next complete message, if there is one, but decodes only the value it begins
    /// with. For messages of other versions.
    ///
    /// # Errors
    /// Returns a [`WireError`] if the next frame exceeds `MAX_FRAME` or its prefix cannot be decoded as `T`.
    pub fn take_start<T: DeserializeOwned>(&mut self) -> Result<Option<T>, WireError> {
        self.inbox.next_start()
    }

    /// Descriptors received so far and not yet taken.
    pub fn take_fds(&mut self) -> Vec<OwnedFd> {
        self.fds_in.drain(..).collect()
    }

    /// Queues a message.
    pub fn queue<T: Serialize + ?Sized>(&mut self, msg: &T) {
        self.queue_with(msg, Vec::new());
    }

    /// Queues a message together with descriptors.
    pub fn queue_with<T: Serialize + ?Sized>(&mut self, msg: &T, fds: Vec<OwnedFd>) {
        let mut frame = match self.out.back_mut() {
            // Small messages share a buffer, unless descriptors mark a boundary.
            Some((buf, _)) if fds.is_empty() && buf.len() < CHUNK => std::mem::take(buf),
            _ => {
                self.out.push_back((Vec::new(), fds));
                Vec::new()
            }
        };
        let before = frame.len();
        encode(msg, &mut frame);
        self.queued += frame.len() - before;
        if let Some(last) = self.out.back_mut() {
            last.0 = frame;
        }
    }

    /// Queues bytes that are already frames.
    pub fn queue_frames(&mut self, frames: Vec<u8>) {
        self.queued += frames.len();
        self.out.push_back((frames, Vec::new()));
    }

    /// Bytes waiting to be sent.
    #[must_use]
    pub const fn backlog(&self) -> usize {
        self.queued
    }

    /// Sends as much as the socket takes. Returns true if nothing is left. If not, the caller
    /// waits until the socket is writable and calls again.
    ///
    /// # Errors
    /// Returns an I/O error other than `WouldBlock` if transmitting queued bytes or descriptors fails.
    pub fn flush(&mut self) -> io::Result<bool> {
        while let Some((buf, fds)) = self.out.front_mut() {
            let borrowed: Vec<BorrowedFd<'_>> = fds.iter().map(AsFd::as_fd).collect();
            match transmit(
                &self.stream,
                &buf[self.sent..],
                &borrowed,
                SendFlags::DONTWAIT,
            ) {
                Ok(n) => {
                    fds.clear();
                    self.sent += n;
                    self.queued -= n;
                }
                Err(Errno::AGAIN) => return Ok(false),
                Err(e) => return Err(e.into()),
            }
            if self.sent == buf.len() {
                self.out.pop_front();
                self.sent = 0;
            }
        }
        Ok(true)
    }
}

impl AsFd for Endpoint {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.stream.as_fd()
    }
}

/// A listening socket whose file has no more rights than `mode` from the moment it is there,
/// so that a socket for one user is never open to others and needs no change after: the gate's
/// directory may be written to from inside a container, where a change that follows the path
/// could be turned on any file of the user.
#[cfg(target_os = "linux")]
fn listen_at(path: &Path, mode: u32) -> io::Result<UnixListener> {
    use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType};
    let socket = rustix::net::socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC,
        None,
    )?;
    // The file gets the mode of the socket, less the umask.
    rustix::fs::fchmod(&socket, rustix::fs::Mode::from_raw_mode(mode))?;
    rustix::net::bind(&socket, &SocketAddrUnix::new(path)?)?;
    // As many as the kernel allows, which the standard library asks for too.
    rustix::net::listen(&socket, -1)?;
    Ok(UnixListener::from(socket))
}

/// The same on macOS, which makes no socket closed to children in one step and gives a socket
/// no rights before it has a file. Nobody can connect before it listens, and by then the file
/// has its mode, set without following a link that somebody may have put in its place.
#[cfg(target_os = "macos")]
fn listen_at(path: &Path, mode: u32) -> io::Result<UnixListener> {
    use rustix::fs::{AtFlags, CWD, Mode, chmodat};
    use rustix::io::{FdFlags, fcntl_setfd};
    use rustix::net::{AddressFamily, SocketAddrUnix, SocketType};
    let socket = rustix::net::socket(AddressFamily::UNIX, SocketType::STREAM, None)?;
    fcntl_setfd(&socket, FdFlags::CLOEXEC)?;
    rustix::net::bind(&socket, &SocketAddrUnix::new(path)?)?;
    let mode = Mode::from_raw_mode(mode as _);
    chmodat(CWD, path, mode, AtFlags::SYMLINK_NOFOLLOW)?;
    rustix::net::listen(&socket, -1)?;
    Ok(UnixListener::from(socket))
}

/// A socket that others connect to.
#[derive(Debug)]
pub struct Listener(UnixListener);

impl Listener {
    /// Creates the socket, replacing one that an earlier daemon left behind. That happens in
    /// one step: a client finds the old one, which refuses it, or the new one ready for use.
    ///
    /// # Errors
    /// `AddrInUse` if a live process listens there, `PermissionDenied` if the directory lets
    /// others put a socket of their own in its place.
    pub fn bind(path: &Path, mode: u32) -> io::Result<Self> {
        use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
        let dir = path.parent().filter(|p| !p.as_os_str().is_empty());
        let meta = std::fs::metadata(dir.unwrap_or_else(|| Path::new(".")))?;
        let own = rustix::process::geteuid().as_raw();
        if (meta.uid() != own && meta.uid() != 0) || meta.mode() & 0o002 != 0 {
            let why = "the directory belongs to another user or can be written to by anyone";
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, why));
        }
        if UnixStream::connect(path).is_ok() {
            return Err(io::ErrorKind::AddrInUse.into());
        }
        let new = path.with_extension("new");
        match std::fs::remove_file(&new) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        let listener = listen_at(&new, mode)?;
        // Others, whom the umask keeps from a socket meant for them: only in a directory that
        // is ours, since the path may mean something else by now in one that others write to.
        let made = std::fs::symlink_metadata(&new)?;
        if made.permissions().mode() & 0o777 != mode {
            if !made.file_type().is_socket() {
                let why = "something else has taken the place of the socket";
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, why));
            }
            std::fs::set_permissions(&new, std::fs::Permissions::from_mode(mode))?;
        }
        listener.set_nonblocking(true)?;
        std::fs::rename(&new, path)?;
        Ok(Self(listener))
    }

    /// Where the socket was made. It may have another extension than it has now.
    pub(crate) fn path(&self) -> Option<PathBuf> {
        let address = self.0.local_addr().ok()?;
        address.as_pathname().map(Path::to_path_buf)
    }

    /// Accepts one connection if there is one.
    ///
    /// # Errors
    /// Returns an I/O error other than `WouldBlock` if accepting or wrapping the connection fails.
    pub fn accept(&self) -> io::Result<Option<Endpoint>> {
        match self.0.accept() {
            Ok((stream, _)) => Endpoint::new(stream).map(Some),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(e) => Err(e),
        }
    }
}

impl From<Listener> for OwnedFd {
    fn from(listener: Listener) -> Self {
        listener.0.into()
    }
}

/// For a listener that another process has bound and passed on.
impl From<OwnedFd> for Listener {
    fn from(fd: OwnedFd) -> Self {
        Self(fd.into())
    }
}

impl AsFd for Listener {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

#[cfg(test)]
mod tests;
