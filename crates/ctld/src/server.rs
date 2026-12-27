//! The event loop: what the controller keeps, one turn of it, and its start, reload and stop.

mod connections;
mod nodes;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use purr_core::event::Event;
use purr_core::ids::NodeIdx;
use purr_core::machine::{Core, Effect, Input};
use purr_core::msg::{CtlMsg, JobEvent, Reply};
use purr_core::sched;
use purr_core::scope::is_within;
use purr_core::time::Time;
use purr_core::view::Answer;
use purr_net::poll::{Poller, Ready, Waker};
use purr_net::seats::{Seats, more_descriptors};
use purr_net::tunnel::{node_addresses, silence};
use purr_net::{Endpoint, Listener, ServerMsg, paths};
use purr_store::Store;
use purr_sys::os::sd_notify;
use rustix::process::Signal;

use crate::feed::Feed;
use crate::hooks::{self, Held, Hooks, Kind};
use crate::log::Log;
use crate::query::Layout;
use crate::quota::Quota;
use crate::reader::{Answered, Readers};
use crate::requests::{Answers, Asked, operators};
use crate::shares::Shares;
use crate::sight;
use crate::{Options, Settings};

pub(crate) use connections::Is;
use connections::{Peer, QUIET, STALLED};

const LISTENER: u64 = 0;
/// The store has made something durable, or a reader has an answer.
const WAKE: u64 = 1;
const STOP: u64 = 2;
const SIGNALS: u64 = 3;
const FIRST_CONNECTION: u64 = 16;

/// How long a stopping controller waits for hooks and for output to be taken.
const GRACE: Duration = Duration::from_secs(5);

pub(crate) fn now() -> Time {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    Time(since.unwrap_or_default().as_millis() as i64)
}

/// What waits for the log.
struct Batch {
    ticket: u64,
    /// The position of its last event.
    position: u64,
    effects: Vec<Effect>,
    answers: Answers,
    /// The scopes that ended with it: user and path.
    ended: Vec<(u32, String)>,
}

/// Counters for `sdiag`.
#[derive(Default)]
pub(crate) struct Counters {
    pub(crate) submitted: u64,
    pub(crate) started: u64,
    pub(crate) finished: u64,
    /// Last, longest and total time in the scheduler, in microseconds.
    pub(crate) sched_us: [u64; 3],
    requests: BTreeMap<&'static str, (u64, u64)>,
    /// When they were last reset, and what the scheduler and the log had counted by then:
    /// those count on, and only what they counted since is told.
    pub(crate) since: Option<Time>,
    sched_base: sched::Stats,
    log_base: [u64; 3],
}

impl Counters {
    fn event(&mut self, event: &Event) {
        match event {
            Event::Submitted { tasks, .. } => self.submitted += tasks.len().max(1) as u64,
            Event::Started { .. } => self.started += 1,
            Event::Finished { .. } => self.finished += 1,
            _ => {}
        }
    }

    pub(crate) fn request(&mut self, kind: &'static str, took: Duration) {
        let entry = self.requests.entry(kind).or_default();
        entry.0 += 1;
        entry.1 += took.as_micros() as u64;
    }

    pub(crate) fn requests(&self) -> Vec<(String, u64, u64)> {
        let list = self.requests.iter();
        list.map(|(k, (n, us))| ((*k).to_owned(), *n, *us))
            .collect()
    }

    /// Starts counting anew, as `sdiag --reset` asks.
    pub(crate) fn reset(&mut self, now: Time, sched: sched::Stats, log: [u64; 3]) {
        *self = Self {
            since: Some(now),
            sched_base: sched,
            log_base: log,
            ..Self::default()
        };
    }

    pub(crate) fn sched_since(&self, all: sched::Stats) -> sched::Stats {
        let base = self.sched_base;
        sched::Stats {
            full_passes: all.full_passes.saturating_sub(base.full_passes),
            continued: all.continued.saturating_sub(base.continued),
            examined: all.examined.saturating_sub(base.examined),
            remembered: all.remembered.saturating_sub(base.remembered),
            started: all.started.saturating_sub(base.started),
            planned: all.planned.saturating_sub(base.planned),
        }
    }

    pub(crate) fn log_since(&self, all: [u64; 3]) -> [u64; 3] {
        std::array::from_fn(|i| all[i].saturating_sub(self.log_base[i]))
    }
}

