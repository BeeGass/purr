// GUARDRAIL-ALLOW(DESIGN-PARSE-DONT-VALIDATE): owner=API-DESIGN reason=adjacent methods check emptiness on distinct byte buffers, fd slices, and paths
//! Connections over unix sockets.

use std::collections::VecDeque;
use std::io::{self, IoSlice, IoSliceMut};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use purr_core::spec::Cred;
use rustix::io::Errno;
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::wire::{Inbox, WireError, encode, encode_within};

/// Byte width of the little-endian frame length prefix produced by `wire`.
const FRAME_HEADER: usize = 4;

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

/// Encoded bytes waiting to be written to a socket.
#[derive(Debug)]
enum OutBuf {
    /// Exclusively owned bytes; small messages may coalesce into this buffer.
    Owned(Vec<u8>),
    /// Immutable shared frame (such as a cached reply fanned out to many readers).
    Shared(Arc<[u8]>),
}

impl OutBuf {
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Owned(buf) => buf.as_slice(),
            Self::Shared(buf) => buf.as_ref(),
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Owned(buf) => buf.len(),
            Self::Shared(buf) => buf.len(),
        }
    }
}

/// One queued output entry. Descriptors go with byte `0` of `buf`.
#[derive(Debug)]
struct OutEntry {
    buf: OutBuf,
    fds: Vec<OwnedFd>,
}

impl OutEntry {
    const fn owned(buf: Vec<u8>, fds: Vec<OwnedFd>) -> Self {
        Self {
            buf: OutBuf::Owned(buf),
            fds,
        }
    }

    const fn shared(buf: Arc<[u8]>) -> Self {
        Self {
            buf: OutBuf::Shared(buf),
            fds: Vec::new(),
        }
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
    /// Normal encoded frames. Descriptors go with the first byte of their entry.
    out: VecDeque<OutEntry>,
    /// Bytes of the first normal entry that were sent already.
    sent: usize,
    /// Unsent bytes in `out`.
    queued: usize,
    /// Urgent control frames drained ahead of unsent normal entries.
    urgent: VecDeque<OutEntry>,
    /// Bytes of the first urgent entry that were sent already.
    urgent_sent: usize,
    /// Unsent bytes in `urgent`.
    urgent_queued: usize,
}

impl Endpoint {
    /// Reserved headroom above a caller's soft backlog limit for urgent control frames
    /// (for example, `CtlMsg::End { cause: EndCause::ScopeEnded }`).
    pub const URGENT_HEADROOM: usize = 1 << 20;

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
            urgent: VecDeque::new(),
            urgent_sent: 0,
            urgent_queued: 0,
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
        debug_assert!(self.out.is_empty() && self.urgent.is_empty());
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
        Self::encode_into_lane(&mut self.out, self.sent, &mut self.queued, msg, fds);
    }

    /// Queues bytes that are already frames. Empty buffers are ignored.
    pub fn queue_frames(&mut self, frames: Vec<u8>) {
        if frames.is_empty() {
            return;
        }
        self.queued = self.queued.saturating_add(frames.len());
        self.out.push_back(OutEntry::owned(frames, Vec::new()));
    }

    /// Queues a pre-encoded shared frame without copying its bytes.
    ///
    /// Multiple endpoints can hold clones of the same `Arc<[u8]>` while each tracks its own
    /// write offset independently during partial flushes. Empty slices are ignored.
    pub fn queue_shared(&mut self, frame: Arc<[u8]>) {
        if frame.is_empty() {
            return;
        }
        self.queued = self.queued.saturating_add(frame.len());
        self.out.push_back(OutEntry::shared(frame));
    }

