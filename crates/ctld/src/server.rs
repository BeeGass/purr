//! The event loop: what the controller keeps, one turn of it, and its start, reload and stop.

mod cancellation;
mod connections;
mod flow;
#[cfg(test)]
mod latency;
mod mail;
mod nodes;
mod plugins;
mod sizing;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::io;
use std::os::unix::fs::MetadataExt;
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
use crate::plugins::{Plugins, TOKENS as PLUGIN_TOKENS, Users};
use crate::query::Layout;
use crate::quota::Quota;
use crate::reader::{Answered, Readers};
use crate::requests::{Answers, Asked, operators};
use crate::shares::Shares;
use crate::sight;
use crate::sites;
use crate::tokens::Keyring;
use crate::{Options, Settings};

pub(crate) use connections::Is;
use connections::{Peer, QUIET, STALLED};
use plugins::Partitions;

const LISTENER: u64 = 0;
/// The store has made something durable, or a reader has an answer.
const WAKE: u64 = 1;
const STOP: u64 = 2;
const SIGNALS: u64 = 3;
const FIRST_CONNECTION: u64 = sites::END;

/// How long a stopping controller waits for hooks and for output to be taken.
const GRACE: Duration = Duration::from_secs(5);

pub(crate) fn now() -> Time {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    Time(since.unwrap_or_default().as_millis() as i64)
}

/// What waits for the log.
struct Batch {
    ticket: u64,
    news: Vec<Arc<purr_core::news::News>>,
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
    mailer: mail::Worker,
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
    /// The key for tokens, if they are used.
    pub(crate) tokens: Option<Keyring>,
    pub(crate) federation_key: Option<Keyring>,
    pub(crate) sites: sites::Exchange,
    /// How often the key has changed, which takes back the tokens of the old one.
    pub(crate) key_changes: u64,
    /// Connections in the order in which they came, until they have said what they are for.
    fresh: VecDeque<(Instant, u64)>,
    /// Connections that have something to take and do not.
    blocked: BTreeSet<u64>,
    /// The connection to each registered node.
    nodes: HashMap<NodeIdx, u64>,
    /// Identity of the last seed. The weak reference cannot retain a grant.
    launch_seed: Option<(std::sync::Weak<purr_core::msg::RunInfo>, u8, [u8; 32])>,
    /// Volatile openings, link identities and bounded delivery retries.
    cancels: cancellation::Cancellations,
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
    /// The plugins of the controller, what they are told of the partitions, and the names of
    /// users that they have been told.
    plugins: Plugins,
    partitions: Partitions,
    users: Users,
    pub(crate) readers: Readers,
    pub(crate) read_batch: Option<Arc<crate::reader::ReadBatch>>,
    pub(crate) inventory: Option<Arc<purr_core::view::ClusterView>>,
    pub(crate) config_source: Option<Arc<purr_conf::ConfigSource>>,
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

fn federation_key(
    settings: &crate::Settings,
    owners: &[u32],
    tokens: Option<&Keyring>,
) -> Result<Option<Keyring>, String> {
    let Some(file) = &settings.federation_key else {
        if settings.cluster.params.federation.is_some() {
            return Err("federation requires a signing key".into());
        }
        return Ok(None);
    };
    let info = std::fs::symlink_metadata(file).map_err(|e| e.to_string())?;
    if !info.is_file() || info.mode() & 0o077 != 0 {
        return Err("a federation key must be a private regular file".into());
    }
    let settings = crate::TokenSettings {
        key_file: file.clone(),
        ..crate::TokenSettings::default()
    };
    let key = Keyring::load(&settings, owners)?;
    if tokens.is_some_and(|t| t.key() == key.key()) {
        return Err("federation and login credentials require different keys".into());
    }
    Ok(Some(key))
}

impl Server {
    pub(crate) fn new(
        load: Box<dyn FnMut() -> Result<Settings, String>>,
        options: Options,
        stop: Waker,
        signals: Option<Waker>,
    ) -> io::Result<Self> {
        Self::with_notification(load, options, stop, signals, || {})
    }

