//! One connection on its way between a local socket and another host.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use purr_core::spec::Cred;
use purr_sys::user;
use rustix::net::sockopt;
use serde::{Deserialize, Serialize};
use snow::{HandshakeState, TransportState};

use super::Key;
use crate::conn::{NOBODY, Vouch, vouch_frame};

const PATTERN: &str = "Noise_NNpsk0_25519_ChaChaPoly_BLAKE2s";
/// Mixed into the handshake, so that different versions fail at once instead of misreading.
/// Part of what must not change between versions that are to reach each other.
const PROLOGUE: &[u8] = b"purr tunnel 2";
/// Bytes that encryption adds to a packet.
const TAG: usize = 16;
/// Plain bytes in one packet. A packet must stay below 64 KB.
const PIECE: usize = 32 << 10;
/// A side is not read any further while this much waits to be written to the other one.
const FULL: usize = 1 << 20;
/// How long the other host may take to end the connection after this one has.
const LINGER: Duration = Duration::from_secs(10);
/// Reads in a row whose result nobody wants any more.
const DISCARDS: usize = 16;
/// So many times a silent host is asked whether it is still there.
const QUESTIONS: u32 = 3;

impl Key {
    /// `to` is whom the connection is meant for, as both sides know it.
    pub(super) fn shake(&self, initiator: bool, guest: bool, to: &str) -> io::Result<Shake> {
        let prologue = [PROLOGUE, b"\0", to.as_bytes()].concat();
        let build = || {
            let builder = snow::Builder::new(PATTERN.parse()?)
                .prologue(&prologue)?
                .psk(0, &self.0)?;
            if initiator {
                builder.build_initiator()
            } else {
                builder.build_responder()
            }
        };
        let state = Box::new(build().map_err(broken)?);
        Ok(Shake { state, guest })
    }
}

/// Bytes on their way out.
#[derive(Default)]
struct Queue {
    bufs: VecDeque<Vec<u8>>,
    sent: usize,
    len: usize,
}

impl Queue {
    fn push(&mut self, buf: Vec<u8>) {
        if !buf.is_empty() {
            self.len += buf.len();
            self.bufs.push_back(buf);
        }
    }

