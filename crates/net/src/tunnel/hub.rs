//! The event loop of the tunnel.

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use purr_core::spec::Cred;
use purr_core::step::FromStep;
use purr_sys::user;

use super::pair::{Pair, PreparedConn, Shake, Voucher, prepare};
use super::{Key, Order, to};
use crate::conn::{Endpoint, Listener, Vouch};
use crate::poll::{Poller, Ready, Waker};
use crate::seats::{Seats, more_descriptors};
use crate::sparing::Sparing;

/// Time to connect, to finish the handshake, and to say where to go.
const PATIENCE: Duration = Duration::from_secs(10);
/// Connections from other hosts that have not got through yet. Past this many, one of whoever
/// has the most gives way, so that a host which only knocks cannot keep the others out.
const STRANGERS: usize = 1024;
/// Connections from other clusters, all of them together.
const GUESTS: usize = 512;
/// Bytes read at first from a client at a gate, which may have sent more than a name.
const FIRST_READ: usize = 64 << 10;
/// No node has a longer name.
const NAME: usize = 4096;
/// How long a listener is left alone after it has failed to accept.
const REST: Duration = Duration::from_secs(1);
/// How long another host may be silent until it is taken to be gone, unless something else is
/// said.
const SILENCE: Duration = Duration::from_secs(50);
/// Threads that look the names of guests up, which can take as long as a directory does, and
/// how many guests may wait for one.
const LOOKUPS: usize = 4;
const WAITING: usize = 256;

/// Decides who a connection from another host may be, as [`super::pair::admit`] does.
pub(super) type Admit = fn(Voucher, bool) -> io::Result<Vouch>;

pub(super) const WAKER: u64 = 0;

