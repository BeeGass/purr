//! The connections: taking them in, reading what they say, sending to them and giving them up.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use purr_core::ids::{ConnId, NodeIdx, Run};
use purr_core::machine::{Caller, Input};
use purr_core::msg::{ApiError, CtlMsg, ErrorCode, NodeHello, NodeMsg, PROTOCOL};
use purr_core::spec::Cred;
use purr_core::view::Query;
use purr_net::poll::Ready;
use purr_net::{ClientMsg, Endpoint, Hello, MAX_FRAME, ServerMsg};
use serde::Serialize;

use crate::reader::TOO_MUCH;
use crate::requests::{Answers, Asked, OutFrame, refused};
use crate::shares::TURN;
use crate::tokens::Shown;

use super::{LISTENER, Server, now};

/// Bytes read from one connection before the others get their turn.
const INPUT_PER_TURN: usize = 1 << 20;

/// A connection that has this much waiting to be decoded sends more than it may: a message
/// that is too long, or a flood while it waits for an answer. A node daemon, which root or we
/// run, may have as much to say as a frame holds.
const INPUT_HELD: usize = 16 << 20;

/// A new follower is sent through all that is remembered, which costs about this many
/// messages of its user's turn.
const FOLLOWING: usize = 16;

/// A client with this much output waiting does not read it.
const BACKLOG: usize = 32 << 20;

/// A client that takes nothing for this long is given up.
pub(super) const STALLED: Duration = Duration::from_secs(60);

/// How long a connection may leave open what it is for.
pub(super) const QUIET: Duration = Duration::from_secs(10);

/// What a connection is.
pub(crate) enum Is {
    /// Nothing was said yet.
    New,
    /// A client.
    Client(Caller),
    /// A client the controller does not serve.
    Foreign,
    /// A node daemon that has yet to introduce itself.
    Arriving,
    Node(NodeIdx),
    /// A client of this user who wants to be passed on to a node, yet to be named.
    Step(Cred),
    /// The client of an interactive job; true once it was told that the job is there.
    Holder(bool),
    /// A node daemon of another version, whose name is yet to come.
    Outdated,
    /// Nothing more is taken from it.
    TurnedAway,
    /// A client that was refused entry to a scope: whatever it says is refused likewise.
    Refused(Box<ApiError>),
}

impl Is {
    /// True if the next word is up to the other side, and it has not said much yet.
    const fn is_vague(&self) -> bool {
        matches!(
            self,
            Self::New | Self::Arriving | Self::Step(_) | Self::Outdated
        )
    }
}

// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal flags (held, closing, trusted, more, ended, confined, visiting, spoke)
pub(crate) struct Peer {
    pub(crate) protocol: u32,
    pub(crate) end: Endpoint,
    pub(crate) role: Is,
    /// An answer is owed that does not come from the state machine. Nothing more is decoded
    /// until it is on its way, so that answers arrive in the order of the questions.
    pub(crate) held: bool,
    /// Waiting for room to write, and since when nothing was taken.
    pub(super) blocked: Option<Instant>,
    /// Close once the output is gone.
    pub(super) closing: bool,
    /// Whose seat and share it takes: its user's, and one for all guests together.
    pub(crate) user: u32,
    /// Root's or our own, whom neither bounds.
    pub(crate) trusted: bool,
    /// Bytes noted against the user's share.
    noted: usize,
    /// Bytes of a question or an answer that are elsewhere on their way for it.
    pub(crate) owed: usize,
    /// Its turn was over: messages may be waiting, and nothing more is read before them.
    more: bool,
    /// It will send nothing more.
    ended: bool,
    /// It has entered a scope, and is bounded like any user, whoever it is.
    pub(crate) confined: bool,
    /// So far it has done no more than enter a scope. It is sent away when that is over.
    pub(crate) visiting: bool,
    /// It has sent a message after its greeting; a token comes only before.
    pub(crate) spoke: bool,
    /// It speaks for whom a token names, and is bounded like any user, for as long as that token
    /// holds.
    pub(crate) by_token: Option<Shown>,
    /// Runs with an unsent normal-lane control frame on this connection, keeping
    /// urgent `ScopeEnded` cancellations strictly FIFO behind same-`Run` frames.
    pub(super) unsent_runs: HashSet<Run>,
    /// True while an unsent non-run-bound barrier frame (e.g. `Welcome`,
    /// `Refused`, `Reboot`, `CheckMemory`, or `Probe`) sits on the normal lane.
    pub(super) unsent_barrier: bool,
}