pub(crate) struct Server {
    pub(crate) core: Core,
    pub(crate) store: Store,
    poller: Poller,
    listener: Listener,
    wake: Waker,
    stop: Waker,
    signals: Option<Waker>,
    pub(crate) peers: HashMap<u64, Peer>,
    next_peer: u64,
    seats: Seats,
    pub(crate) shares: Shares,
    pub(crate) quota: Quota,
    /// Connections in the order in which they came, until they have said what they are for.
    fresh: VecDeque<(Instant, u64)>,
    /// Connections that have something to take and do not.
    blocked: BTreeSet<u64>,
    /// The connection to each registered node.
    nodes: HashMap<NodeIdx, u64>,
    /// Login names by user id, as far as they were looked up.
    pub(crate) names: HashMap<u32, Arc<str>>,
    pub(crate) feed: Feed,
    /// What waits for the log, oldest first.
    batches: VecDeque<Batch>,
    /// The ticket of the latest commit.
    pub(crate) committed: u64,
    /// Blobs were put since the last commit.
    pub(crate) stored: bool,
    /// Answers of the readers that wait for the log.
    read: Vec<Answered>,
    /// What the controller has to tell the state machine next.
    pub(crate) inbox: Vec<Input>,
    /// When usage is reset next (`PriorityUsageResetPeriod`).
    pub(crate) reset_at: Option<Time>,
    /// Connections that may have messages left to decode.
    resume: Vec<u64>,
    /// Connections with output to send.
    dirty: BTreeSet<u64>,
    hooks: Hooks,
    pub(crate) readers: Readers,
    /// What the answers say about the cluster.
    pub(crate) layout: Layout,
    pub(crate) log: Log,
    pub(crate) counters: Counters,
    load: Box<dyn FnMut() -> Result<Settings, String>>,
    pub(crate) uid: u32,
    pub(crate) options: Options,
    stopping: Option<Instant>,
    /// Not accepting until then, for lack of descriptors.
    paused: Option<Instant>,
}

/// Creates a directory that only its owner may change, or checks that it is one.
fn own_directory(dir: &Path, uid: u32, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    let with = |e: io::Error| io::Error::new(e.kind(), format!("{}: {e}", dir.display()));
    let mut builder = std::fs::DirBuilder::new();
    builder
        .recursive(true)
        .mode(mode)
        .create(dir)
        .map_err(with)?;
    let meta = std::fs::metadata(dir).map_err(with)?;
    if (meta.uid() != uid && meta.uid() != 0) || meta.mode() & 0o002 != 0 {
        let why = "belongs to another user or can be written to by anyone";
        return Err(with(io::Error::other(why)));
    }
    Ok(())
}