    fn with_notification(
        mut load: Box<dyn FnMut() -> Result<Settings, String>>,
        options: Options,
        stop: Waker,
        signals: Option<Waker>,
        after_sync: impl Fn() + Send + 'static,
    ) -> io::Result<Self> {
        let mut settings = load().map_err(io::Error::other)?;
        let uid = rustix::process::geteuid().as_raw();
        let seats = Seats::new(more_descriptors());
        own_directory(&options.run_dir, uid, if uid == 0 { 0o755 } else { 0o700 })?;
        own_directory(&options.state_dir, uid, 0o700)?;

        let wake = Waker::new()?;
        let durable = wake.clone();
        let notify = move || {
            durable.wake();
            after_sync();
        };
        let store_options = purr_store::Options::default();
        let (store, state) = Store::open_with_events(
            &options.state_dir,
            store_options,
            settings.cluster.params.keep_events,
            notify,
        )
        .map_err(|e| io::Error::other(e.to_string()))?;
        if !purr_core::equipment::compatible(&settings.cluster, &state) {
            return Err(io::Error::other(
                "memory pool policy conflicts with saved allocations",
            ));
        }
        if settings.cluster.params.node.require_tenant
            && state
                .jobs
                .iter()
                .any(|j| j.end.is_none() && j.spec.tenant.is_none())
        {
            return Err(io::Error::other(
                "RequireTenant conflicts with existing unprotected jobs. Complete them under the original configuration first.",
            ));
        }
        if !state.federation.compatible(
            settings.cluster.params.federation.as_ref(),
            &settings.cluster.name,
        ) {
            return Err(io::Error::other(
                "federation identity or membership conflicts with the saved job bindings",
            ));
        }
        store.history().keep_for(settings.keep_history);
        let slurm_user = settings.slurm_user.map(|(uid, _)| uid);
        mail::configure(&mut settings, uid);
        let tokens = settings
            .tokens
            .as_ref()
            .map(|t| Keyring::load(t, &[uid, slurm_user.unwrap_or(uid)]))
            .transpose()
            .map_err(io::Error::other)?;
        let federation_key = federation_key(
            &settings,
            &[uid, slurm_user.unwrap_or(uid)],
            tokens.as_ref(),
        )
        .map_err(io::Error::other)?;
        let feed = Feed::new(store.journal().clone());
        let core = Core::with_news(operators(settings.cluster, uid, slurm_user), state, now());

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
            mailer: mail::Worker::Idle,
            layout: Layout::of(&core),
            sites: sites::Exchange::new(&core, now()),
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
            tokens,
            federation_key,
            key_changes: 0,
            fresh: VecDeque::new(),
            blocked: BTreeSet::new(),
            nodes: HashMap::new(),
            launch_seed: None,
            cancels: cancellation::Cancellations::default(),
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
            plugins: Plugins::default(),
            partitions: Partitions::default(),
            users: Users::default(),
            readers,
            read_batch: None,
            inventory: None,
            config_source: settings.source,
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
        server.configure_plugins(settings.slurm_user);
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
        // A completed sync must not wait behind another turn's unrelated
        // socket processing, plugin work, or placement calculations.
        if !self.batches.is_empty() {
            self.release_batches(self.store.durable());
        }
        for r in ready {
            match r.token {
                LISTENER => self.accept(),
                WAKE => {
                    self.wake.clear();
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
                sites::FIRST..sites::END => {
                    self.sites
                        .ready(r.token, self.federation_key.as_ref(), now());
                }
                token if token >= hooks::TOKENS => {
                    if let Some(finished) = self.hooks.exited(token, &self.poller) {
                        self.hook_done(finished);
                    }
                }
                token if token >= PLUGIN_TOKENS => self.plugins.ready(*r, &self.poller),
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
        self.plugins_answered(&mut answers);
        if self.core.decided_race() {
            // All losers were selected by one complete transition. Let the
            // writer sync that transition in parallel with the next pass.
            // The release path still checks its ticket just like any other.
            self.commit(Vec::new(), Vec::new());
        }
        self.advance_mail();
        self.settle();
        if !self.batches.is_empty() {
            self.release_batches(self.store.durable());
        }
        self.commit(asked, answers);
        self.release();
        self.retry_cancels(Instant::now());
        if self.stopping.is_none() && self.federation_key.is_some() {
            self.sites.tick(
                &self.core,
                self.federation_key.as_ref(),
                &self.options.run_dir,
                &self.poller,
                now(),
            );
        }
        self.tell();
        for finished in self.hooks.start(&self.poller) {
            self.hook_done(finished);
        }
        self.pump_plugins();
        for id in std::mem::take(&mut self.dirty) {
            self.flush(id);
        }
    }

    fn timeout(&self) -> Option<Duration> {
        if !self.resume.is_empty() || !self.inbox.is_empty() || self.plugins.has_answers() {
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
            self.mail_deadline().map(until),
            self.cancels.deadline(),
            self.plugins.deadline(),
            if self.stopping.is_none() {
                self.sites.deadline()
            } else {
                None
            },
            self.paused,
            self.stopping,
        ];
        let next = next.into_iter().flatten().min()?;
        Some(next.saturating_duration_since(Instant::now()))
    }

    fn settle(&mut self) {
        let before = self.core.scheduler().stats();
        let started = Instant::now();
        if self.core.config().params.node.trace_phases {
            self.core
                .settle_measured(now(), || started.elapsed().as_micros() as u64);
        } else {
            self.core.settle(now());
        }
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
        let news = out.news;
        self.store
            .append_news(&out.events, self.core.state(), &news);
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
        if self
            .read_batch
            .as_ref()
            .is_some_and(|batch| !batch.reusable(&self.core, &self.layout, now()))
        {
            self.read_batch = None;
        }
        for (id, query, caller, length) in asked {
            self.answer(id, query, length, &caller, &mut answers);
        }
        // Live readings can change independently of the job table.
        self.inventory = None;
        if !out.events.is_empty() || !out.effects.is_empty() || !answers.is_empty() {
            self.batches.push_back(Batch {
                ticket: self.committed,
                news,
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
        self.release_batches(durable);
        self.release_reads(durable);
    }

    fn release_batches(&mut self, durable: u64) {
        while let Some(batch) = self
            .batches
            .pop_front_if(|b| flow::ready(b.ticket, durable))
        {
            let mut urgent = BTreeSet::new();
            let mut replies = Vec::new();
            for effect in batch.effects {
                if !batch.ended.is_empty() && matches!(effect, Effect::Reply(..)) {
                    // Fan out withdrawals before serializing potentially
                    // large watcher replies. Keep each client's FIFO order.
                    replies.push(effect);
                    continue;
                }
                if let Effect::ToNode(
                    node,
                    CtlMsg::End {
                        cause: purr_core::job::EndCause::ScopeEnded,
                        ..
                    },
                ) = &effect
                    && let Some(&id) = self.nodes.get(node)
                {
                    urgent.insert(id);
                }
                self.perform(effect);
            }
            self.cancels.end_batch();
            // Preserve socket FIFO, including earlier launches, but flush a
            // race fan-out ahead of large query replies and subscriber work.
            for id in urgent {
                if self.dirty.remove(&id) {
                    self.flush(id);
                }
            }
            for effect in replies {
                self.perform(effect);
            }
            for (id, frame) in batch.answers {
                self.deliver(id, frame);
            }
            for (uid, path) in batch.ended {
                self.dismiss(uid, &path);
            }
            self.feed.stored(batch.position, &batch.news);
            self.release_mail(batch.position);
        }
    }

    /// Each worker result retains its own durability fence. Bound both
    /// pending frames during a stalled sync and fresh drain work per turn.
    fn release_reads(&mut self, durable: u64) {
        let mut held = 0;
        for answer in std::mem::take(&mut self.read) {
            held += self.release_read(durable, answer);
        }
        let (mut count, mut bytes) = (0, 0);
        loop {
            match flow::next(self.read.len(), held, count, bytes) {
                flow::Action::Wait => break,
                flow::Action::Wake => {
                    // A coalesced wake can represent more answers than fit now.
                    self.wake.wake();
                    break;
                }
                flow::Action::Take => {}
            }
            let Some(answer) = self.readers.next() else {
                break;
            };
            count += 1;
            bytes += answer.frame.len();
            held += self.release_read(durable, answer);
        }
    }

    fn release_read(&mut self, durable: u64, answer: Answered) -> usize {
        if !self.peers.contains_key(&answer.conn) {
            return 0;
        }
        if !flow::ready(answer.ticket, durable) {
            let size = answer.frame.len();
            self.read.push(answer);
            return size;
        }
        self.counters.request(answer.kind, answer.took);
        if let Some(why) = answer.failure {
            self.log.line(why);
        }
        self.deliver(answer.conn, answer.frame);
        0
    }

    /// Passes on what is new to those who follow. One that has not taken everything yet is
    /// told the rest when it has.
    fn tell(&mut self) {
        self.end_lapsed_followers();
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
            Effect::History(job) => {
                self.cancels.forget(job.run());
                self.observe_history(&job);
            }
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
        // Effects are released only after the corresponding journal batch.
        if let Reply::Dispatch(grant) = &mut reply {
            let valid = self
                .core
                .config()
                .params
                .federation
                .as_ref()
                .is_some_and(|p| {
                    grant.route.home == self.core.config().name && grant.route.allowed(p)
                });
            if !valid
                || !self.core.state().federation.current(grant)
                || !self
                    .federation_key
                    .as_ref()
                    .is_some_and(|k| purr_net::federation::issue(k.key(), grant))
            {
                reply = Reply::Refused(purr_core::msg::ErrorCode::AccessDenied.into());
            }
        }
        let Some(peer) = self.peers.get_mut(&id) else {
            return;
        };
        if let Is::Client(caller) = &peer.role {
            sight::censor(&mut reply, caller, self.core.is_operator(caller));
            if peer.protocol != purr_core::msg::PROTOCOL {
                let mut frame = Vec::new();
                if crate::previous::encode(peer.protocol, &ServerMsg::Reply(reply), &mut frame) {
                    return self.send_encoded_reply(id, frame);
                }
                return self.wrong_version(id);
            }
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
        let mut settings = (self.load)().inspect_err(|e| {
            self.log
                .line(format_args!("the configuration was not changed: {e}"));
        })?;
        let slurm_user = settings.slurm_user.map(|(uid, _)| uid);
        let owners = [self.uid, slurm_user.unwrap_or(self.uid)];
        mail::configure(&mut settings, self.uid);
        let tokens = settings.tokens.as_ref();
        let keyring = tokens
            .map(|t| Keyring::load(t, &owners))
            .transpose()
            .inspect_err(|e| {
                self.log
                    .line(format_args!("the configuration was not changed: {e}"));
            })?;
        let key = federation_key(&settings, &owners, keyring.as_ref())?;
        if !self.core.memory_published(self.feed.published()) {
            return Err(
                "a memory release is waiting for durable publication, retry reconfigure".into(),
            );
        }
        if !purr_core::equipment::compatible(&settings.cluster, self.core.state()) {
            return Err("memory pool policy conflicts with active allocations".into());
        }
        if settings.cluster.params.node.gpu_scrub != self.core.config().params.node.gpu_scrub {
            return Err("changing GpuScrub requires offline node enrollment".into());
        }
        // Existing subscriptions and in-flight reader work retain the
        // authorization context from the start of their turn.
        if settings.cluster.params.node.require_tenant
            != self.core.config().params.node.require_tenant
        {
            return Err("changing RequireTenant requires a controller restart".into());
        }
        if self.core.config().params.federation != settings.cluster.params.federation
            || key.is_some() && self.core.config().name != settings.cluster.name
            || key.as_ref().map(Keyring::key) != self.federation_key.as_ref().map(Keyring::key)
        {
            return Err(
                "changing a federation requires an offline migration of its bindings".into(),
            );
        }
        if keyring.as_ref().map(Keyring::key) != self.tokens.as_ref().map(Keyring::key) {
            self.key_changes += 1;
        }
        self.tokens = keyring;
        self.config_source = settings.source;
        self.store.keep_events(settings.cluster.params.keep_events);
        self.store.history().keep_for(settings.keep_history);
        self.log.set_path(settings.log_file);
        for notice in &settings.notices {
            self.log.line(notice);
        }
        self.hooks.user = settings.slurm_user.filter(|_| self.uid == 0);
        let cluster = operators(settings.cluster, self.uid, slurm_user);
        self.core
            .handle(now(), Input::Configured(Box::new(cluster)));
        self.configure_plugins(settings.slurm_user);
        self.layout = Layout::of(&self.core);
        self.sites = sites::Exchange::new(&self.core, now());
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
                && self.mailer.idle()
                && self.plugins.idle()
                && self.peers.values().all(|p| p.end.backlog() == 0);
            idle || deadline <= Instant::now()
        })
    }
}
