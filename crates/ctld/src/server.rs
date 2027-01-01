//! The event loop: what the controller keeps, one turn of it, and its start, reload and stop.

mod cancellation;
mod connections;
mod floor;
mod flow;
#[cfg(test)]
mod latency;
mod mail;
#[cfg(test)]
mod modes;
mod nodes;
mod plugins;
mod sizing;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use purr_core::cluster::CommitMode;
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
use crate::requests::{Answers, Asked, OutFrame, operators};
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

/// Maximum client query messages decoded per turn while nodes are ready or
/// the scheduler is stale, preventing reader floods from starving probes.
pub(super) const QUERY_BUDGET_UNDER_PRESSURE: usize = 16;

/// Default soft SLO for race-cancellation decision-to-send latency.
pub(crate) const DEFAULT_CANCEL_SLO: Duration = Duration::from_millis(50);

/// Timing captured when a race is decided and committed.
#[derive(Clone, Copy, Debug)]
pub(super) struct RaceTiming {
    pub(super) decision_us: u64,
    pub(super) committed_at: Instant,
}

/// Internal latency and delivery telemetry for race cancellations.
/// Kept inside [`Counters`] so the frozen `StatsView` wire layout is unchanged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CancelTelemetry {
    pub(crate) race_decisions: u64,
    pub(crate) decision_max_us: u64,
    pub(crate) durability_max_us: u64,
    pub(crate) send_max_us: u64,
    pub(crate) blocked_peers: u64,
    pub(crate) disconnected_peers: u64,
    pub(crate) slo_breaches: u64,
    pub(crate) soft_slo: Duration,
}

impl Default for CancelTelemetry {
    fn default() -> Self {
        Self {
            race_decisions: 0,
            decision_max_us: 0,
            durability_max_us: 0,
            send_max_us: 0,
            blocked_peers: 0,
            disconnected_peers: 0,
            slo_breaches: 0,
            soft_slo: DEFAULT_CANCEL_SLO,
        }
    }
}

impl CancelTelemetry {
    pub(crate) fn record_decision(&mut self, decision_us: u64) {
        self.race_decisions = self.race_decisions.saturating_add(1);
        self.decision_max_us = self.decision_max_us.max(decision_us);
    }

    #[must_use]
    pub(crate) fn record_release(
        &mut self,
        decision_us: u64,
        durability_us: u64,
        send_us: u64,
        blocked: u64,
        disconnected: u64,
    ) -> bool {
        self.durability_max_us = self.durability_max_us.max(durability_us);
        self.send_max_us = self.send_max_us.max(send_us);
        self.blocked_peers = self.blocked_peers.saturating_add(blocked);
        self.disconnected_peers = self.disconnected_peers.saturating_add(disconnected);
        let total_us = decision_us
            .saturating_add(durability_us)
            .saturating_add(send_us);
        let slo_us = u64::try_from(self.soft_slo.as_micros()).unwrap_or(u64::MAX);
        if total_us > slo_us {
            self.slo_breaches = self.slo_breaches.saturating_add(1);
            true
        } else {
            false
        }
    }
}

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
    /// Race-decision timing when this batch contains an `End::Won` scope close.
    race: Option<RaceTiming>,
    /// The number of the next job after it.
    next_job: u32,
    /// What does not wait for the disk has been carried out.
    early: bool,
    /// No launch may overtake it: it lets a node in, changes one, or has a prolog to run first.
    bars: bool,
}