impl Server {
    pub(crate) fn new(
        mut load: Box<dyn FnMut() -> Result<Settings, String>>,
        options: Options,
        stop: Waker,
        signals: Option<Waker>,
    ) -> io::Result<Self> {
        let settings = load().map_err(io::Error::other)?;
        let uid = rustix::process::geteuid().as_raw();
        let seats = Seats::new(more_descriptors());
        own_directory(&options.run_dir, uid, if uid == 0 { 0o755 } else { 0o700 })?;
        own_directory(&options.state_dir, uid, 0o700)?;

        let wake = Waker::new()?;
        let durable = wake.clone();
        let notify = move || durable.wake();
        let store_options = purr_store::Options::default();
        let (store, state) = Store::open(&options.state_dir, store_options, notify)
            .map_err(|e| io::Error::other(e.to_string()))?;
        store.history().keep_for(settings.keep_history);
        let slurm_user = settings.slurm_user.map(|(uid, _)| uid);
        let feed = Feed::new(state.applied);
        let core = Core::new(operators(settings.cluster, uid, slurm_user), state, now());

        let socket = paths::controller(&options.run_dir);
        let mode = if uid == 0 { 0o666 } else { 0o600 };
        let listener = Listener::bind(&socket, mode)
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", socket.display())))?;
        let poller = Poller::new()?;
        poller.add(&listener, LISTENER, false)?;
        poller.add(&wake, WAKE, false)?;
        poller.add(&stop, STOP, false)?;
        if let Some(signals) = &signals {
            poller.add(signals, SIGNALS, false)?;
        }

        let readers = Readers::start(&wake)?;
        let mut hooks = Hooks::default();
        hooks.user = settings.slurm_user.filter(|_| uid == 0);
        let mut log = Log::default();
        log.set_path(settings.log_file);
        for notice in &settings.notices {
            log.line(notice);
        }
        let mut server = Self {
            layout: Layout::of(&core),
            core,
            store,
            poller,
            listener,
            wake,
            stop,
            signals,
            peers: HashMap::new(),
            next_peer: FIRST_CONNECTION,
            seats,
            shares: Shares::default(),
            quota: Quota::default(),
            fresh: VecDeque::new(),
            blocked: BTreeSet::new(),
            nodes: HashMap::new(),
            names: HashMap::new(),
            feed,
            batches: VecDeque::new(),
            committed: 0,
            stored: false,
            read: Vec::new(),
            inbox: Vec::new(),
            reset_at: None,
            resume: Vec::new(),
            dirty: BTreeSet::new(),
            hooks,
            readers,
            log,
            counters: Counters::default(),
            load,
            uid,
            options,
            stopping: None,
            paused: None,
        };
        if let Some(node) = server.options.node.take() {
            server.take_in(Endpoint::new(node)?);
        }
        server.plan_reset();
        // What the state machine noted while it took in the configuration.
        server.commit(Vec::new(), Vec::new());
        server.release();
        server.name_nodes();
        // Only now is there a socket to carry other hosts to.
        if let (Some(tunnel), Some(port)) = (&server.options.tunnel, server.options.port.take()) {
            tunnel.exit(port, socket);
        }
        Ok(server)
    }

    /// Tells the tunnel where the nodes are, for its gate, and what this cluster is called,
    /// which a host of another cluster has to have meant.
    fn name_nodes(&self) {
        if let Some(tunnel) = &self.options.tunnel {
            tunnel.cluster(&self.core.config().name);
            tunnel.nodes(node_addresses(self.core.config()));
            tunnel.silence(silence(self.core.config()));
        }
    }

    pub(crate) fn run(mut self) -> io::Result<()> {
        let version = env!("CARGO_PKG_VERSION");
        let cluster = &self.core.config().name;
        self.log.line(format_args!(
            "purr {version} controller of cluster {cluster} is ready"
        ));
        sd_notify("READY=1");
        let mut ready = Vec::new();
        while !self.done() {
            self.poller.wait(self.timeout(), &mut ready)?;
            self.turn(&ready);
        }
        if !self.hooks.idle() {
            self.log
                .line("stopping with hooks still running or waiting");
        }
        // The socket stays, for commands to see that a controller belongs here: they wait a
        // moment for the next one.
        self.log.line("stopped");
        Ok(())
    }

    /// Takes in what has happened, lets the state machine decide, stores the decisions and
    /// carries out what has become durable.
    fn turn(&mut self, ready: &[Ready]) {
        let (mut asked, mut answers) = (Vec::new(), Vec::new());
        self.shares.new_turn();
        for r in ready {
            match r.token {
                LISTENER => self.accept(),
                WAKE => {
                    self.wake.clear();
                    self.read.extend(self.readers.answers());
                }
                STOP => {
                    self.stop.clear();
                    self.begin_stop();
                }
                SIGNALS => {
                    if let Some(signals) = &self.signals {
                        signals.clear();
                    }
                    self.signals(purr_sys::signal::take());
                }
                token if token >= hooks::TOKENS => {
                    if let Some(finished) = self.hooks.exited(token, &self.poller) {
                        self.hook_done(finished);
                    }
                }
                id => self.ready(id, *r, &mut asked, &mut answers),
            }
        }
        // Each once, in the order in which they were noted.
        let mut seen = HashSet::new();
        for id in std::mem::take(&mut self.resume) {
            if seen.insert(id) {
                self.advance(id, &mut asked, &mut answers);
            }
        }
        self.reset_when_due();
        for input in std::mem::take(&mut self.inbox) {
            self.core.handle(now(), input);
        }
        self.expire();
        self.settle();
        self.commit(asked, answers);
        self.release();
        self.tell();
        for finished in self.hooks.start(&self.poller) {
            self.hook_done(finished);
        }
        for id in std::mem::take(&mut self.dirty) {
            self.flush(id);
        }
    }