/// Whose seat and share a connection takes, and whether that bounds it at all. Another
/// cluster's users must not use up what a user of this one with the same number has.
fn seat_of(end: &Endpoint, own: u32) -> (u32, bool) {
    if end.is_guest() {
        return (u32::MAX, false);
    }
    let uid = end.cred().uid;
    (uid, uid == 0 || uid == own)
}

/// What a message costs of its user's turn.
fn cost(message: &Incoming, length: usize) -> usize {
    let extra = match message {
        Incoming::Client(m) if matches!(**m, ClientMsg::Query(Query::News(_))) => FOLLOWING,
        Incoming::Hello(_)
        | Incoming::Client(_)
        | Incoming::Node(_)
        | Incoming::Report(_)
        | Incoming::Name(_) => 0,
    };
    extra + 1 + (length >> 16)
}

enum Incoming {
    Hello(Hello),
    Client(Box<ClientMsg>),
    Node(Box<NodeHello>),
    Report(Box<NodeMsg>),
    /// A node's name: of one to be passed on to, or of one that introduces itself.
    Name(String),
}

impl Server {
    pub(super) fn accept(&mut self) {
        loop {
            match self.listener.accept() {
                Ok(Some(end)) => self.take_in(end),
                Ok(None) => return,
                Err(e) => {
                    // Out of descriptors, most likely. The listener stays readable, so look
                    // away until something is closed or a while has passed.
                    self.log
                        .line(format_args!("cannot accept a connection: {e}"));
                    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort listener pause on accept error (re-added after 1s)
                    let _ = self.poller.remove(&self.listener);
                    self.paused = Some(Instant::now() + Duration::from_secs(1));
                    return;
                }
            }
        }
    }

    /// Takes in a connection, unless there are too many.
    pub(super) fn take_in(&mut self, end: Endpoint) {
        // The tunnel's connections count as its own until it says whose they are.
        let (user, trusted) = seat_of(&end, self.uid);
        if !self.seats.take(user, trusted) {
            // Dropping it closes it.
            let why = "refused a connection: there are too many";
            self.log.sparingly(format_args!("{why} (user {user})"));
            return;
        }
        let id = self.next_peer;
        self.next_peer += 1;
        if self.poller.add(&end, id, false).is_err() {
            self.seats.free(user);
            return;
        }
        let peer = Peer {
            protocol: PROTOCOL,
            end,
            role: Is::New,
            held: false,
            blocked: None,
            closing: false,
            user,
            trusted,
            noted: 0,
            owed: 0,
            more: false,
            ended: false,
            confined: false,
            visiting: false,
            spoke: false,
            by_token: None,
            unsent_runs: HashSet::new(),
            unsent_barrier: false,
        };
        self.peers.insert(id, peer);
        self.fresh.push_back((Instant::now(), id));
    }

    pub(super) fn ready(
        &mut self,
        id: u64,
        ready: Ready,
        asked: &mut Asked,
        answers: &mut Answers,
    ) {
        if ready.writable {
            self.dirty.insert(id);
        }
        let readable = |p: &&mut Peer| ready.readable && !p.more;
        let Some(peer) = self.peers.get_mut(&id).filter(readable) else {
            return;
        };
        let open = peer.end.fill_up_to(INPUT_PER_TURN);
        // Nothing here is meant to take descriptors; any that come are closed.
        drop(peer.end.take_fds());
        match open {
            Ok(open) => {
                peer.ended = !open;
                if self.reseat(id) {
                    self.advance(id, asked, answers);
                }
            }
            Err(e) => self.drop_peer(id, Some(e.to_string())),
        }
    }