    /// Encodes and queues an urgent control frame without applying a headroom bound.
    ///
    /// Prefer [`Self::queue_urgent_within`] when enforcing a soft backlog limit plus
    /// [`Self::URGENT_HEADROOM`].
    ///
    /// **Ordering invariant:** Urgent frames bypass unsent entries in the normal queue (once any
    /// already-partially-written entry finishes). Callers **must** enforce same-`Run` ordering
    /// against unsent launches before calling this method — never queue a cancellation
    /// (`CtlMsg::End { cause: EndCause::ScopeEnded }`) on the urgent lane ahead of an unsent
    /// `CtlMsg::Launch` for the same `Run`. Queueing a cancel ahead of its own launch lets the
    /// node discard the cancel as unknown and then start the run anyway.
    pub fn queue_urgent<T: Serialize + ?Sized>(&mut self, msg: &T) {
        Self::encode_into_lane(
            &mut self.urgent,
            self.urgent_sent,
            &mut self.urgent_queued,
            msg,
            Vec::new(),
        );
    }

    /// Encodes and queues an urgent control frame only if the total backlog after queueing fits
    /// within `soft_limit + Self::URGENT_HEADROOM`. Returns `false` without queueing anything
    /// if there is insufficient headroom.
    ///
    /// **Ordering invariant:** Urgent frames bypass unsent entries in the normal queue (once any
    /// already-partially-written entry finishes). Callers **must** enforce same-`Run` ordering
    /// against unsent launches before calling this method — never queue a cancellation
    /// (`CtlMsg::End { cause: EndCause::ScopeEnded }`) on the urgent lane ahead of an unsent
    /// `CtlMsg::Launch` for the same `Run`. Queueing a cancel ahead of its own launch lets the
    /// node discard the cancel as unknown and then start the run anyway.
    #[must_use]
    pub fn queue_urgent_within<T: Serialize + ?Sized>(
        &mut self,
        msg: &T,
        soft_limit: usize,
    ) -> bool {
        let hard_limit = soft_limit.saturating_add(Self::URGENT_HEADROOM);
        let remaining = hard_limit.saturating_sub(self.backlog());
        let Some(max_payload) = remaining.checked_sub(FRAME_HEADER) else {
            return false;
        };
        let mut frame = Vec::new();
        if !encode_within(msg, &mut frame, max_payload) {
            return false;
        }
        debug_assert!(frame.len() <= remaining);
        Self::push_owned_bytes(
            &mut self.urgent,
            self.urgent_sent,
            &mut self.urgent_queued,
            frame,
        );
        true
    }

    /// True if one or more urgent frames are waiting to be flushed.
    #[must_use]
    pub fn has_urgent(&self) -> bool {
        !self.urgent.is_empty()
    }

    /// Unsent bytes waiting in the urgent lane.
    #[must_use]
    pub const fn urgent_backlog(&self) -> usize {
        self.urgent_queued
    }

    /// Bytes waiting to be sent across both urgent and normal lanes.
    #[must_use]
    pub const fn backlog(&self) -> usize {
        self.queued.saturating_add(self.urgent_queued)
    }