/// Resolves and connects. Both can take a while, so this runs on a thread of its own.
fn connect(host: &str) -> io::Result<TcpStream> {
    let mut last = io::Error::new(io::ErrorKind::NotFound, "no address");
    for addr in host.to_socket_addrs()? {
        match TcpStream::connect_timeout(&addr, PATIENCE) {
            Ok(tcp) => return Ok(tcp),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// Starts the threads that look up the names of guests, and returns where to send them.
fn resolvers(
    admit: Admit,
    orders: &Sender<Order>,
    waker: &Waker,
) -> io::Result<SyncSender<(u64, String)>> {
    let (names, next) = mpsc::sync_channel::<(u64, String)>(WAITING);
    let next: Arc<Mutex<Receiver<(u64, String)>>> = Arc::new(Mutex::new(next));
    for _ in 0..LOOKUPS {
        let (next, orders, waker) = (Arc::clone(&next), orders.clone(), waker.clone());
        let look_up = move || {
            loop {
                let asked = next.lock().unwrap_or_else(PoisonError::into_inner).recv();
                let Ok((id, name)) = asked else {
                    return;
                };
                let vouch = admit(Voucher::Guest(name), true);
                if orders.send(Order::Admitted(id, vouch)).is_err() {
                    return;
                }
                waker.wake();
            }
        };
        std::thread::Builder::new()
            .name("names".into())
            .spawn(look_up)?;
    }
    Ok(names)
}

/// A port on which other hosts reach a socket of this one.
struct Exit {
    listener: TcpListener,
    target: PathBuf,
    /// Whom a host of this cluster must have meant.
    meant: String,
}

/// A local socket whose connections go to another host.
struct Door {
    listener: Listener,
    host: String,
    /// The key shared with the other cluster; none for a host of this cluster.
    key: Option<Key>,
    meant: String,
}

/// Where a local connection goes.
struct Onward<'a> {
    host: String,
    /// The key shared with the other cluster; none for a host of this cluster.
    key: Option<&'a Key>,
    meant: &'a str,
}

/// A client at a gate that has not said yet where it wants to go.
struct Caller {
    end: Endpoint,
    since: Instant,
    /// For whom it has a seat.
    seat: u32,
}

pub(super) struct Hub {
    key: Key,
    guests: Vec<Key>,
    /// What this cluster is called; no guest is let in before that is known.
    cluster: Option<String>,
    log: Box<dyn Fn(String) + Send>,
    /// For what others can make happen as often as they like.
    sparing: Sparing,
    /// Hosts that could not be reached the last time, and why.
    away: HashMap<String, String>,
    silence: Duration,
    poller: Poller,
    waker: Waker,
    orders: Sender<Order>,
    /// Next token. A pair uses two: its number for TCP and the one after for unix.
    next: u64,
    exits: HashMap<u64, Exit>,
    doors: HashMap<u64, Door>,
    gates: HashMap<u64, Listener>,
    /// Where the nodes are, by name.
    nodes: BTreeMap<String, String>,
    callers: HashMap<u64, Caller>,
    pairs: HashMap<u64, Pair>,
    /// The connections of this host's users, which no one of them may take all.
    seats: Seats,
    /// Listeners that are left alone, and until when.
    resting: Vec<(u64, Instant)>,
    admit: Admit,
    /// Guests whose names are to be looked up, once there have been any.
    names: Option<SyncSender<(u64, String)>>,
    /// Nothing new is accepted; end with the last pair.
    retired: bool,
}

impl Hub {
    pub(super) fn new(
        key: Key,
        log: Box<dyn Fn(String) + Send>,
        waker: &Waker,
        orders: &Sender<Order>,
        admit: Admit,
    ) -> io::Result<Self> {
        let poller = Poller::new()?;
        poller.add(waker, WAKER, false)?;
        Ok(Self {
            key,
            guests: Vec::new(),
            cluster: None,
            log,
            sparing: Sparing::default(),
            away: HashMap::new(),
            silence: SILENCE,
            poller,
            waker: waker.clone(),
            orders: orders.clone(),
            next: WAKER + 1,
            exits: HashMap::new(),
            doors: HashMap::new(),
            gates: HashMap::new(),
            nodes: BTreeMap::new(),
            callers: HashMap::new(),
            pairs: HashMap::new(),
            // A connection takes two descriptors.
            seats: Seats::new(more_descriptors() / 2),
            resting: Vec::new(),
            admit,
            names: None,
            retired: false,
        })
    }

    pub(super) fn run(&mut self, inbox: &Receiver<Order>) {
        let mut ready = Vec::new();
        loop {
            // The only timeouts are those of handshakes, of listeners at rest and of
            // connections that end, and they need no precision.
            let timed = !self.callers.is_empty()
                || !self.resting.is_empty()
                || (self.pairs.values()).any(|p| !p.is_open() || p.is_lingering());
            let timeout = timed.then_some(Duration::from_secs(1));
            if let Err(e) = self.poller.wait(timeout, &mut ready) {
                (self.log)(format!("cannot wait for events: {e}"));
                return;
            }
            for r in &ready {
                self.handle(*r);
            }
            for order in inbox.try_iter() {
                if matches!(order, Order::Stop) {
                    return;
                }
                self.obey(order);
            }
            let late = |p: &Pair| !p.is_open() && p.started.elapsed() > PATIENCE;
            let late: Vec<u64> = self
                .pairs
                .iter()
                .filter(|(_, p)| late(p))
                .map(|(id, _)| *id)
                .collect();
            for id in late {
                self.drop_pair(id, "timed out");
            }
            let left = self.pairs.iter().filter(|(_, p)| p.has_lingered());
            for id in left.map(|(id, _)| *id).collect::<Vec<_>>() {
                self.drop_pair(id, "");
            }
            let silent: Vec<u64> = self
                .callers
                .iter()
                .filter(|(_, c)| c.since.elapsed() > PATIENCE)
                .map(|(id, _)| *id)
                .collect();
            for id in silent {
                self.drop_caller(id);
            }
            self.listen_again();
            if self.retired && self.pairs.is_empty() {
                return;
            }
        }
    }

    fn token(&mut self) -> u64 {
        self.next += 2;
        self.next - 2
    }

    fn obey(&mut self, order: Order) {
        match order {
            Order::Exit(listener, target, meant) => {
                let Some(meant) = meant else {
                    let path = target.display();
                    return (self.log)(format!("cannot listen: whose node is {path}?"));
                };
                let id = self.token();
                let watched = listener
                    .set_nonblocking(true)
                    .and_then(|()| self.poller.add(&listener, id, false));
                let exit = Exit {
                    listener,
                    target,
                    meant,
                };
                match watched {
                    Ok(()) => drop(self.exits.insert(id, exit)),
                    Err(e) => (self.log)(format!("cannot listen: {e}")),
                }
            }
            Order::Enter(listener, host, key, meant) => {
                let Some(meant) = meant else {
                    return (self.log)("cannot listen: a door without a cluster's name".into());
                };
                let id = self.token();
                let door = Door {
                    listener,
                    host,
                    key,
                    meant,
                };
                match self.poller.add(&door.listener, id, false) {
                    Ok(()) => drop(self.doors.insert(id, door)),
                    Err(e) => (self.log)(format!("cannot listen: {e}")),
                }
            }
            Order::Gate(listener) => {
                let id = self.token();
                match self.poller.add(&listener, id, false) {
                    Ok(()) => drop(self.gates.insert(id, listener)),
                    Err(e) => (self.log)(format!("cannot listen: {e}")),
                }
            }
            Order::Nodes(hosts) => self.nodes = hosts,
            Order::Cluster(name) => self.cluster = Some(name),
            Order::Guests(keys) => self.guests = keys,
            Order::Silence(limit) => self.silence = limit,
            Order::Retire => {
                // Whoever comes next opens these again.
                self.exits.clear();
                self.doors.clear();
                self.gates.clear();
                self.callers.clear();
                self.resting.clear();
                self.retired = true;
            }
            Order::Adopt(stream, received, cred, host, meant) => {
                let Some(seat) = self.seat(cred.uid) else {
                    return;
                };
                let onward = Onward {
                    host,
                    key: None,
                    meant: &meant,
                };
                self.leave(stream, received, cred, seat, onward);
            }
            Order::Connected(id, first, host, Ok(conn)) => {
                if self.away.remove(&host).is_some() {
                    (self.log)(format!("{host} can be reached again"));
                }
                if let Some(pair) = self.pairs.get_mut(&id) {
                    let ready = pair.install_outbound(conn, first);
                    self.settle(id, ready);
                }
            }
            Order::Connected(id, _, host, Err(e)) => {
                self.cannot_reach(host, e.to_string());
                self.drop_pair(id, "");
            }
            Order::Admitted(id, vouch) => self.admitted(id, vouch),
            Order::Stop => {}
        }
    }

    /// Says why a host cannot be reached, once: it is tried again and again.
    fn cannot_reach(&mut self, host: String, why: String) {
        if self.away.get(&host) != Some(&why) {
            (self.log)(format!("cannot reach {host}: {why}"));
            self.away.insert(host, why);
        }
    }

    /// Takes a seat for one more connection of a user of this host, if they may have it.
    fn seat(&mut self, uid: u32) -> Option<u32> {
        let trusted = uid == 0 || uid == rustix::process::geteuid().as_raw();
        let room = self.seats.take(uid, trusted);
        if !room {
            let why = format!("refused a connection: there are too many (user {uid})");
            self.sparing.say(why, &self.log);
        }
        room.then_some(uid)
    }

    /// Starts to carry a local connection to another host. It keeps the seat until it is over.
    fn leave(
        &mut self,
        unix: UnixStream,
        received: Vec<u8>,
        cred: Cred,
        seat: u32,
        onward: Onward<'_>,
    ) {
        if let Err(e) = unix.set_nonblocking(true) {
            self.seats.free(seat);
            return (self.log)(format!("{e}"));
        }
        let guest = onward.key.is_some();
        let key = onward.key.unwrap_or(&self.key).clone();
        let meant = onward.meant.to_owned();
        let silence = self.silence;
        let id = self.token();
        let mut pair = Pair::new(Vec::new(), silence);
        pair.unix = Some(unix);
        pair.seat = Some(seat);
        pair.daemons = onward.meant == to::CONTROLLER;
        self.pairs.insert(id, pair);
        let (orders, waker, host) = (self.orders.clone(), self.waker.clone(), onward.host);
        let work = move || {
            // Directory lookups, TCP connect, and initiator X25519 ephemeral generation run in
            // parallel on worker threads so burst fan-out never serializes DH on the Hub loop.
            let voucher = if guest {
                let name = user::by_uid(cred.uid).map(|u| u.name);
                Voucher::Guest(name.unwrap_or_default())
            } else {
                Voucher::Member(cred)
            };
            let prepared = connect(&host).and_then(|tcp| {
                prepare(&tcp, silence)?;
                let mut shake = key.shake(true, guest, &meant)?;
                let opening_packet = shake.opening_packet()?;
                Ok(PreparedConn {
                    tcp,
                    shake,
                    opening_packet,
                })
            });
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=hub receiver dropped during shutdown; worker thread exits cleanly
            let _ = orders.send(Order::Connected(id, (voucher, received), host, prepared));
            waker.wake();
        };
        if let Err(e) = std::thread::Builder::new().spawn(work) {
            (self.log)(format!("{e}"));
            self.drop_pair(id, "");
        }
    }

    /// Has the name of a guest looked up whom a connection waits for.
    fn look_up(&mut self, id: u64) {
        let Some(name) = self.pairs.get_mut(&id).and_then(Pair::name_wanted) else {
            return;
        };
        if self.names.is_none() {
            match resolvers(self.admit, &self.orders, &self.waker) {
                Ok(names) => self.names = Some(names),
                Err(e) => return self.drop_pair(id, &e.to_string()),
            }
        }
        let asked = self.names.as_ref().map(|names| names.try_send((id, name)));
        if !matches!(asked, Some(Ok(()))) {
            self.drop_pair(id, "too many users of other clusters wait to be looked up");
        }
    }

    /// Lets a guest in as whom the lookup of their name made of them.
    fn admitted(&mut self, id: u64, vouch: io::Result<Vouch>) {
        let guests = self.pairs.values();
        let crowded = guests.filter(|p| p.guest && p.unix.is_some()).count() >= GUESTS;
        let Some(pair) = self.pairs.get_mut(&id) else {
            return;
        };
        let let_in = vouch.and_then(|vouch| {
            if crowded {
                let why = "too many connections from other clusters";
                return Err(io::Error::other(why));
            }
            pair.let_in(&vouch)?;
            // What came behind the name.
            pair.packets()
        });
        self.settle(id, let_in);
    }

    fn accept_tcp(&mut self, id: u64) {
        loop {
            let Some(exit) = self.exits.get(&id) else {
                return;
            };
            let (tcp, from) = match exit.listener.accept() {
                Ok(accepted) => accepted,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return,
                Err(e) => return self.rest(id, &e),
            };
            let target = exit.target.clone();
            let daemons = exit.meant == to::CONTROLLER;
            // Another cluster's users come to the controller only, and must have meant this
            // one.
            let here = self.cluster.as_deref();
            let guest = here
                .filter(|_| exit.meant == to::CONTROLLER)
                .map(to::cluster);
            let guests = guest.iter().flat_map(|meant| {
                let keys = self.guests.iter();
                keys.map(move |k| k.shake(false, true, meant))
            });
            let shakes: io::Result<Vec<Shake>> =
                std::iter::once(self.key.shake(false, false, &exit.meant))
                    .chain(guests)
                    .collect();
            if self.pairs.values().filter(|p| p.is_stranger()).count() >= STRANGERS {
                self.make_room();
            }
            match prepare(&tcp, self.silence).and(shakes) {
                Ok(shakes) => {
                    let id = self.token();
                    let mut pair = Pair::new(shakes, self.silence);
                    pair.tcp = Some(tcp);
                    pair.daemons = daemons;
                    pair.from = Some(from.ip());
                    pair.target = Some(target);
                    self.pairs.insert(id, pair);
                    self.settle(id, Ok(()));
                }
                Err(e) => (self.log)(format!("{e}")),
            }
        }
    }

    /// Drops the oldest unfinished connection of the host that has the most of them.
    fn make_room(&mut self) {
        let mut hosts = HashMap::new();
        for (&id, pair) in self.pairs.iter().filter(|(_, p)| p.is_stranger()) {
            let host = hosts
                .entry(pair.from)
                .or_insert((0_usize, pair.started, id));
            host.0 += 1;
            if pair.started < host.1 {
                (host.1, host.2) = (pair.started, id);
            }
        }
        if let Some((_, _, oldest)) = hosts.into_values().max_by_key(|h| h.0) {
            self.drop_pair(oldest, "");
        }
    }

    fn accept_callers(&mut self, id: u64) {
        while let Some(gate) = self.gates.get(&id) {
            match gate.accept() {
                Ok(Some(end)) => {
                    let Some(seat) = self.seat(end.cred().uid) else {
                        continue;
                    };
                    let id = self.token();
                    if self.poller.add(&end, id, false).is_err() {
                        self.seats.free(seat);
                        continue;
                    }
                    let since = Instant::now();
                    self.callers.insert(id, Caller { end, since, seat });
                    // What it has to say is often there already.
                    self.hear(id);
                }
                Ok(None) => return,
                Err(e) => return self.rest(id, &e),
            }
        }
    }

    /// Sends a client on its way once it has said where it wants to go.
    fn hear(&mut self, id: u64) {
        let Some(Caller { end, .. }) = self.callers.get_mut(&id) else {
            return;
        };
        let open = end.fill_up_to(FIRST_READ);
        let name = match end.take::<String>() {
            Ok(None) if matches!(open, Ok(true)) && end.buffered() <= NAME => return,
            Ok(name) => name,
            Err(_) => None,
        };
        let Some(Caller { mut end, seat, .. }) = self.callers.remove(&id) else {
            return;
        };
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort unregistration before caller endpoint is handed off or dropped
        let _ = self.poller.remove(&end);
        let Some(name) = name else {
            return self.seats.free(seat);
        };
        if let Some(host) = self.nodes.get(&name).cloned() {
            let cred = end.cred().clone();
            // Descriptors cannot leave this host. Those that came along are closed.
            let (stream, received, _) = end.into_parts();
            let meant = to::node(&name);
            let onward = Onward {
                host,
                key: None,
                meant: &meant,
            };
            self.leave(stream, received, cred, seat, onward);
        } else {
            self.seats.free(seat);
            let why = format!("no node {name} is known on this host");
            end.queue(&FromStep::Refused(why));
            // It is short, so it fits into the socket at once.
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort single-shot refusal reply before dropping caller endpoint
            let _ = end.flush();
        }
    }

    fn accept_unix(&mut self, id: u64) {
        while let Some(door) = self.doors.get(&id) {
            match door.listener.accept() {
                Ok(Some(end)) => {
                    let (host, key) = (door.host.clone(), door.key.clone());
                    let meant = door.meant.clone();
                    let Some(seat) = self.seat(end.cred().uid) else {
                        continue;
                    };
                    let cred = end.cred().clone();
                    let (stream, received, _) = end.into_parts();
                    let onward = Onward {
                        host,
                        key: key.as_ref(),
                        meant: &meant,
                    };
                    self.leave(stream, received, cred, seat, onward);
                }
                Ok(None) => return,
                Err(e) => return self.rest(id, &e),
            }
        }
    }

    /// The listener with this token.
    fn listening(&self, id: u64) -> Option<BorrowedFd<'_>> {
        let exit = self.exits.get(&id).map(|e| e.listener.as_fd());
        let door = self.doors.get(&id).map(|d| d.listener.as_fd());
        exit.or(door)
            .or_else(|| self.gates.get(&id).map(AsFd::as_fd))
    }

    /// Leaves a listener alone for a while. Without descriptors it stays readable, and asking
    /// it again at once would only spin.
    fn rest(&mut self, id: u64, why: &io::Error) {
        (self.log)(format!("cannot accept: {why}"));
        if let Some(fd) = self.listening(id) {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort unregistration while backing off failing listener
            let _ = self.poller.remove(fd);
            self.resting.push((id, Instant::now() + REST));
        }
    }

    fn listen_again(&mut self) {
        let now = Instant::now();
        let resting = std::mem::take(&mut self.resting).into_iter();
        let (due, resting): (Vec<_>, Vec<_>) = resting.partition(|(_, until)| *until <= now);
        self.resting = resting;
        for (id, _) in due {
            if let Some(fd) = self.listening(id) {
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort re-registration of rested listener
                let _ = self.poller.add(fd, id, false);
            }
        }
    }

    fn handle(&mut self, r: Ready) {
        if r.token == WAKER {
            self.waker.clear();
        } else if self.exits.contains_key(&r.token) {
            self.accept_tcp(r.token);
        } else if self.doors.contains_key(&r.token) {
            self.accept_unix(r.token);
        } else if self.gates.contains_key(&r.token) {
            self.accept_callers(r.token);
        } else if self.callers.contains_key(&r.token) {
            self.hear(r.token);
        } else {
            let id = (r.token - 1) / 2 * 2 + 1;
            // A guest that is about to say who they are finds out whether there is room.
            let crowded = self
                .pairs
                .get(&id)
                .is_some_and(|p| p.guest && p.unix.is_none())
                && self
                    .pairs
                    .values()
                    .filter(|p| p.guest && p.unix.is_some())
                    .count()
                    >= GUESTS;
            let Some(pair) = self.pairs.get_mut(&id) else {
                return;
            };
            pair.crowded = crowded;
            let result = match (r.readable, r.token == id) {
                (true, true) => pair.read_tcp(),
                (true, false) => pair.read_unix(),
                (false, _) => Ok(()),
            };
            self.settle(id, result);
            self.look_up(id);
        }
    }

    /// Writes what can be written, and decides what to wait for next.
    fn settle(&mut self, id: u64, result: io::Result<()>) {
        let Some(pair) = self.pairs.get_mut(&id) else {
            return;
        };
        if let Err(e) = result.and_then(|()| pair.write()) {
            // Broken connections of an established pair are everyday events.
            let why = if pair.is_open() {
                String::new()
            } else {
                e.to_string()
            };
            return self.drop_pair(id, &why);
        }
        if pair.wind_up() {
            return self.drop_pair(id, "");
        }
        let want = pair.interest();
        let fds: [Option<BorrowedFd<'_>>; 2] = [
            pair.tcp.as_ref().map(AsFd::as_fd),
            pair.unix.as_ref().map(AsFd::as_fd),
        ];
        for (i, fd) in fds.into_iter().enumerate() {
            let Some(fd) = fd else {
                continue;
            };
            let (old, new) = (pair.watched[i], want[i]);
            if old != new {
                let token = id + i as u64;
                let was = (old.read, old.write);
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort poller interest update; closed fds are torn down on next event
                let _ = self.poller.change(fd, token, was, (new.read, new.write));
                pair.watched[i] = new;
            }
        }
    }

    fn drop_pair(&mut self, id: u64, why: &str) {
        // Closing the descriptors also ends the watch.
        let Some(pair) = self.pairs.remove(&id) else {
            return;
        };
        if let Some(uid) = pair.seat {
            self.seats.free(uid);
        }
        if !why.is_empty() {
            let peer = pair.tcp.as_ref().and_then(|t| t.peer_addr().ok());
            let peer = peer.map_or_else(|| "another host".into(), |a| a.to_string());
            let line = format!("connection with {peer} failed: {why}");
            self.sparing.say(line, &self.log);
        }
    }

    fn drop_caller(&mut self, id: u64) {
        if let Some(caller) = self.callers.remove(&id) {
            self.seats.free(caller.seat);
        }
    }
}