    /// Gives a connection the seat of the user it turns out to belong to, once the tunnel
    /// has said who that is. False if there is none left for them; the connection is gone.
    pub(crate) fn reseat(&mut self, id: u64) -> bool {
        let Some(peer) = self.peers.get(&id) else {
            return false;
        };
        // One with a token counts as the user the token names, wherever it comes from.
        if peer.by_token.is_some() {
            return true;
        }
        let (user, trusted) = seat_of(&peer.end, self.uid);
        let trusted = trusted && !peer.confined;
        self.sit(id, user, trusted)
    }

    /// Has a connection count as the user its token names. Whoever holds a token may be
    /// anywhere, so it is bounded like any user. False if there is no seat left for them:
    /// the connection is gone.
    pub(crate) fn sit_by_token(&mut self, id: u64, uid: u32, shown: Shown) -> bool {
        let Some(peer) = self.peers.get_mut(&id) else {
            return false;
        };
        peer.by_token = Some(shown);
        self.sit(id, uid, false)
    }

    /// Moves a connection to the seat and share of `user`, or gives it up if none is left.
    fn sit(&mut self, id: u64, user: u32, trusted: bool) -> bool {
        let Some(peer) = self.peers.get_mut(&id) else {
            return false;
        };
        if (user, trusted) == (peer.user, peer.trusted) {
            return true;
        }
        if !self.seats.take(user, trusted) {
            let why = format!("is one more than user {user} may have");
            self.drop_peer(id, Some(why));
            return false;
        }
        self.seats.free(peer.user);
        self.shares.hold(peer.user, peer.noted, 0);
        (peer.user, peer.trusted, peer.noted) = (user, trusted, 0);
        true
    }

    /// Takes what a connection has said, as far as its turn goes.
    pub(super) fn advance(&mut self, id: u64, asked: &mut Asked, answers: &mut Answers) {
        self.decode(id, asked, answers);
        // What came before the end is all taken before the connection is given up.
        if self.peers.get(&id).is_some_and(|p| p.ended && !p.more) {
            self.drop_peer(id, None);
        } else {
            self.account(id);
        }
    }

    /// Notes what a connection makes us keep, and closes it if that is more than its user
    /// may.
    pub(crate) fn account(&mut self, id: u64) {
        let Some(peer) = self.peers.get_mut(&id).filter(|p| !p.trusted) else {
            return;
        };
        let now = peer.end.buffered() + peer.end.backlog() + peer.owed;
        let before = std::mem::replace(&mut peer.noted, now);
        if !self.shares.hold(peer.user, before, now) {
            let why = format!("holds more memory than user {} may", peer.user);
            self.drop_peer(id, Some(why));
        }
    }