    /// Sends as much as the socket takes. Returns true if nothing is left in either the urgent
    /// or normal lane. If not, the caller waits until the socket is writable and calls again.
    ///
    /// Complete frames from the urgent lane are sent ahead of unsent normal entries. Once a
    /// normal (or urgent) entry has been partially written to the socket, that entry finishes
    /// before switching lanes, so wire frame boundaries are never split.
    ///
    /// # Errors
    /// Returns an I/O error other than `WouldBlock` if transmitting queued bytes or descriptors
    /// fails, or `WriteZero` if the socket accepts zero bytes for a non-empty buffer.
    pub fn flush(&mut self) -> io::Result<bool> {
        loop {
            let use_urgent = self.urgent_sent > 0 || (self.sent == 0 && !self.urgent.is_empty());
            let (queue, offset, queued) = if use_urgent {
                (
                    &mut self.urgent,
                    &mut self.urgent_sent,
                    &mut self.urgent_queued,
                )
            } else if !self.out.is_empty() {
                (&mut self.out, &mut self.sent, &mut self.queued)
            } else {
                return Ok(true);
            };
            let Some(entry) = queue.front_mut() else {
                return Ok(true);
            };
            let Some(rest) = entry.buf.as_slice().get(*offset..) else {
                queue.pop_front();
                *offset = 0;
                continue;
            };
            if rest.is_empty() {
                queue.pop_front();
                *offset = 0;
                continue;
            }
            let borrowed: Vec<BorrowedFd<'_>> = entry.fds.iter().map(AsFd::as_fd).collect();
            match transmit(&self.stream, rest, &borrowed, SendFlags::DONTWAIT) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => {
                    let advanced = n.min(rest.len());
                    entry.fds.clear();
                    *offset = offset.saturating_add(advanced);
                    *queued = queued.saturating_sub(advanced);
                }
                Err(Errno::AGAIN) => return Ok(false),
                Err(e) => return Err(e.into()),
            }
            if *offset == entry.buf.len() {
                queue.pop_front();
                *offset = 0;
            }
        }
    }

    fn encode_into_lane<T: Serialize + ?Sized>(
        queue: &mut VecDeque<OutEntry>,
        sent: usize,
        queued: &mut usize,
        msg: &T,
        fds: Vec<OwnedFd>,
    ) {
        let can_coalesce = fds.is_empty() && !(queue.len() == 1 && sent > 0);
        let mut frame = match queue.back_mut() {
            // Small messages share a buffer, unless descriptors mark a boundary, the back entry
            // is immutable shared storage, or the sole entry is already mid-transmission (so
            // urgent frames can interleave once the current write finishes).
            Some(OutEntry {
                buf: OutBuf::Owned(buf),
                ..
            }) if can_coalesce && buf.len() < CHUNK => std::mem::take(buf),
            _ => {
                queue.push_back(OutEntry::owned(Vec::new(), fds));
                Vec::new()
            }
        };
        let before = frame.len();
        encode(msg, &mut frame);
        *queued = queued.saturating_add(frame.len().saturating_sub(before));
        if let Some(last) = queue.back_mut() {
            last.buf = OutBuf::Owned(frame);
        }
    }

    fn push_owned_bytes(
        queue: &mut VecDeque<OutEntry>,
        sent: usize,
        queued: &mut usize,
        bytes: Vec<u8>,
    ) {
        if bytes.is_empty() {
            return;
        }
        let added = bytes.len();
        let can_coalesce = !(queue.len() == 1 && sent > 0);
        match queue.back_mut() {
            Some(OutEntry {
                buf: OutBuf::Owned(buf),
                ..
            }) if can_coalesce && buf.len() < CHUNK && buf.len().saturating_add(added) <= CHUNK => {
                buf.extend_from_slice(&bytes);
            }
            _ => {
                queue.push_back(OutEntry::owned(bytes, Vec::new()));
            }
        }
        *queued = queued.saturating_add(added);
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

#[cfg(test)]
mod queue_tests {
    use super::*;

    const PARTIAL_FRAME_LEN: usize = 2 << 20;

    fn test_err(msg: &'static str) -> io::Error {
        io::Error::other(msg)
    }

    fn small_buffer_pair() -> io::Result<(Endpoint, Conn)> {
        let (a, b) = UnixStream::pair()?;
        rustix::net::sockopt::set_socket_send_buffer_size(&a, CHUNK)?;
        rustix::net::sockopt::set_socket_recv_buffer_size(&b, CHUNK)?;
        Ok((Endpoint::new(a)?, Conn::new(b)))
    }

    fn encoded_frame<T: Serialize + ?Sized>(msg: &T) -> Vec<u8> {
        let mut buf = Vec::new();
        encode(msg, &mut buf);
        buf
    }

    fn flush_until_done(end: &mut Endpoint) -> io::Result<()> {
        while !end.flush()? {
            std::thread::yield_now();
        }
        Ok(())
    }

    fn recv_expected<T: DeserializeOwned>(conn: &mut Conn) -> io::Result<T> {
        conn.recv::<T>()?
            .ok_or_else(|| test_err("unexpected EOF before expected frame"))
    }

    #[test]
    fn shared_frame_is_zero_copy_and_survives_partial_writes_independently() -> io::Result<()> {
        let payload = vec![0x42_u8; PARTIAL_FRAME_LEN];
        let shared: Arc<[u8]> = Arc::from(encoded_frame(&payload));
        let (mut end1, mut reader1) = small_buffer_pair()?;
        let (mut end2, mut reader2) = small_buffer_pair()?;

        end1.queue_shared(Arc::clone(&shared));
        end2.queue_shared(Arc::clone(&shared));
        assert_eq!(Arc::strong_count(&shared), 3);
        assert_eq!(end1.backlog(), shared.len());
        assert_eq!(end2.backlog(), shared.len());
        assert_eq!(end1.urgent_backlog(), 0);
        assert!(!end1.has_urgent());

        assert!(!end1.flush()?);
        assert!(end1.sent > 0 && end1.sent < shared.len());
        assert_eq!(end1.backlog(), shared.len() - end1.sent);
        assert_eq!(end2.sent, 0);
        assert_eq!(end2.backlog(), shared.len());

        let (got1, got2) = std::thread::scope(|scope| -> io::Result<(Vec<u8>, Vec<u8>)> {
            let t1 = scope.spawn(move || recv_expected::<Vec<u8>>(&mut reader1));
            let t2 = scope.spawn(move || recv_expected::<Vec<u8>>(&mut reader2));
            flush_until_done(&mut end1)?;
            flush_until_done(&mut end2)?;
            let r1 = t1.join().map_err(|_| test_err("reader 1 panicked"))??;
            let r2 = t2.join().map_err(|_| test_err("reader 2 panicked"))??;
            Ok((r1, r2))
        })?;

        assert_eq!(end1.backlog(), 0);
        assert_eq!(end2.backlog(), 0);
        assert_eq!(Arc::strong_count(&shared), 1);
        assert_eq!(got1, payload);
        assert_eq!(got2, payload);
        Ok(())
    }

    #[test]
    fn shared_frame_empty_is_ignored_and_preserves_owned_separation() -> io::Result<()> {
        let (a, b) = UnixStream::pair()?;
        let mut end = Endpoint::new(a)?;
        let mut reader = Conn::new(b);

        end.queue_shared(Arc::from(Vec::<u8>::new()));
        assert_eq!(end.backlog(), 0);
        assert!(end.out.is_empty());

        let before = encoded_frame(&"before");
        let middle: Arc<[u8]> = Arc::from(encoded_frame(&"middle"));
        let after = encoded_frame(&"after");

        end.queue(&"before");
        end.queue_shared(Arc::clone(&middle));
        end.queue(&"after");

        assert_eq!(end.out.len(), 3);
        assert_eq!(end.backlog(), before.len() + middle.len() + after.len());
        assert!(end.flush()?);
        assert_eq!(end.backlog(), 0);

        assert_eq!(recv_expected::<String>(&mut reader)?, "before");
        assert_eq!(recv_expected::<String>(&mut reader)?, "middle");
        assert_eq!(recv_expected::<String>(&mut reader)?, "after");
        Ok(())
    }

    #[test]
    fn urgent_frame_bypasses_unsent_normal_entries() -> io::Result<()> {
        let (a, b) = UnixStream::pair()?;
        let mut end = Endpoint::new(a)?;
        let mut reader = Conn::new(b);

        let n1 = encoded_frame(&"normal-1");
        let n2 = encoded_frame(&"normal-2");
        let u1 = encoded_frame(&"urgent-1");
        let u2 = encoded_frame(&"urgent-2");

        end.queue(&"normal-1");
        end.queue(&"normal-2");
        assert!(!end.has_urgent());
        assert_eq!(end.urgent_backlog(), 0);
        assert_eq!(end.backlog(), n1.len() + n2.len());

        end.queue_urgent(&"urgent-1");
        end.queue_urgent(&"urgent-2");
        assert!(end.has_urgent());
        assert_eq!(end.urgent.len(), 1);
        assert_eq!(end.urgent_backlog(), u1.len() + u2.len());
        assert_eq!(end.backlog(), n1.len() + n2.len() + u1.len() + u2.len());

        assert!(end.flush()?);
        assert!(!end.has_urgent());
        assert_eq!(end.urgent_backlog(), 0);
        assert_eq!(end.backlog(), 0);

        assert_eq!(recv_expected::<String>(&mut reader)?, "urgent-1");
        assert_eq!(recv_expected::<String>(&mut reader)?, "urgent-2");
        assert_eq!(recv_expected::<String>(&mut reader)?, "normal-1");
        assert_eq!(recv_expected::<String>(&mut reader)?, "normal-2");
        Ok(())
    }

    #[test]
    fn urgent_frame_does_not_split_partially_written_normal_entry() -> io::Result<()> {
        let (mut end, mut reader) = small_buffer_pair()?;
        let big = vec![0x5a_u8; PARTIAL_FRAME_LEN];
        let big_frame_len = encoded_frame(&big).len();
        let tail_len = encoded_frame(&"tail").len();
        let tail2_len = encoded_frame(&"tail-2").len();
        let urgent_len = encoded_frame(&"urgent").len();

        end.queue(&big);
        end.queue(&"tail");
        assert_eq!(end.out.len(), 2);

        assert!(!end.flush()?);
        assert!(end.sent > 0 && end.sent < big_frame_len);
        let remaining_big = big_frame_len - end.sent;
        assert_eq!(end.backlog(), remaining_big + tail_len);

        end.queue_urgent(&"urgent");
        end.queue(&"tail-2");
        assert_eq!(end.out.len(), 2);
        assert!(end.has_urgent());
        assert_eq!(end.urgent_backlog(), urgent_len);
        assert_eq!(
            end.backlog(),
            remaining_big + tail_len + tail2_len + urgent_len
        );

        let (got_big, got_urgent, got_tail, got_tail2) =
            std::thread::scope(|scope| -> io::Result<(Vec<u8>, String, String, String)> {
                let t = scope.spawn(move || {
                    let b = recv_expected::<Vec<u8>>(&mut reader)?;
                    let u = recv_expected::<String>(&mut reader)?;
                    let s1 = recv_expected::<String>(&mut reader)?;
                    let s2 = recv_expected::<String>(&mut reader)?;
                    Ok((b, u, s1, s2))
                });
                flush_until_done(&mut end)?;
                t.join().map_err(|_| test_err("reader panicked"))?
            })?;

        assert_eq!(end.backlog(), 0);
        assert_eq!(end.urgent_backlog(), 0);
        assert!(!end.has_urgent());
        assert_eq!(got_big, big);
        assert_eq!(got_urgent, "urgent");
        assert_eq!(got_tail, "tail");
        assert_eq!(got_tail2, "tail-2");
        Ok(())
    }

    #[test]
    fn urgent_partial_write_finishes_before_normal_entry() -> io::Result<()> {
        let (mut end, mut reader) = small_buffer_pair()?;
        let urgent_big = vec![0xa5_u8; PARTIAL_FRAME_LEN];
        let urgent_big_len = encoded_frame(&urgent_big).len();
        let urgent_second_len = encoded_frame(&"urgent-second").len();
        let normal_len = encoded_frame(&"normal-after").len();

        end.queue(&"normal-after");
        end.queue_urgent(&urgent_big);
        end.queue_urgent(&"urgent-second");

        assert!(!end.flush()?);
        assert!(end.urgent_sent > 0 && end.urgent_sent < urgent_big_len);
        assert_eq!(end.sent, 0);
        assert!(end.has_urgent());
        assert_eq!(
            end.urgent_backlog(),
            urgent_big_len - end.urgent_sent + urgent_second_len
        );
        assert_eq!(end.backlog(), end.urgent_backlog() + normal_len);

        let (got_big, got_second, got_normal) =
            std::thread::scope(|scope| -> io::Result<(Vec<u8>, String, String)> {
                let t = scope.spawn(move || {
                    let b = recv_expected::<Vec<u8>>(&mut reader)?;
                    let u2 = recv_expected::<String>(&mut reader)?;
                    let n = recv_expected::<String>(&mut reader)?;
                    Ok((b, u2, n))
                });
                flush_until_done(&mut end)?;
                t.join().map_err(|_| test_err("reader panicked"))?
            })?;

        assert_eq!(end.backlog(), 0);
        assert_eq!(end.urgent_backlog(), 0);
        assert!(!end.has_urgent());
        assert_eq!(got_big, urgent_big);
        assert_eq!(got_second, "urgent-second");
        assert_eq!(got_normal, "normal-after");
        Ok(())
    }

    #[test]
    fn urgent_headroom_allows_above_soft_limit_and_refuses_overflow() -> io::Result<()> {
        assert_eq!(encoded_frame(&()).len(), FRAME_HEADER);

        let (a, _b) = UnixStream::pair()?;
        let mut end = Endpoint::new(a)?;
        let soft_limit = 256;
        let msg = "cancel";
        let msg_frame_len = encoded_frame(&msg).len();

        end.queue_frames(vec![0_u8; soft_limit]);
        assert_eq!(end.backlog(), soft_limit);
        assert!(end.queue_urgent_within(&msg, soft_limit));
        assert_eq!(end.urgent_backlog(), msg_frame_len);
        assert_eq!(end.backlog(), soft_limit + msg_frame_len);

        let (a2, _b2) = UnixStream::pair()?;
        let mut exact = Endpoint::new(a2)?;
        let filler = soft_limit + Endpoint::URGENT_HEADROOM - msg_frame_len;
        exact.queue_frames(vec![0_u8; filler]);
        assert!(!exact.queue_urgent_within(&"cancel!", soft_limit));
        assert_eq!(exact.urgent_backlog(), 0);
        assert_eq!(exact.backlog(), filler);
        assert!(exact.queue_urgent_within(&msg, soft_limit));
        assert_eq!(exact.urgent_backlog(), msg_frame_len);
        assert_eq!(exact.backlog(), soft_limit + Endpoint::URGENT_HEADROOM);
        assert!(!exact.queue_urgent_within(&(), soft_limit));
        assert_eq!(exact.urgent_backlog(), msg_frame_len);
        assert_eq!(exact.backlog(), soft_limit + Endpoint::URGENT_HEADROOM);

        let (a3, _b3) = UnixStream::pair()?;
        let mut short_header = Endpoint::new(a3)?;
        let near_full = soft_limit + Endpoint::URGENT_HEADROOM - (FRAME_HEADER - 1);
        short_header.queue_frames(vec![0_u8; near_full]);
        assert!(!short_header.queue_urgent_within(&(), soft_limit));
        assert_eq!(short_header.urgent_backlog(), 0);
        assert_eq!(short_header.backlog(), near_full);

        let (a4, _b4) = UnixStream::pair()?;
        let mut max_limit = Endpoint::new(a4)?;
        assert!(max_limit.queue_urgent_within(&msg, usize::MAX));
        assert_eq!(max_limit.urgent_backlog(), msg_frame_len);
        Ok(())
    }

    #[test]
    fn small_message_does_not_coalesce_into_mid_write_sole_entry() -> io::Result<()> {
        let (a, _b) = UnixStream::pair()?;
        let mut end = Endpoint::new(a)?;
        let first_len = encoded_frame(&"first").len();
        let second_len = encoded_frame(&"second").len();

        end.queue(&"first");
        assert_eq!(end.out.len(), 1);
        end.sent = 1;
        end.queued = first_len - 1;

        end.queue(&"second");
        assert_eq!(end.out.len(), 2);
        assert_eq!(end.backlog(), first_len - 1 + second_len);
        Ok(())
    }
}