    fn timeout(&self) -> Option<Duration> {
        if !self.resume.is_empty() || !self.inbox.is_empty() {
            return Some(Duration::ZERO);
        }
        let until = |at: Time| {
            let wait = (at.0 - now().0).max(0) as u64;
            Instant::now() + Duration::from_millis(wait)
        };
        let timer = self.core.next_deadline().map(until);
        let blocked = self.blocked.iter().filter_map(|id| self.peers.get(id));
        let stalled = blocked.filter_map(|p| p.blocked).min();
        let next = [
            timer,
            self.reset_at.map(until),
            stalled.map(|since| since + STALLED),
            self.fresh.front().map(|(since, _)| *since + QUIET),
            self.hooks.deadline(),
            self.paused,
            self.stopping,
        ];
        let next = next.into_iter().flatten().min()?;
        Some(next.saturating_duration_since(Instant::now()))
    }

    fn settle(&mut self) {
        let before = self.core.scheduler().stats();
        let started = Instant::now();
        self.core.settle(now());
        let after = self.core.scheduler().stats();
        if (after.full_passes, after.continued) != (before.full_passes, before.continued) {
            let us = started.elapsed().as_micros() as u64;
            let [_, longest, total] = self.counters.sched_us;
            self.counters.sched_us = [us, longest.max(us), total + us];
        }
    }

    /// Stores the events of a batch and queues what has to wait for them.
    fn commit(&mut self, asked: Asked, mut answers: Answers) {
        let out = self.core.take();
        if let Some(e) = out.fatal {
            self.log.line(format_args!(
                "internal error, stopping before it is stored: {e}"
            ));
            std::process::abort();
        }
        let mut ended = Vec::new();
        for event in &out.events {
            self.counters.event(event);
            self.store.append(event);
            if let Event::ScopeEnded { uid, path, .. } = event {
                ended.push((*uid, path.clone()));
            }
        }
        self.feed.note(&out.events, self.core.state(), now());
        // Blobs count too: those of a submission that is refused would otherwise stay in
        // memory for as long as nothing else happens.
        let mut wrote = std::mem::take(&mut self.stored) || !out.events.is_empty();
        for effect in &out.effects {
            if let Effect::History(job) = effect {
                self.store.append_history(job);
                wrote = true;
            }
        }
        if wrote {
            self.committed = self.store.commit();
            self.store.maybe_snapshot(self.core.state());
        }
        // Questions are answered from the state with everything of this batch in it, and the
        // answers are given when that is on disk.
        for (id, query, caller, length) in asked {
            self.answer(id, query, length, &caller, &mut answers);
        }
        if !out.events.is_empty() || !out.effects.is_empty() || !answers.is_empty() {
            self.batches.push_back(Batch {
                ticket: self.committed,
                position: self.core.state().applied,
                effects: out.effects,
                answers,
                ended,
            });
        }
    }

    /// Carries out what has waited for the log long enough.
    fn release(&mut self) {
        let durable = self.store.durable();
        while let Some(batch) = self.batches.pop_front_if(|b| b.ticket <= durable) {
            for effect in batch.effects {
                self.perform(effect);
            }
            for (id, frame) in batch.answers {
                self.deliver(id, frame);
            }
            for (uid, path) in batch.ended {
                self.dismiss(uid, &path);
            }
            self.feed.stored(batch.position);
        }
        let (ready, waiting) = std::mem::take(&mut self.read)
            .into_iter()
            .partition::<Vec<_>, _>(|a| a.ticket <= durable);
        self.read = waiting;
        for answer in ready {
            self.counters.request(answer.kind, answer.took);
            if let Some(why) = answer.failure {
                self.log.line(why);
            }
            self.deliver(answer.conn, answer.frame);
        }
    }

    /// Passes on what is new to those who follow. One that has not taken everything yet is
    /// told the rest when it has.
    fn tell(&mut self) {
        for id in self.feed.behind() {
            if self.peers.get(&id).is_some_and(|p| p.end.backlog() == 0)
                && let Some(view) = self.feed.next(id)
            {
                self.send(id, &ServerMsg::Answer(Answer::News(view)));
            }
        }
    }