    fn decode(&mut self, id: u64, asked: &mut Asked, answers: &mut Answers) {
        // Set again only if the turn is over before the messages are: however else this
        // ends, the connection is one to read from, and to drop once it cannot be written.
        if let Some(peer) = self.peers.get_mut(&id) {
            peer.more = false;
        }
        let mut taken = 0;
        loop {
            let Some(peer) = self.peers.get_mut(&id) else {
                return;
            };
            let is_client = matches!(peer.role, Is::Client(..));
            if is_client && self.query_budget.is_none() && self.core.scheduler().is_stale() {
                self.query_budget = Some(super::QUERY_BUDGET_UNDER_PRESSURE);
            }
            let query_paused = is_client && self.query_budget == Some(0) && peer.end.buffered() > 0;
            let over =
                taken >= TURN || !(peer.trusted || self.shares.may_take(peer.user)) || query_paused;
            if over && !(peer.held || peer.closing) {
                // The rest waits for the others to have their turn.
                peer.more = true;
                self.resume.push(id);
                return;
            }
            let before = peer.end.buffered();
            let message = if peer.held || peer.closing {
                Ok(None)
            } else {
                match peer.role {
                    Is::New => match peer.end.take() {
                        Ok(hello) => Ok(hello.map(Incoming::Hello)),
                        // A newer version may have roles we do not know, but it starts
                        // with its protocol all the same.
                        Err(e) => match peer.end.take_start::<u32>() {
                            Ok(Some(protocol)) if protocol != PROTOCOL => {
                                return self.wrong_version(id);
                            }
                            _ => Err(e), // exhaustive-ok: Result<Option<u32>, _> guard fallback
                        },
                    },
                    Is::Client(..) if peer.protocol != PROTOCOL => {
                        purr_core::format::read_as(peer.protocol, || peer.end.take())
                            .map(|m| m.map(|m| Incoming::Client(Box::new(m))))
                    }
                    Is::Client(..) | Is::Foreign | Is::Refused(..) => peer
                        .end
                        .take()
                        .map(|m| m.map(|m| Incoming::Client(Box::new(m)))),
                    Is::Arriving => peer
                        .end
                        .take()
                        .map(|m| m.map(|m| Incoming::Node(Box::new(m)))),
                    Is::Node(_) => peer
                        .end
                        .take()
                        .map(|m| m.map(|m| Incoming::Report(Box::new(m)))),
                    Is::Step(_) => peer.end.take().map(|m| m.map(Incoming::Name)),
                    Is::Outdated => peer.end.take_start().map(|m| m.map(Incoming::Name)),
                    // A holder has nothing more to say.
                    Is::Holder(_) | Is::TurnedAway => Ok(None),
                }
            };
            let length = before - peer.end.buffered();
            if let Ok(Some(message)) = &message {
                let cost = cost(message, length);
                taken += cost;
                if !peer.trusted {
                    self.shares.took(peer.user, cost);
                }
            }
            match message {
                Ok(Some(Incoming::Hello(hello))) => self.greet(id, hello),
                Ok(Some(Incoming::Client(message))) => {
                    if matches!(&*message, ClientMsg::Query(_))
                        && let Some(left) = &mut self.query_budget
                    {
                        *left = left.saturating_sub(1);
                    }
                    self.client(id, *message, length, asked, answers);
                }
                Ok(Some(Incoming::Node(hello))) => self.node_hello(id, hello),
                Ok(Some(Incoming::Name(name))) => {
                    if matches!(peer.role, Is::Step(_)) {
                        self.relay(id, &name);
                    } else {
                        self.outdated(id, name);
                    }
                }
                Ok(Some(Incoming::Report(message))) => {
                    if let Is::Node(node) = peer.role {
                        if let purr_core::msg::NodeMsg::CancelSeen(run) = *message {
                            if self.nodes.get(&node) == Some(&id) {
                                self.cancels.received(run, node, id);
                            }
                            continue;
                        }
                        let conn = ConnId(id);
                        let input = Input::Node {
                            conn,
                            node,
                            msg: *message,
                        };
                        self.handle(input, "node report");
                        if self.core.decided_race() {
                            // Persist the race winner and all withdrawals immediately
                            // rather than waiting behind unrelated peers, resume,
                            // inbox, expire, or plugin work. `commit()` routes
                            // `End::Won` batches through `store.commit_urgent()`.
                            self.commit(Vec::new(), Vec::new());
                        }
                    }
                }
                Ok(None) => {
                    let most = if peer.trusted { MAX_FRAME } else { INPUT_HELD };
                    if peer.end.buffered() > most {
                        self.drop_peer(id, Some("sends more than it may".into()));
                    }
                    return;
                }
                Err(e) => return self.drop_peer(id, Some(e.to_string())),
            }
        }
    }