    fn write_to(&mut self, mut out: impl Write) -> io::Result<()> {
        while let Some(buf) = self.bufs.front() {
            match out.write(&buf[self.sent..]) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => {
                    self.sent += n;
                    self.len -= n;
                    if self.sent == buf.len() {
                        self.bufs.pop_front();
                        self.sent = 0;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

/// A handshake with one particular key.
pub(super) struct Shake {
    state: Box<HandshakeState>,
    /// The key belongs to another cluster.
    guest: bool,
}

impl Shake {
    /// Generates and frames the initiator's opening `NNpsk0` handshake message off the event loop.
    pub(super) fn opening_packet(&mut self) -> io::Result<Vec<u8>> {
        let mut packet = vec![0; 128];
        let n = self
            .state
            .write_message(&[], &mut packet[2..])
            .map_err(broken)?;
        Ok(frame(packet, n))
    }
}

/// Outbound TCP stream prepared on a connect worker thread along with its initiator handshake.
pub(super) struct PreparedConn {
    pub(super) tcp: TcpStream,
    pub(super) shake: Shake,
    pub(super) opening_packet: Vec<u8>,
}

enum Noise {
    /// One handshake for each key the other side might hold. Its first message tells which.
    Shaking(Vec<Shake>),
    Open(Box<TransportState>),
}

/// First message through an open tunnel: whom the connection belongs to.
#[derive(Serialize, Deserialize)]
pub(super) enum Voucher {
    /// A user of the same cluster.
    Member(Cred),
    /// The name of a user of another cluster.
    Guest(String),
}

/// Ids below this are those of system accounts and services, and this one is nobody's own.
/// Another cluster has no business to be any of them.
const FIRST_USER: u32 = 1000;
const OVERFLOW_UID: u32 = if cfg!(target_os = "macos") {
    u32::MAX - 1
} else {
    65534
};

/// Decides who a connection from another host may be.
pub(super) fn admit(voucher: Voucher, guest: bool) -> io::Result<Vouch> {
    match (voucher, guest) {
        (Voucher::Member(cred), false) => Ok(Vouch { cred, guest }),
        (Voucher::Guest(name), true) => {
            // Root of another cluster is nobody here, and so is a user we do not have. A
            // service's account is often all that stands between a peer and root.
            let user =
                user::by_name(&name).filter(|u| u.uid >= FIRST_USER && u.uid != OVERFLOW_UID);
            let cred = user.map_or(NOBODY, |u| Cred {
                uid: u.uid,
                gid: u.gid,
                groups: user::groups_of(&u),
            });
            Ok(Vouch { cred, guest })
        }
        _ => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the other side claims more than its key allows",
        )),
    }
}

/// One end of a pair as registered with the poller.
#[derive(Default, Clone, Copy, PartialEq)]
pub(super) struct Interest {
    pub(super) read: bool,
    pub(super) write: bool,
}

// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal flags (guest, daemons, crowded, unix_ended, tcp_ended)
/// A connection being carried.
pub(super) struct Pair {
    /// The local end; none until the other host has said for whom it speaks.
    pub(super) unix: Option<UnixStream>,
    /// The remote end; none while connecting.
    pub(super) tcp: Option<TcpStream>,
    noise: Noise,
    /// The other side proved the key of another cluster.
    pub(super) guest: bool,
    /// Carries what daemons and commands say to their controller, and no streams of tasks.
    pub(super) daemons: bool,
    /// How long the other host may be silent until it is taken to be gone.
    pub(super) silence: Duration,
    /// Where a connection from another host came from.
    pub(super) from: Option<IpAddr>,
    /// For whom a seat was taken, for a connection from this host.
    pub(super) seat: Option<u32>,
    /// There is no room for one more guest.
    pub(super) crowded: bool,
    /// Where to connect the local end, for connections from other hosts.
    pub(super) target: Option<PathBuf>,
    /// Encrypted bytes that do not make a packet yet, or wait for a guest to be let in.
    partial: Vec<u8>,
    lookup: Lookup,
    to_tcp: Queue,
    to_unix: Queue,
    /// Whom to vouch for once the handshake is done, and what was read from them already.
    pub(super) first: Option<(Voucher, Vec<u8>)>,
    /// One side has ended: deliver what is queued for the other and stop.
    unix_ended: bool,
    tcp_ended: bool,
    /// Since when nothing more is sent to the other host, which has yet to end the connection.
    lingers: Option<Instant>,
    pub(super) started: Instant,
    pub(super) watched: [Interest; 2],
}

/// Where the looking up of a guest's name stands. Nothing more of theirs is taken until they are
/// let in.
#[derive(Default)]
enum Lookup {
    #[default]
    None,
    /// To be asked for.
    Wanted(String),
    Asked,
}

/// Puts the length in front of `n` encrypted bytes that start at the third byte of `packet`.
fn frame(mut packet: Vec<u8>, n: usize) -> Vec<u8> {
    packet.truncate(2 + n);
    packet[..2].copy_from_slice(&(n as u16).to_be_bytes());
    packet
}

impl Pair {
    pub(super) fn new(shakes: Vec<Shake>, silence: Duration) -> Self {
        Self {
            unix: None,
            tcp: None,
            noise: Noise::Shaking(shakes),
            guest: false,
            daemons: false,
            silence,
            from: None,
            seat: None,
            crowded: false,
            target: None,
            partial: Vec::new(),
            lookup: Lookup::None,
            to_tcp: Queue::default(),
            to_unix: Queue::default(),
            first: None,
            unix_ended: false,
            tcp_ended: false,
            lingers: None,
            started: Instant::now(),
            watched: [Interest::default(); 2],
        }
    }

    pub(super) const fn is_open(&self) -> bool {
        matches!(self.noise, Noise::Open(_)) && self.unix.is_some()
    }

    /// A connection from another host that has not got through yet.
    pub(super) const fn is_stranger(&self) -> bool {
        self.target.is_some() && !self.is_open()
    }

    /// Ends the connection once nothing is left to deliver. True when that is done.
    ///
    /// The other host has to end it too if this one began. Closing a TCP connection on which
    /// something has come that nobody has read destroys what is still under way.
    pub(super) fn wind_up(&mut self) -> bool {
        if self.unix_ended && self.to_tcp.len == 0 && self.lingers.is_none() {
            self.lingers = Some(Instant::now());
            let tcp = self.tcp.as_ref();
            if tcp.is_none_or(|tcp| tcp.shutdown(Shutdown::Write).is_err()) {
                return true;
            }
        }
        self.tcp_ended && (self.unix_ended || self.to_unix.len == 0)
    }

    pub(super) const fn is_lingering(&self) -> bool {
        self.lingers.is_some()
    }

    /// The other host has taken too long to end the connection.
    pub(super) fn has_lingered(&self) -> bool {
        self.lingers.is_some_and(|since| since.elapsed() > LINGER)
    }

    fn seal(&mut self, plain: &[u8]) -> io::Result<()> {
        let Noise::Open(noise) = &mut self.noise else {
            return Err(io::ErrorKind::NotConnected.into());
        };
        for piece in plain.chunks(PIECE) {
            let mut packet = vec![0; 2 + piece.len() + TAG];
            let n = noise.write_message(piece, &mut packet[2..]);
            self.to_tcp.push(frame(packet, n.map_err(broken)?));
        }
        Ok(())
    }

    /// Installs an outbound TCP connection whose opening handshake message was computed on the
    /// connect worker thread, queuing that message for immediate transmission.
    pub(super) fn install_outbound(
        &mut self,
        conn: PreparedConn,
        first: (Voucher, Vec<u8>),
    ) -> io::Result<()> {
        self.first = Some(first);
        self.tcp = Some(conn.tcp);
        self.noise = Noise::Shaking(vec![conn.shake]);
        self.to_tcp.push(conn.opening_packet);
        self.shake()
    }

    /// Sends the next message of the handshake, if it is our turn, and finishes it.
    pub(super) fn shake(&mut self) -> io::Result<()> {
        let Noise::Shaking(shakes) = &mut self.noise else {
            return Ok(());
        };
        // Several candidates are left only while we wait for the first message.
        let [shake] = &mut shakes[..] else {
            return Ok(());
        };
        if shake.state.is_my_turn() && !shake.state.is_handshake_finished() {
            let mut packet = vec![0; 128];
            let n = shake.state.write_message(&[], &mut packet[2..]);
            self.to_tcp.push(frame(packet, n.map_err(broken)?));
        }
        if !shake.state.is_handshake_finished() {
            return Ok(());
        }
        let Some(shake) = shakes.pop() else {
            return Ok(());
        };
        self.guest = shake.guest;
        let open = shake.state.into_transport_mode().map_err(broken)?;
        self.noise = Noise::Open(Box::new(open));
        // TCP counts the time during which the other side takes nothing as well. Whoever
        // reads the output of a task, or a task its input, may take as long as they like, and
        // a guest's connection may be on the way to one.
        if self.daemons
            && !self.guest
            && let Some(tcp) = &self.tcp
        {
            limit_unanswered(tcp, self.silence)?;
        }
        // The entering side starts by saying whom it speaks for.
        if let Some((voucher, received)) = self.first.take() {
            let voucher = crate::wire::to_vec(&voucher).map_err(io::Error::other)?;
            self.seal(&voucher)?;
            self.seal(&received)?;
        }
        Ok(())
    }

    /// Handles one packet from the other host.
    fn packet(&mut self, packet: &[u8]) -> io::Result<()> {
        let mut plain = vec![0; packet.len()];
        match &mut self.noise {
            Noise::Shaking(shakes) => {
                // Only the handshake with the right key can make sense of the message.
                let mut result = Err(snow::Error::Decrypt);
                for mut shake in std::mem::take(shakes) {
                    result = shake.state.read_message(packet, &mut plain);
                    if result.is_ok() {
                        shakes.push(shake);
                        break;
                    }
                }
                result.map_err(broken)?;
                self.shake()
            }
            Noise::Open(noise) => {
                let n = noise.read_message(packet, &mut plain).map_err(broken)?;
                plain.truncate(n);
                if self.unix.is_none() {
                    if self.crowded {
                        let why = "too many connections from other clusters";
                        return Err(io::Error::other(why));
                    }
                    let bad = io::ErrorKind::InvalidData;
                    let voucher = postcard::from_bytes(&plain).map_err(|_| bad)?;
                    return match (voucher, self.guest) {
                        // A directory can take long to answer: not on the loop.
                        (Voucher::Guest(name), true) => {
                            self.lookup = Lookup::Wanted(name);
                            Ok(())
                        }
                        (voucher, guest) => self.let_in(&admit(voucher, guest)?),
                    };
                }
                self.to_unix.push(plain);
                Ok(())
            }
        }
    }

    /// Connects the local end for whom `vouch` names, and tells the daemon who that is.
    pub(super) fn let_in(&mut self, vouch: &Vouch) -> io::Result<()> {
        let target = self.target.as_ref().ok_or(io::ErrorKind::InvalidData)?;
        let stream = UnixStream::connect(target)?;
        stream.set_nonblocking(true)?;
        self.unix = Some(stream);
        self.lookup = Lookup::None;
        self.to_unix.push(vouch_frame(vouch));
        Ok(())
    }

    /// The name of a guest to look up, once. [`Self::let_in`] follows when it is found.
    pub(super) fn name_wanted(&mut self) -> Option<String> {
        match std::mem::replace(&mut self.lookup, Lookup::Asked) {
            Lookup::Wanted(name) => Some(name),
            before => {
                self.lookup = before;
                None
            }
        }
    }

    const fn waits_for_name(&self) -> bool {
        !matches!(self.lookup, Lookup::None)
    }

    /// Handles the whole packets that have arrived, up to one that lets a guest wait.
    pub(super) fn packets(&mut self) -> io::Result<()> {
        let bytes = std::mem::take(&mut self.partial);
        let mut rest = &bytes[..];
        while !self.waits_for_name()
            && let Some((head, tail)) = rest.split_first_chunk::<2>()
        {
            let len = u16::from_be_bytes(*head) as usize;
            let Some((packet, tail)) = tail.split_at_checked(len) else {
                break;
            };
            self.packet(packet)?;
            rest = tail;
        }
        self.partial = rest.to_vec();
        Ok(())
    }

    pub(super) fn read_tcp(&mut self) -> io::Result<()> {
        let mut buf = vec![0; 64 << 10];
        let mut discards = 0;
        while self.to_unix.len < FULL && !self.waits_for_name() && discards < DISCARDS {
            let Some(tcp) = &mut self.tcp else {
                return Ok(());
            };
            match tcp.read(&mut buf) {
                Ok(0) => {
                    self.tcp_ended = true;
                    return Ok(());
                }
                Ok(_) if self.unix_ended => {
                    discards += 1;
                    continue;
                }
                Ok(n) => self.partial.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                // What came before the connection broke is still to be delivered.
                Err(_) if self.is_open() => {
                    self.tcp_ended = true;
                    return Ok(());
                }
                Err(e) => return Err(e),
            }
            self.packets()?;
        }
        Ok(())
    }

    pub(super) fn read_unix(&mut self) -> io::Result<()> {
        let mut buf = vec![0; 64 << 10];
        while self.to_tcp.len < FULL {
            let Some(unix) = &mut self.unix else {
                return Ok(());
            };
            match unix.read(&mut buf) {
                Ok(n) if n > 0 => self.seal(&buf[..n])?,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                // Whoever closes a socket without having read everything resets it. That is an
                // end like any other: what they said before is still to be delivered.
                Ok(_) | Err(_) => {
                    self.unix_ended = true;
                    self.to_unix = Queue::default();
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    /// Writes as much as the two sides take. One that takes nothing more may still have said
    /// something before, so that ends the connection only when it is read.
    pub(super) fn write(&mut self) -> io::Result<()> {
        if let Some(tcp) = &self.tcp
            && let Err(e) = self.to_tcp.write_to(tcp)
        {
            if !self.is_open() {
                return Err(e);
            }
            self.to_tcp = Queue::default();
        }
        if let Some(unix) = &self.unix
            && self.to_unix.write_to(unix).is_err()
        {
            self.to_unix = Queue::default();
        }
        Ok(())
    }

    /// What to wait for on the TCP and the unix side.
    pub(super) const fn interest(&self) -> [Interest; 2] {
        let alive = !self.tcp_ended && !self.unix_ended;
        let wanted = self.to_unix.len < FULL && !self.waits_for_name();
        [
            Interest {
                read: !self.tcp_ended && (self.unix_ended || wanted),
                write: self.to_tcp.len > 0,
            },
            Interest {
                // Before the handshake is over there is no key to encrypt with.
                read: alive && self.is_open() && self.to_tcp.len < FULL,
                write: self.to_unix.len > 0,
            },
        ]
    }
}

fn broken(e: snow::Error) -> io::Error {
    match e {
        snow::Error::Decrypt => io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the other side has a different cluster key or version, or meant another host",
        ),
        e => io::Error::other(e.to_string()),
    }
}

/// Gives up on a connection of which the other side has acknowledged nothing for this long.
#[cfg(target_os = "linux")]
fn limit_unanswered(tcp: &TcpStream, silence: Duration) -> io::Result<()> {
    let silence = u32::try_from(silence.as_millis()).unwrap_or(u32::MAX);
    Ok(sockopt::set_tcp_user_timeout(tcp, silence)?)
}

/// macOS has no such setting and goes by its own patience with what is not acknowledged, which
/// is a matter of minutes. A connection with nothing on its way is still asked after.
#[cfg(target_os = "macos")]
#[allow(clippy::unnecessary_wraps)]
fn limit_unanswered(_: &TcpStream, _: Duration) -> io::Result<()> {
    Ok(())
}

/// Makes a connection ready to be watched. A host that has been silent for so long is gone, also
/// when there is nothing to say to it.
pub(super) fn prepare(tcp: &TcpStream, silence: Duration) -> io::Result<()> {
    const SECOND: Duration = Duration::from_secs(1);
    tcp.set_nonblocking(true)?;
    sockopt::set_tcp_nodelay(tcp, true)?;
    sockopt::set_socket_keepalive(tcp, true)?;
    // It is asked for the first time after two pauses, and has one to answer the last time. The
    // kernel counts them in whole seconds.
    let pause = (silence / (QUESTIONS + 2)).max(SECOND);
    sockopt::set_tcp_keepidle(tcp, pause * 2)?;
    sockopt::set_tcp_keepintvl(tcp, pause)?;
    sockopt::set_tcp_keepcnt(tcp, QUESTIONS)?;
    Ok(())
}