/// Counters for `sdiag`.
#[derive(Default)]
pub(crate) struct Counters {
    pub(crate) submitted: u64,
    pub(crate) started: u64,
    pub(crate) finished: u64,
    /// Last, longest and total time in the scheduler, in microseconds.
    pub(crate) sched_us: [u64; 3],
    pub(crate) cancel: CancelTelemetry,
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
        let soft_slo = self.cancel.soft_slo;
        *self = Self {
            since: Some(now),
            sched_base: sched,
            log_base: log,
            cancel: CancelTelemetry {
                soft_slo,
                ..CancelTelemetry::default()
            },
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
    /// Must drop before the store so the IDs writer finishes under the directory lock.
    floor: Option<floor::Floor>,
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
    /// Who waits for the disk, and who does not.
    commit_mode: CommitMode,
    /// The number that the first job of this controller could have.
    first_job: u32,
    /// Jobs may have been started without a trace before this controller.
    unsettled: bool,
    /// Answers from up to this commit may be given.
    answerable: u64,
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
    /// Remaining client query messages permitted in the current turn under pressure.
    query_budget: Option<usize>,
    /// Pending race-decision timing waiting for the next `commit()`.
    pending_race: Option<RaceTiming>,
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

        let active_ha = crate::ha::daemon_bridge::active_notifier(&options.state_dir);
        let copied = active_ha.is_some();
        let quorum_gate = active_ha.as_ref().and_then(|ha| {
            (ha.sync_mode == crate::ha::daemon_bridge::HaSyncMode::Quorum).then(|| {
                let notifier = ha.notifier.clone();
                let timeout = ha.quorum_timeout;
                Arc::new(move || notifier.wait_quorum_replicated(timeout))
                    as purr_store::QuorumGateFn
            })
        });
        let async_ha_notifier = active_ha.and_then(|ha| {
            (ha.sync_mode == crate::ha::daemon_bridge::HaSyncMode::AsyncPush).then_some(ha.notifier)
        });
        let wake = Waker::new()?;
        let durable = wake.clone();
        let notify = move || {
            durable.wake();
            if let Some(ha_notifier) = &async_ha_notifier {
                ha_notifier.notify_commit();
            }
            after_sync();
        };
        // A standby copies what this disk has, and must not be ahead of it.
        let commit_mode = if copied {
            CommitMode::Disk
        } else {
            settings.commit_mode
        };
        let commits = purr_store::Commits {
            gate: quorum_gate,
            front: (commit_mode != CommitMode::Disk).then_some(options.run_dir.as_path()),
        };
        let store_options = purr_store::Options::default();
        let _nocow = purr_sys::nocow::set_nocow_dir(&options.state_dir).unwrap_or(false);
        let (store, mut state) = Store::open_as(
            &options.state_dir,
            store_options,
            settings.cluster.params.keep_events,
            Some(purr_sys::os::pwrite_dsync),
            commits,
            notify,
        )
        .map_err(|e| io::Error::other(e.to_string()))?;
        // Whatever the mode is now: what counts is the one before.
        let left = floor::left(&options.state_dir)?;
        let floor = (commit_mode != CommitMode::Disk)
            .then(|| floor::Floor::new(&options.state_dir, left.first, commit_mode, wake.clone()))
            .transpose()?;
        state.next_job = state.next_job.max(left.first);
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
        store.node_history().keep_for(settings.keep_history);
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
        let mut core = Core::with_news(operators(settings.cluster, uid, slurm_user), state, now());
        if left.doubt {
            core.doubt();
        }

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
        if commit_mode != settings.commit_mode {
            log.line("warning: with a standby controller, CommitMode is disk");
        }
        if left.doubt {
            log.line(
                "the machine lost its power: jobs start once all nodes have said what they run",
            );
        }
        let mut server = Self {
            commit_mode,
            first_job: left.first,
            unsettled: left.doubt,
            floor,
            answerable: 0,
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
            query_budget: None,
            pending_race: None,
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
        server.bootstrap_ecosystem();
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
        purr_sys::os::release_cold_startup_pages();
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

    #[must_use]
    fn is_node_token(&self, token: u64) -> bool {
        (FIRST_CONNECTION..PLUGIN_TOKENS).contains(&token)
            && self
                .peers
                .get(&token)
                .is_some_and(|peer| matches!(peer.role, Is::Node(_)))
    }

    /// Takes in what has happened, lets the state machine decide, stores the decisions and
    /// carries out what has become durable.
    fn turn(&mut self, ready: &[Ready]) {
        let (mut asked, mut answers) = (Vec::new(), Vec::new());
        self.shares.new_turn();
        let mut resumed = std::mem::take(&mut self.resume);
        let nodes_ready = ready.iter().any(|r| self.is_node_token(r.token));
        self.query_budget = (nodes_ready || self.core.scheduler().is_stale())
            .then_some(QUERY_BUDGET_UNDER_PRESSURE);
        // A completed sync must not wait behind another turn's unrelated
        // socket processing, plugin work, or placement calculations.
        if !self.batches.is_empty() {
            self.release_early();
            self.release_batches(self.store.durable());
        }
        // Process ready node sockets ahead of client RPCs and queries.
        if nodes_ready {
            for r in ready {
                if self.is_node_token(r.token) {
                    self.ready(r.token, *r, &mut asked, &mut answers);
                }
            }
            if self.core.decided_race() {
                // `commit()` routes `End::Won` batches through `store.commit_urgent()`.
                self.commit(Vec::new(), Vec::new());
            }
        }
        for r in ready {
            if nodes_ready && self.is_node_token(r.token) {
                continue;
            }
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
        // Each once, in the order in which they were noted, with node sockets first.
        if resumed.len() > 1 {
            resumed.sort_by_key(|&id| u8::from(!self.is_node_token(id)));
        }
        let mut seen = HashSet::new();
        for id in resumed {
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
            // `commit()` routes `End::Won` batches through `store.commit_urgent()`.
            self.commit(Vec::new(), Vec::new());
        }
        self.advance_mail();
        if self.core.has_unseen() {
            self.answer_first();
        }
        self.settle();
        self.tick_ecosystem();
        if !self.batches.is_empty() {
            self.release_early();
            self.release_batches(self.store.durable());
        }
        self.commit(asked, answers);
        self.release();
        self.store.snapshot_if_quiet(self.core.state());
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
        self.query_budget = None;
    }

    /// Stores what was asked for before it is placed. Whoever asked is answered at once if that
    /// does not have to wait for the disk, and otherwise the disk works in the meantime.
    fn answer_first(&mut self) {
        self.commit(Vec::new(), Vec::new());
        self.release_early();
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
            self.ecosystem_deadline().map(until),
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
    pub(crate) fn commit(&mut self, asked: Asked, mut answers: Answers) {
        let mut out = self.core.take();
        if let Some(e) = out.fatal {
            self.log.line(format_args!(
                "internal error, stopping before it is stored: {e}"
            ));
            std::process::abort();
        }
        self.observe_ecosystem(&out.events);
        let eco_out = self.core.take();
        if let Some(e) = eco_out.fatal {
            self.log.line(format_args!(
                "internal error, stopping before it is stored: {e}"
            ));
            std::process::abort();
        }
        out.events.extend(eco_out.events);
        out.news.extend(eco_out.news);
        out.effects.extend(eco_out.effects);
        let mut ended = Vec::new();
        let mut has_won_scope = false;
        let mut bars = false;
        for event in &out.events {
            self.counters.event(event);
            self.store.append(event);
            bars |= matches!(event, Event::NodeSet { .. } | Event::NodeSeen { .. });
            if let Event::ScopeEnded { uid, path, why, .. } = event {
                ended.push((*uid, path.clone()));
                if matches!(why, purr_core::scope::End::Won(_)) {
                    has_won_scope = true;
                }
            }
        }
        let race = if has_won_scope {
            let committed_at = Instant::now();
            let decision_us = self.pending_race.take().map_or(0, |r| r.decision_us);
            self.counters.cancel.record_decision(decision_us);
            Some(RaceTiming {
                decision_us,
                committed_at,
            })
        } else {
            self.pending_race = None;
            None
        };
        let news = out.news;
        self.store
            .append_news(&out.events, self.core.state(), &news);
        // Blobs count too: those of a submission that is refused would otherwise stay in
        // memory for as long as nothing else happens.
        let mut wrote = std::mem::take(&mut self.stored) || !out.events.is_empty();
        for effect in &out.effects {
            match effect {
                Effect::History(job) => {
                    self.store.append_history(job);
                    wrote = true;
                }
                Effect::NodeHistory(entry) => {
                    self.store.append_node_history(entry);
                    wrote = true;
                }
                Effect::Accept(..) | Effect::Refuse(..) | Effect::Prolog(_) => bars = true,
                Effect::Reply(..)
                | Effect::ToNode(..)
                | Effect::Launch { .. }
                | Effect::Epilog(_)
                | Effect::Trigger(_)
                | Effect::Log(_) => {}
            }
        }
        if wrote {
            self.committed = if has_won_scope {
                self.store.commit_urgent()
            } else {
                self.store.commit()
            };
            self.store.snapshot_if_late(self.core.state());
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
                race,
                next_job: self.core.state().next_job,
                early: false,
                bars,
            });
        }
        self.raise_floor();
    }

    /// Keeps the floor ahead of the numbers that are given out, once nothing is in doubt.
    fn raise_floor(&mut self) {
        if self.unsettled {
            // What was decided about it has to be on disk before the file forgets it.
            if self.core.is_in_doubt() || !flow::ready(self.committed, self.store.durable()) {
                return;
            }
            if self.commit_mode == CommitMode::Disk
                && let Err(e) = floor::settle(&self.options.state_dir, self.first_job)
            {
                self.log
                    .line(format_args!("cannot note what was settled: {e}"));
                return;
            }
            self.unsettled = false;
        }
        if let Some(floor) = self.floor.as_mut()
            && let Err(e) = floor.raise(self.core.state().next_job)
        {
            self.log.sparingly(format_args!(
                "cannot raise job-number fence, waiting for disk beyond the last reservation: {e}"
            ));
        }
    }

    /// Carries out what has waited for the log long enough.
    fn release(&mut self) {
        self.release_early();
        let durable = self.store.durable();
        self.release_batches(durable);
        self.release_reads(durable);
    }

    /// Gives what does not have to wait for the disk once the kernel has it: answers, and in
    /// `CommitMode=fast` the first launch of a job. `CommitModes.tla` has the reasons for what
    /// stays behind. Nobody gets two messages in another order than they were decided in.
    fn release_early(&mut self) {
        if self.unsettled || self.floor.is_none() {
            return;
        }
        let written = self.store.written();
        let mut launches = self.commit_mode == CommitMode::Fast;
        let mut behind: HashSet<u64> = HashSet::new();
        let mut batches = std::mem::take(&mut self.batches);
        for batch in &mut batches {
            let covered = self
                .floor
                .as_ref()
                .is_some_and(|f| f.covers(batch.next_job));
            let counts = covered && flow::ready(batch.ticket, written);
            if !(batch.early || counts) {
                break;
            }
            launches &= !batch.bars;
            let (mut now, mut later) = (Vec::new(), Vec::new());
            let effects = std::mem::take(&mut batch.effects);
            for effect in effects {
                let waits = match &effect {
                    Effect::Reply(conn, reply) => {
                        let waits = behind.contains(&conn.0)
                            || self.is_guest(conn.0)
                            || flow::waits(reply, launches);
                        if waits {
                            behind.insert(conn.0);
                        }
                        waits
                    }
                    Effect::Launch { info, .. } => !launches || info.run.attempt > 0,
                    Effect::Accept(..)
                    | Effect::Refuse(..)
                    | Effect::Prolog(_)
                    | Effect::ToNode(..)
                    | Effect::History(_)
                    | Effect::Epilog(_)
                    | Effect::Log(_)
                    | Effect::Trigger(_)
                    | Effect::NodeHistory(_) => true,
                };
                if waits || batch.early {
                    later.push(effect);
                } else {
                    now.push(effect);
                }
            }
            batch.effects = later;
            if std::mem::replace(&mut batch.early, true) {
                behind.extend(batch.answers.iter().map(|(id, _)| *id));
                continue;
            }
            self.answerable = batch.ticket;
            for effect in now {
                self.perform(effect);
            }
            let answers = std::mem::take(&mut batch.answers);
            let (later, now): (Answers, Answers) = answers
                .into_iter()
                .partition(|(id, _)| behind.contains(id) || self.is_guest(*id));
            behind.extend(later.iter().map(|(id, _)| *id));
            batch.answers = later;
            self.deliver_all(now);
        }
        self.batches = batches;
    }

    fn is_guest(&self, id: u64) -> bool {
        self.peers.get(&id).is_some_and(|p| p.end.is_guest())
    }

    fn deliver_all(&mut self, answers: Answers) {
        for (id, frame) in answers {
            match frame {
                OutFrame::Owned(bytes) => self.deliver(id, bytes),
                OutFrame::Shared(bytes) => self.deliver_shared(id, bytes),
            }
        }
    }

    fn release_batches(&mut self, durable: u64) {
        while let Some(batch) = self
            .batches
            .pop_front_if(|b| flow::ready(b.ticket, durable))
        {
            let send_started = Instant::now();
            let has_urgent_end = batch.effects.iter().any(|effect| {
                matches!(
                    effect,
                    Effect::ToNode(
                        _,
                        CtlMsg::End {
                            cause: purr_core::job::EndCause::ScopeEnded,
                            ..
                        },
                    )
                )
            });
            let defer_replies = has_urgent_end || !batch.ended.is_empty();
            let mut urgent = BTreeSet::new();
            let mut blocked_ids = HashSet::new();
            let mut deferred = Vec::new();
            let mut disconnected: u64 = 0;
            for effect in batch.effects {
                let defer = match &effect {
                    Effect::Reply(..) => defer_replies,
                    Effect::Launch { .. }
                    | Effect::History(_)
                    | Effect::Prolog(_)
                    | Effect::Epilog(_)
                    | Effect::Log(_)
                    | Effect::Trigger(_)
                    | Effect::NodeHistory(_) => has_urgent_end,
                    Effect::Accept(..) | Effect::Refuse(..) | Effect::ToNode(..) => false,
                };
                if defer {
                    deferred.push(effect);
                    continue;
                }
                if let Effect::ToNode(
                    node,
                    CtlMsg::End {
                        run,
                        cause: purr_core::job::EndCause::ScopeEnded,
                    },
                ) = effect
                {
                    let peer_id = self.nodes.get(&node).copied();
                    if let Some(id) = peer_id {
                        urgent.insert(id);
                    } else {
                        disconnected = disconnected.saturating_add(1);
                    }
                    if !self.send_urgent_end(node, run, purr_core::job::EndCause::ScopeEnded)
                        && let Some(id) = peer_id
                    {
                        blocked_ids.insert(id);
                    }
                    continue;
                }
                self.perform(effect);
            }
            self.cancels.end_batch();
            // Preserve socket FIFO, including earlier node messages, and flush
            // urgent ScopeEnded orders ahead of Launch disk reads, History,
            // Prolog/Epilog hooks, Reply serialization, answers, and feed/mail work.
            for id in urgent {
                if self.dirty.remove(&id) {
                    self.flush(id);
                }
                match self.peers.get(&id) {
                    None => disconnected = disconnected.saturating_add(1),
                    Some(peer) if peer.blocked.is_some() => {
                        blocked_ids.insert(id);
                    }
                    Some(_) => {}
                }
            }
            let blocked = u64::try_from(blocked_ids.len()).unwrap_or(u64::MAX);
            if let Some(race) = batch.race {
                let send_us = u64::try_from(send_started.elapsed().as_micros()).unwrap_or(u64::MAX);
                let durability_us =
                    u64::try_from(send_started.duration_since(race.committed_at).as_micros())
                        .unwrap_or(u64::MAX);
                let breached = self.counters.cancel.record_release(
                    race.decision_us,
                    durability_us,
                    send_us,
                    blocked,
                    disconnected,
                );
                if breached {
                    let total_us = race
                        .decision_us
                        .saturating_add(durability_us)
                        .saturating_add(send_us);
                    let slo_ms = self.counters.cancel.soft_slo.as_millis();
                    let writer = self.store.writer_telemetry();
                    self.log.line(format_args!(
                        "race_cancel_slo_breach ticket={} total_us={total_us} slo_ms={slo_ms} decision_us={} durability_us={durability_us} send_us={send_us} blocked_peers={blocked} disconnected_peers={disconnected} sync_max_us={} fill_us={} pending_commits={} oldest_pending_age_us={}",
                        batch.ticket,
                        race.decision_us,
                        writer.sync_max_us,
                        writer.fill_us,
                        writer.pending_commits,
                        writer.oldest_pending_age_us,
                    ));
                }
            }
            for effect in deferred {
                self.perform(effect);
            }
            self.deliver_all(batch.answers);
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
        let until = if self.is_guest(answer.conn) {
            durable
        } else {
            durable.max(self.answerable)
        };
        if !flow::ready(answer.ticket, until) {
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
            Effect::Trigger(fired) => self.trigger_hook(*fired),
            Effect::NodeHistory(_) => {}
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
        self.store.node_history().keep_for(settings.keep_history);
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
        self.bootstrap_ecosystem();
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

#[cfg(test)]
mod tests {
    use std::io::Read as _;
    use std::os::unix::net::UnixStream;

    use purr_core::cluster::{NodeConfig, PartitionConfig};
    use purr_core::ids::{ConnId, NodeIdx};
    use purr_core::job::{EndCause, JobState};
    use purr_core::msg::{Hardware, NodeHello, PROTOCOL, Request};
    use purr_core::scope::{Limits, Race};
    use purr_core::spec::{JobSpec, MemReq, Resources};
    use purr_net::{ClientMsg, Conn, Hello, Role};

    use super::*;

    pub(super) struct RaceHarness {
        pub(super) _dir: tempfile::TempDir,
        pub(super) server: Server,
        pub(super) node_id: u64,
        pub(super) node: Conn,
        pub(super) owner_id: u64,
        pub(super) owner: Conn,
    }

    pub(super) fn connect(server: &mut Server, role: Role) -> (u64, Conn) {
        let (local, remote) = UnixStream::pair().unwrap();
        let token = server.next_peer;
        server.take_in(Endpoint::new(local).unwrap());
        let mut client = Conn::new(remote);
        client
            .stream()
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        client.queue(&Hello {
            protocol: PROTOCOL,
            role,
        });
        (token, client)
    }

    pub(super) fn send(server: &mut Server, token: u64) {
        server.turn(&[Ready {
            token,
            readable: true,
            writable: false,
        }]);
    }

    pub(super) fn sync(server: &mut Server) {
        let end = Instant::now() + Duration::from_secs(5);
        while server.store.durable() < server.committed {
            assert!(Instant::now() < end, "writer stalled");
            std::thread::sleep(Duration::from_millis(1));
        }
        server.turn(&[]);
    }

    pub(super) fn setup_race_server(
        epoch: u8,
        after_sync: impl Fn() + Send + 'static,
    ) -> RaceHarness {
        setup_server(epoch, CommitMode::Disk, after_sync)
    }

    pub(super) fn setup_server(
        epoch: u8,
        mode: CommitMode,
        after_sync: impl Fn() + Send + 'static,
    ) -> RaceHarness {
        let dir = tempfile::tempdir().unwrap();
        let options = Options {
            run_dir: dir.path().join("run"),
            commands: dir.path().join("commands"),
            state_dir: dir.path().join("store"),
            node: None,
            tunnel: None,
            port: None,
        };
        let mut settings = Settings {
            commit_mode: mode,
            ..Settings::default()
        };
        settings.cluster.name = "test".into();
        settings.cluster.nodes = vec![NodeConfig::simple("n", 4, 1, 4000)];
        settings.cluster.partitions = vec![PartitionConfig::simple("main", vec!["n".into()])];
        let mut server = Server::with_notification(
            Box::new(move || Ok(settings.clone())),
            options,
            Waker::new().unwrap(),
            None,
            after_sync,
        )
        .unwrap();

        let (node_id, mut node) = connect(&mut server, Role::Node);
        node.send(&NodeHello {
            name: "n".into(),
            version: "test".into(),
            epoch: [epoch; 16],
            hardware: Hardware {
                sockets: 1,
                cores_per_socket: 4,
                threads_per_core: 1,
                mem_mb: 4000,
                ..Hardware::default()
            },
            running: vec![],
            finished: vec![],
        })
        .unwrap();
        send(&mut server, node_id);
        sync(&mut server);
        assert!(matches!(node.recv(), Ok(Some(CtlMsg::Welcome { .. }))));

        let (owner_id, mut owner) = connect(&mut server, Role::Client);
        owner
            .send(&ClientMsg::Request(Request::OpenScope {
                path: "race".into(),
                limits: Box::new(Limits {
                    race: Race::FirstSuccess,
                    ..Limits::default()
                }),
            }))
            .unwrap();
        send(&mut server, owner_id);
        sync(&mut server);
        assert!(
            matches!(owner.recv(), Ok(Some(ServerMsg::Reply(Reply::Failed(ref e)))) if e.is_empty())
        );

        RaceHarness {
            _dir: dir,
            server,
            node_id,
            node,
            owner_id,
            owner,
        }
    }

    pub(super) fn try_submit(server: &mut Server, owner_id: u64, owner: &mut Conn, name: &str) {
        let spec = JobSpec {
            cwd: "/tmp".into(),
            name: name.into(),
            scope: Some("race".into()),
            res: Resources {
                mem: Some(MemReq::PerNode(10)),
                ..Resources::default()
            },
            ..JobSpec::default()
        };
        owner
            .send(&ClientMsg::Submit {
                spec: Box::new(spec),
                script: Some(b"#!/bin/sh\ntrue\n".to_vec()),
                env: Vec::new(),
                test: false,
                strict: true,
            })
            .unwrap();
        send(server, owner_id);
    }

    pub(super) fn submit_race_candidate(harness: &mut RaceHarness, name: &str) -> CtlMsg {
        let (server, owner) = (&mut harness.server, &mut harness.owner);
        try_submit(server, harness.owner_id, owner, name);
        sync(&mut harness.server);
        let Some(ServerMsg::Reply(Reply::Submitted { job, .. })) = harness.owner.recv().unwrap()
        else {
            panic!("submission")
        };
        let placed = harness.server.core.state().jobs.get(job).unwrap();
        assert_eq!(placed.state, JobState::Running, "{:?}", placed.reason);
        let Some(msg) = harness.node.recv().unwrap() else {
            panic!("launch")
        };
        let CtlMsg::Launch(ref launch) = msg else {
            panic!("launch")
        };
        assert_eq!(job, launch.info.run.job);
        msg
    }

    #[test]
    fn cancel_telemetry_tracks_maxima_counts_and_slo_breaches() {
        let mut telemetry = CancelTelemetry {
            soft_slo: Duration::from_millis(50),
            ..CancelTelemetry::default()
        };
        telemetry.record_decision(120);
        assert!(!telemetry.record_release(120, 10_000, 300, 1, 0));
        assert_eq!(telemetry.race_decisions, 1);
        assert_eq!(telemetry.decision_max_us, 120);
        assert_eq!(telemetry.durability_max_us, 10_000);
        assert_eq!(telemetry.send_max_us, 300);
        assert_eq!(telemetry.blocked_peers, 1);
        assert_eq!(telemetry.disconnected_peers, 0);
        assert_eq!(telemetry.slo_breaches, 0);

        telemetry.record_decision(80);
        assert!(telemetry.record_release(80, 49_500, 600, 2, 3));
        assert_eq!(telemetry.race_decisions, 2);
        assert_eq!(telemetry.decision_max_us, 120);
        assert_eq!(telemetry.durability_max_us, 49_500);
        assert_eq!(telemetry.send_max_us, 600);
        assert_eq!(telemetry.blocked_peers, 3);
        assert_eq!(telemetry.disconnected_peers, 3);
        assert_eq!(telemetry.slo_breaches, 1);

        let mut counters = Counters {
            cancel: telemetry,
            ..Counters::default()
        };
        counters.reset(Time(1), sched::Stats::default(), [0; 3]);
        assert_eq!(counters.cancel.race_decisions, 0);
        assert_eq!(counters.cancel.slo_breaches, 0);
        assert_eq!(counters.cancel.soft_slo, Duration::from_millis(50));
    }

    #[test]
    fn release_batches_flushes_urgent_scope_ended_ahead_of_launch_history_and_replies() {
        let mut harness = setup_race_server(7, || {});
        let CtlMsg::Launch(launch) = submit_race_candidate(&mut harness, "candidate") else {
            panic!("launch")
        };
        let RaceHarness {
            _dir,
            mut server,
            node_id,
            mut node,
            owner_id,
            owner,
        } = harness;
        let run = launch.info.run;
        let job_snapshot = Arc::clone(server.core.state().jobs.get(run.job).unwrap());

        let mut answer_frame = Vec::new();
        purr_net::encode(
            &ServerMsg::Reply(Reply::Refused(purr_core::msg::ErrorCode::Invalid.into())),
            &mut answer_frame,
        );
        let committed_at = Instant::now()
            .checked_sub(Duration::from_millis(60))
            .unwrap_or_else(Instant::now);
        server.counters.cancel.record_decision(150);
        server.batches.push_back(Batch {
            ticket: server.committed,
            news: Vec::new(),
            position: server.core.state().applied,
            effects: vec![
                Effect::Reply(
                    ConnId(owner_id),
                    Reply::Refused(purr_core::msg::ErrorCode::Invalid.into()),
                ),
                Effect::History(Box::new((*job_snapshot).clone())),
                Effect::Launch {
                    node: NodeIdx(0),
                    rank: 0,
                    info: Arc::clone(&launch.info),
                },
                Effect::ToNode(
                    NodeIdx(0),
                    CtlMsg::End {
                        run,
                        cause: EndCause::ScopeEnded,
                    },
                ),
            ],
            answers: vec![(owner_id, OutFrame::Owned(answer_frame))],
            ended: vec![(0, "race".into())],
            race: Some(RaceTiming {
                decision_us: 150,
                committed_at,
            }),
            next_job: 0,
            early: false,
            bars: false,
        });

        server.release_batches(server.committed);
        assert!(
            matches!(node.recv(), Ok(Some(CtlMsg::End { run: got, cause: EndCause::ScopeEnded })) if got == run)
        );
        // Launch ran only after the urgent End was flushed, so it remains queued in dirty.
        assert!(server.dirty.contains(&node_id));
        node.stream().set_nonblocking(true).unwrap();
        assert_eq!(
            node.stream().read(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        // Client reply and answers were deferred and remain unflushed.
        assert!(server.dirty.contains(&owner_id));
        owner.stream().set_nonblocking(true).unwrap();
        assert_eq!(
            owner.stream().read(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(server.counters.cancel.race_decisions, 1);
        assert_eq!(server.counters.cancel.decision_max_us, 150);
        assert_eq!(server.counters.cancel.slo_breaches, 1);
    }

    #[test]
    fn scope_ended_uses_urgent_lane_for_other_runs_and_preserves_same_run_fifo() {
        let mut harness = setup_race_server(9, || {});
        let CtlMsg::Launch(launch_a) = submit_race_candidate(&mut harness, "first") else {
            panic!("launch")
        };
        let CtlMsg::Launch(launch_b) = submit_race_candidate(&mut harness, "second") else {
            panic!("launch")
        };
        let RaceHarness {
            _dir,
            mut server,
            node_id,
            mut node,
            owner_id: _owner_id,
            owner: _owner,
        } = harness;
        let run_a = launch_a.info.run;
        let run_b = launch_b.info.run;

        // Queue Launch(run_a) on the normal lane without flushing.
        server.send_node(NodeIdx(0), &CtlMsg::Launch(Box::new((*launch_a).clone())));
        let peer = server.peers.get(&node_id).unwrap();
        assert!(peer.unsent_runs.contains(&run_a));
        assert_eq!(peer.end.urgent_backlog(), 0);
        assert!(peer.end.backlog() > 0);

        // ScopeEnded for another run (run_b) takes the urgent lane ahead of Launch(run_a).
        assert!(server.send_urgent_end(NodeIdx(0), run_b, EndCause::ScopeEnded));
        let urgent_after_other = server.peers.get(&node_id).unwrap().end.urgent_backlog();
        assert!(urgent_after_other > 0);

        // ScopeEnded for the same run (run_a) stays on the normal lane behind Launch(run_a).
        assert!(server.send_urgent_end(NodeIdx(0), run_a, EndCause::ScopeEnded));
        assert_eq!(
            server.peers.get(&node_id).unwrap().end.urgent_backlog(),
            urgent_after_other
        );

        server.flush(node_id);
        assert!(server.peers.get(&node_id).unwrap().unsent_runs.is_empty());
        assert!(
            matches!(node.recv(), Ok(Some(CtlMsg::End { run, cause: EndCause::ScopeEnded })) if run == run_b)
        );
        assert!(matches!(node.recv(), Ok(Some(CtlMsg::Launch(got))) if got.info.run == run_a));
        assert!(
            matches!(node.recv(), Ok(Some(CtlMsg::End { run, cause: EndCause::ScopeEnded })) if run == run_a)
        );

        // Also verify release_batches routes ScopeEnded(run_a) urgently ahead of an unsent Launch(run_b).
        server.send_node(NodeIdx(0), &CtlMsg::Launch(launch_b));
        assert!(
            server
                .peers
                .get(&node_id)
                .unwrap()
                .unsent_runs
                .contains(&run_b)
        );
        server.batches.push_back(Batch {
            ticket: server.committed,
            news: Vec::new(),
            position: server.core.state().applied,
            effects: vec![Effect::ToNode(
                NodeIdx(0),
                CtlMsg::End {
                    run: run_a,
                    cause: EndCause::ScopeEnded,
                },
            )],
            answers: Vec::new(),
            ended: Vec::new(),
            race: None,
            next_job: 0,
            early: false,
            bars: false,
        });
        server.release_batches(server.committed);
        assert!(server.peers.get(&node_id).unwrap().unsent_runs.is_empty());
        assert!(
            matches!(node.recv(), Ok(Some(CtlMsg::End { run, cause: EndCause::ScopeEnded })) if run == run_a)
        );
        assert!(matches!(node.recv(), Ok(Some(CtlMsg::Launch(got))) if got.info.run == run_b));
    }
}