    pub(crate) fn handle(&mut self, input: Input, kind: &'static str) {
        // Retire the cache before a writer touches the directory. A detached
        // copy is needed only while a reader or store snapshot still owns it.
        self.read_batch = None;
        let first = self.core.state().next_job;
        let started = Instant::now();
        let at = now();
        self.core.handle(at, input);
        let elapsed = started.elapsed();
        self.counters.request(kind, elapsed);
        if self.core.decided_race() && self.pending_race.is_none() {
            self.pending_race = Some(super::RaceTiming {
                decision_us: u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX),
                committed_at: Instant::now(),
            });
        }
        if self.core.config().params.node.trace_phases {
            let last = self.core.state().next_job;
            let single_array = last.saturating_sub(first) > 1
                && self
                    .core
                    .state()
                    .array_ids(purr_core::ids::JobId(first))
                    .is_some_and(|ids| ids.start == first && ids.end == last);
            let end = if single_array {
                first.saturating_add(1)
            } else {
                last
            };
            for id in first..end {
                let job_id = purr_core::ids::JobId(id);
                if id != first
                    && self
                        .core
                        .state()
                        .jobs
                        .get(job_id)
                        .and_then(|j| j.array)
                        .is_some_and(|a| a.base != job_id)
                {
                    continue;
                }
                let run = purr_core::ids::Run {
                    job: job_id,
                    attempt: 0,
                };
                self.core.measure(
                    run,
                    purr_core::trace::Kind::Submit,
                    at,
                    elapsed.as_micros() as u64,
                    true,
                );
            }
        }
    }

    /// Answers a connection without the state machine, after what it asked before.
    pub(crate) fn owe(&mut self, id: u64, message: &ServerMsg, answers: &mut Answers) {
        let Some(peer) = self.peers.get_mut(&id) else {
            return;
        };
        let mut frame = Vec::new();
        // Never built beyond what can be sent: the tasks of an array all repeat what it was
        // submitted with.
        if !crate::previous::encode(peer.protocol, message, &mut frame) {
            crate::previous::encode(
                peer.protocol,
                &refused(ErrorCode::Internal, TOO_MUCH),
                &mut frame,
            );
        }
        self.owe_frame(id, frame, answers);
    }

    pub(crate) fn owe_frame(&mut self, id: u64, frame: Vec<u8>, answers: &mut Answers) {
        self.owe_out_frame(id, frame.len(), OutFrame::Owned(frame), answers);
    }

    pub(crate) fn owe_shared_frame(&mut self, id: u64, frame: Arc<[u8]>, answers: &mut Answers) {
        self.owe_out_frame(id, frame.len(), OutFrame::Shared(frame), answers);
    }

    fn owe_out_frame(&mut self, id: u64, len: usize, frame: OutFrame, answers: &mut Answers) {
        let Some(peer) = self.peers.get_mut(&id) else {
            return;
        };
        peer.held = true;
        peer.owed = len;
        self.account(id);
        if self.peers.contains_key(&id) {
            answers.push((id, frame));
        }
    }

    pub(super) fn deliver(&mut self, id: u64, frame: Vec<u8>) {
        if let Some(peer) = self.room(id) {
            peer.end.queue_frames(frame);
            (peer.held, peer.owed) = (false, 0);
            if peer.end.buffered() > 0 {
                self.resume.push(id);
            }
            self.account(id);
        }
    }

    pub(super) fn deliver_shared(&mut self, id: u64, frame: Arc<[u8]>) {
        if let Some(peer) = self.room(id) {
            peer.end.queue_shared(frame);
            (peer.held, peer.owed) = (false, 0);
            if peer.end.buffered() > 0 {
                self.resume.push(id);
            }
            self.account(id);
        }
    }

    #[must_use]
    pub(super) fn send_urgent_within(&mut self, id: u64, message: &CtlMsg) -> bool {
        let Some(peer) = self.peers.get_mut(&id) else {
            return false;
        };
        if !peer.end.queue_urgent_within(message, BACKLOG) {
            return false;
        }
        self.dirty.insert(id);
        self.account(id);
        true
    }

    pub(crate) fn send<T: Serialize>(&mut self, id: u64, message: &T) {
        if let Some(peer) = self.room(id) {
            peer.end.queue(message);
            self.account(id);
        }
    }

    /// The same flow control as send for a pre-encoded compatibility reply.
    pub(super) fn send_encoded_reply(&mut self, id: u64, frame: Vec<u8>) {
        if let Some(peer) = self.room(id) {
            peer.end.queue_frames(frame);
            self.account(id);
        }
    }

    /// The connection, if it may be given more to send. One that has not read what it was
    /// given before is closed.
    fn room(&mut self, id: u64) -> Option<&mut Peer> {
        if self.peers.get(&id)?.end.backlog() > BACKLOG {
            self.drop_peer(id, Some("does not read what it is sent".into()));
            return None;
        }
        self.dirty.insert(id);
        self.peers.get_mut(&id)
    }

    /// Closes a connection once what is queued for it has been sent.
    pub(crate) fn close(&mut self, id: u64) {
        if let Some(peer) = self.peers.get_mut(&id) {
            peer.closing = true;
            self.dirty.insert(id);
        }
    }

    pub(super) fn flush(&mut self, id: u64) {
        let Some(peer) = self.peers.get_mut(&id) else {
            return;
        };
        let before = peer.end.backlog();
        match peer.end.flush() {
            Ok(true) if peer.closing => self.drop_peer(id, None),
            Ok(true) => {
                peer.unsent_runs.clear();
                peer.unsent_barrier = false;
                if peer.blocked.take().is_some() {
                    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort epoll write-interest clear after flush drained
                    let _ = self.poller.set_write(&peer.end, id, false);
                    self.blocked.remove(&id);
                    // There may be more to tell it.
                    self.resume.push(id);
                }
            }
            Ok(false) => {
                if peer.end.backlog().saturating_sub(peer.end.urgent_backlog()) == 0 {
                    peer.unsent_runs.clear();
                    peer.unsent_barrier = false;
                }
                if peer.blocked.is_none() {
                    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort epoll write-interest set; stalled timer bounds recovery
                    let _ = self.poller.set_write(&peer.end, id, true);
                    self.blocked.insert(id);
                }
                if peer.blocked.is_none() || peer.end.backlog() < before {
                    peer.blocked = Some(Instant::now());
                }
            }
            // It has left without its answers. What it said before is still taken in.
            Err(_) if peer.more => {}
            Err(_) => self.drop_peer(id, None),
        }
        self.account(id);
    }

    /// Takes a connection out of the loop.
    pub(super) fn forget_peer(&mut self, id: u64) -> Option<Peer> {
        let peer = self.peers.remove(&id)?;
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort fd deregistration before Peer drop closes it
        let _ = self.poller.remove(&peer.end);
        if peer.held {
            self.readers.disconnected(id);
        }
        self.forget_waiting(id);
        self.seats.free(peer.user);
        self.shares.hold(peer.user, peer.noted, 0);
        self.feed.leave(id);
        self.blocked.remove(&id);
        self.dirty.remove(&id);
        Some(peer)
    }

    pub(crate) fn drop_peer(&mut self, id: u64, why: Option<String>) {
        let Some(peer) = self.forget_peer(id) else {
            return;
        };
        match peer.role {
            Is::Node(node) => {
                self.cancels.disconnected(id);
                if self.nodes.get(&node) == Some(&id) {
                    self.nodes.remove(&node);
                    let name = self.node_name(node);
                    self.log
                        .line(format_args!("lost the connection to node {name}"));
                }
                let conn = ConnId(id);
                self.inbox.push(Input::NodeLost { conn, node });
            }
            // One that was refused may have entered a scope before.
            Is::Client(..) | Is::Refused(..) | Is::Holder(_) => {
                self.inbox.push(Input::Closed(ConnId(id)));
            }
            Is::New | Is::Foreign | Is::Arriving | Is::Step(_) | Is::Outdated | Is::TurnedAway => {}
        }
        if let Some(why) = why {
            self.log
                .sparingly(format_args!("closed a connection that {why}"));
        }
        if self.paused.is_some() {
            self.paused = Some(Instant::now());
        }
    }

    /// Kills overdue hooks, accepts again after a pause and gives up on clients that say or
    /// take nothing.
    pub(super) fn expire(&mut self) {
        self.hooks.expire();
        self.plugins.expire(&self.poller);
        if self.paused.is_some_and(|until| until <= Instant::now()) {
            self.paused = None;
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort listener re-registration after pause window
            let _ = self.poller.add(&self.listener, LISTENER, false);
        }
        while let Some(&(since, id)) = self.fresh.front() {
            let vague = self.peers.get(&id).is_some_and(|p| p.role.is_vague());
            if vague && since.elapsed() < QUIET {
                break;
            }
            self.fresh.pop_front();
            if vague {
                self.drop_peer(id, Some("does not say what it is for".into()));
            }
        }
        let stalled = |id: &&u64| {
            let since = self.peers.get(id).and_then(|p| p.blocked);
            since.is_some_and(|since| since.elapsed() >= STALLED)
        };
        let gone: Vec<u64> = self.blocked.iter().filter(stalled).copied().collect();
        for id in gone {
            self.drop_peer(id, Some("takes nothing of what it is sent".into()));
        }
    }
}