    fn perform(&mut self, effect: Effect) {
        match effect {
            Effect::Reply(conn, reply) => self.reply(conn.0, reply),
            Effect::Accept(conn, node) => self.accept_node(conn.0, node),
            Effect::Refuse(conn, why) => {
                self.send(conn.0, &CtlMsg::Refused(why));
                self.close(conn.0);
            }
            Effect::ToNode(node, msg) => self.forward(node, msg),
            Effect::Launch { node, rank, info } => {
                if let Some(held) = self.hooks.hold(Held { node, rank, info }) {
                    self.launch(held.node, held.rank, held.info);
                }
            }
            // Stored with the events.
            Effect::History(_) => {}
            Effect::Prolog(job) => self.hook(Kind::Prolog, &job),
            Effect::Epilog(job) => self.hook(Kind::Epilog, &job),
            Effect::Log(text) => self.log.line(text),
        }
    }

    /// Sends away those who only hold a scope open that is over now, or one around it, so
    /// that they learn of it without asking.
    fn dismiss(&mut self, uid: u32, ended: &str) {
        let held = |peer: &Peer| {
            let Is::Client(caller) = &peer.role else {
                return false;
            };
            let scope = caller.scope.as_deref();
            caller.cred.uid == uid && scope.is_some_and(|s| is_within(s, ended))
        };
        let peers = self.peers.iter().filter(|(_, p)| p.visiting && held(p));
        let gone: Vec<u64> = peers.map(|(id, _)| *id).collect();
        for id in gone {
            self.close(id);
        }
    }

    fn reply(&mut self, id: u64, mut reply: Reply) {
        let Some(peer) = self.peers.get_mut(&id) else {
            return;
        };
        if let Is::Client(caller) = &peer.role {
            sight::censor(&mut reply, caller, self.core.is_operator(caller));
        }
        let Is::Holder(told) = &mut peer.role else {
            return self.send(id, &ServerMsg::Reply(reply));
        };
        // A holder hears of nothing but whether the job is there.
        let over = matches!(
            reply,
            Reply::Refused(_) | Reply::Event(JobEvent::Finished(_))
        );
        let first = !std::mem::replace(told, true);
        if (first || over) && !peer.closing {
            self.hold_answer(id, !over);
        }
    }

    // --- signals and the configuration ------------------------------------------------

    fn signals(&mut self, arrived: u64) {
        let has = |signal: Signal| arrived & (1 << signal.as_raw()) != 0;
        if has(Signal::HUP) {
            // The reason for a failure is logged, and the old configuration stays.
            let _ = self.reload();
        }
        if has(Signal::USR2) {
            self.log.reopen();
        }
        if has(Signal::TERM) || has(Signal::INT) {
            self.begin_stop();
        }
    }

    pub(crate) fn reload(&mut self) -> Result<(), String> {
        let settings = (self.load)().inspect_err(|e| {
            self.log
                .line(format_args!("the configuration was not changed: {e}"));
        })?;
        self.store.history().keep_for(settings.keep_history);
        self.log.set_path(settings.log_file);
        for notice in &settings.notices {
            self.log.line(notice);
        }
        self.hooks.user = settings.slurm_user.filter(|_| self.uid == 0);
        let slurm_user = settings.slurm_user.map(|(uid, _)| uid);
        let cluster = operators(settings.cluster, self.uid, slurm_user);
        self.core
            .handle(now(), Input::Configured(Box::new(cluster)));
        self.layout = Layout::of(&self.core);
        self.plan_reset();
        self.name_nodes();
        self.log.line("configuration read again");
        Ok(())
    }

    /// The controller ends once what it has taken in is stored and answered and its hooks are
    /// done. It goes on serving until then: hooks call back into it.
    pub(crate) fn begin_stop(&mut self) {
        if self.stopping.is_none() {
            self.log.line("stopping; jobs are not touched");
            sd_notify("STOPPING=1");
            self.stopping = Some(Instant::now() + GRACE);
        }
    }

    fn done(&self) -> bool {
        self.stopping.is_some_and(|deadline| {
            let idle = self.batches.is_empty()
                && self.inbox.is_empty()
                && self.hooks.idle()
                && self.peers.values().all(|p| p.end.backlog() == 0);
            idle || deadline <= Instant::now()
        })
    }
}
