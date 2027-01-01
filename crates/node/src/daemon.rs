//! The node daemon: it registers the node, starts a shepherd for every run and passes on the
//! orders of the controller and the connections of clients. No run depends on it: it may be
//! stopped and started while jobs run.

mod adopt;
mod callers;
mod controller;
pub(crate) mod epoch;
pub(crate) mod file_bcast;
mod launch;
mod placement;
mod probes;
mod reboot;
mod relay;
mod runs;

use std::collections::{BTreeMap, HashMap};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use purr_core::cluster::NodeParams;
use purr_core::ids::Run;
use purr_core::msg::{Enforcement, Hardware, NodeMsg, Report};
use purr_core::step::Knock;
use purr_net::poll::{Poller, Waker};
use purr_net::{Endpoint, Listener, paths};

use self::runs::stored_report;
use crate::NodeOptions;
use crate::cgroup::{self, Delegation, Group, Tree};
use crate::gpu::Slice;
use crate::hardware::{self, Topology};
use crate::health::Health;
use crate::proto::Facts;
use crate::spool;
use crate::tenants::Tenants;

/// Kernels before this cannot start a process in its cgroup.
const MINIMUM_KERNEL: (u32, u32) = (5, 7);

const STOP: u64 = 0;
const LISTENER: u64 = 1;
const CONTROLLER: u64 = 2;
const METER: u64 = 3;
const HEALTH: u64 = 4;
/// First token of shepherds and callers.
const FIRST: u64 = 8;

/// Shortest and longest pause between attempts to reach the controller.
const RETRY: (Duration, Duration) = (Duration::from_millis(2), Duration::from_secs(5));

const VITALS: Duration = Duration::from_secs(30);
/// How long a client may take to say what it wants.
const QUIET: Duration = Duration::from_secs(10);
/// How long a client of an interactive job may be ahead of the job's launch.
const EARLY: Duration = Duration::from_secs(60);
/// How long a step request waits for a job that this node has not heard of.
const UNKNOWN: Duration = Duration::from_secs(2);
/// How long a shepherd has to start ending its run before the daemon ends it itself.
const HEEDLESS: Duration = Duration::from_secs(10);

/// A run whose shepherd died, while what it left behind is going.
struct Dying {
    run: Run,
    group: Option<Group>,
    until: Instant,
}

// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal flags (managed, scrub, tenant)
/// What the daemon knows about a run: one that goes on, or one whose report it keeps.
struct Record {
    /// An exclusive hardware owner, including during preparation.
    managed: bool,
    /// Uses the exclusive hardware gate with a separate clearance record.
    scrub: bool,
    tenant: bool,
    dir: PathBuf,
    facts: Facts,
    /// When the daemon ends the run itself unless its shepherd does, and how often it tried.
    enforce: Option<(Instant, u8)>,
    /// The connection to the shepherd, while there is one.
    shepherd: Option<(u64, Endpoint)>,
    /// The shepherd as our child, if this daemon started it.
    process: Option<Child>,
    report: Option<Report>,
    /// Next attempt to save a daemon-generated report after a failed write.
    retry_report_at: Option<Instant>,
}

/// A client whose connection has not been passed on yet.
struct Caller {
    end: Endpoint,
    knock: Option<Knock>,
    since: Instant,
}

/// True for a knock that names a job which may not exist: it is not waited for long.
fn names_a_job(knock: &Knock) -> bool {
    matches!(
        knock,
        Knock::Step(_)
            | Knock::StepWith(..)
            | Knock::HcaStep(..)
            | Knock::OciStep(..)
            | Knock::StepUsage { .. }
            | Knock::MeasuredSteps(_)
            | Knock::RankSlots(..)
            | Knock::RankShell(..)
            | Knock::JoinRankShell(..)
            | Knock::DebugPin(..)
            | Knock::DebugRank(..)
            | Knock::JoinDebugRank(..)
            | Knock::Ready(_)
            | Knock::Processes(_)
            | Knock::Notify(..)
            | Knock::Watch { .. }
            | Knock::File(_)
            | Knock::FileRelay(_)
            | Knock::Layer { .. }
    )
}

impl Caller {
    fn deadline(&self) -> Instant {
        self.since
            + match &self.knock {
                None => QUIET,
                Some(knock) if names_a_job(knock) => UNKNOWN,
                Some(_) => EARLY,
            }
    }
}

struct Daemon {
    options: NodeOptions,
    uid: u32,
    poller: Poller,
    cgroups: Option<Delegation>,
    hardware: Hardware,
    topology: Topology,
    /// The device files of the machine's GPUs, and of those that are slices what they need.
    gpus: Vec<PathBuf>,
    slices: Vec<Slice>,
    /// What was last said against the controller, so that each thing is logged once.
    complaint: String,
    /// Since when the controller cannot be reached.
    failing: Option<Instant>,
    epoch: [u8; 16],
    leader_fence: epoch::LeaderFence,
    listener: Listener,
    link: Option<Endpoint>,
    welcomed: bool,
    params: NodeParams,
    restart: Option<reboot::Running>,
    retry_at: Instant,
    backoff: Duration,
    vitals_at: Instant,
    placement_at: Option<Instant>,
    relays: relay::Relays,
    runs: BTreeMap<Run, Record>,
    /// At most one preparing or active exclusive owner.
    hardware_owner: Option<Run>,
    /// A failed hardware recovery blocks all launches, even ordinary ones.
    hardware_fault: Option<String>,
    scrub_enrolled: bool,
    scrub_recovery: Option<runs::Recovery>,
    tenant_owner: Option<Run>,
    tenant_fault: Option<String>,
    shepherds: HashMap<u64, Run>,
    callers: HashMap<u64, Caller>,
    /// Shepherds that have said goodbye and are about to exit.
    exiting: Vec<Child>,
    dying: Vec<Dying>,
    /// Run directories to be removed lazily on demand.
    bin: Remover,
    health: Health,
    probes: probes::Probes,
    /// The runs that hold GPUs.
    tenants: Tenants,
    next: u64,
}

pub(crate) fn log(message: impl std::fmt::Display) {
    // The daemon goes on if nobody reads what it says.
    let _ = writeln!(io::stderr(), "purr node: {message}");
}

fn check_kernel(release: &str) -> io::Result<()> {
    let mut parts = release.split(|c: char| !c.is_ascii_digit());
    let mut number = || parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    if (number(), number()) >= MINIMUM_KERNEL {
        return Ok(());
    }
    let (major, minor) = MINIMUM_KERNEL;
    let text = format!("purr needs Linux {major}.{minor} or newer; this kernel is {release}");
    Err(io::Error::new(io::ErrorKind::Unsupported, text))
}

fn enforcement(tree: Option<&Tree>, root: bool) -> Enforcement {
    Enforcement {
        memory: tree.is_some_and(|t| t.memory),
        cores: tree.is_some_and(|t| t.cpuset),
        cpu_time: tree.is_some_and(|t| t.cpu),
        devices: root && tree.is_some(),
    }
}

/// What jobs are not held to on this node, in the words of `scontrol show node`.
fn unlimited(can: Enforcement) -> String {
    let all = [
        (can.memory, "memory"),
        (can.cores, "cores"),
        (can.cpu_time, "cpu_time"),
        (can.devices, "devices"),
    ];
    let missing: Vec<&str> = all.iter().filter(|c| !c.0).map(|c| c.1).collect();
    missing.join(", ")
}

/// Removes run directories in a background thread spawned lazily on the first finished job,
/// so an idle node daemon spawns no cleanup thread.
#[derive(Default)]
pub(super) struct Remover(Option<mpsc::Sender<PathBuf>>);

impl Remover {
    pub(super) fn remove(&mut self, dir: PathBuf) {
        if self.0.is_none() {
            let (tx, rx) = mpsc::channel::<PathBuf>();
            let spawned = std::thread::Builder::new()
                .name("remove".into())
                .stack_size(256 << 10)
                .spawn(move || {
                    for dir in rx {
                        match std::fs::remove_dir_all(&dir) {
                            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                                log(format!("cannot remove {}: {e}", dir.display()));
                            }
                            _ => {}
                        }
                    }
                });
            if spawned.is_ok() {
                self.0 = Some(tx);
            }
        }
        if let Some(tx) = &self.0
            && tx.send(dir.clone()).is_ok()
        {
            return;
        }
        if let Err(e) = std::fs::remove_dir_all(&dir)
            && e.kind() != io::ErrorKind::NotFound
        {
            log(format!("cannot remove {}: {e}", dir.display()));
        }
    }
}

/// Sends what is queued, and watches for room if not all of it went.
fn push(poller: &Poller, end: &mut Endpoint, token: u64) -> io::Result<()> {
    let done = end.flush()?;
    poller.set_write(&*end, token, !done)
}

/// The same error, saying which file it is about.
fn named(path: &Path, e: &io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("{}: {e}", path.display()))
}

pub(crate) fn run(options: NodeOptions, stop: &Waker) -> io::Result<()> {
    Daemon::start(options, stop)?.serve()
}

impl Daemon {
    fn start(options: NodeOptions, stop: &Waker) -> io::Result<Self> {
        check_kernel(&rustix::system::uname().release().to_string_lossy())?;
        let uid = rustix::process::geteuid().as_raw();
        // Jobs pass through the spool to their scripts; nobody needs to list it.
        for (dir, mode) in [(&options.spool_dir, 0o711), (&options.run_dir, 0o755)] {
            if !dir.is_dir() {
                spool::make_dir(dir, mode).map_err(|e| named(dir, &e))?;
            }
        }
        spool::guard(&options.spool_dir, uid)?;
        // A foreign or incomplete enrollment is never a new empty spool.
        let scrub_enrolled = crate::gpu_scrub::enrolled(&options.spool_dir, &options.name)?;
        if spool::is_new(&options.spool_dir) {
            cgroup::end_unknown(&options.spool_dir);
        }
        let cgroups = cgroup::delegate(&options.name, &options.spool_dir);
        let skip_gpu_probe = hardware::take_no_gpu_probe(&options.spool_dir);
        let (mut topology, found, slices, io_topology) = if skip_gpu_probe {
            hardware::own_hardware_without_gpus()
        } else {
            // The site's own meter is only known once the controller has spoken; ours is asked.
            hardware::own_hardware(None)
        };
        topology.io = std::sync::Arc::new(io_topology);
        let mut hardware = hardware::describe(&topology);
        topology.note_gpus(&found);
        hardware.gpus = found;
        let gpus = hardware
            .gpus
            .iter()
            .map(|g| PathBuf::from(&g.file))
            .collect();
        for gpu in &hardware.gpus {
            let version = hardware::gpu_driver(Path::new("/sys"), std::slice::from_ref(gpu));
            if !version.is_empty() {
                if hardware.gpu_driver.is_empty() {
                    hardware.gpu_driver.clone_from(&version);
                }
                hardware.device_drivers.insert(gpu.file.clone(), version);
            }
        }
        hardware.booted = spool::boot_time(&options.spool_dir, hardware.booted);
        hardware.enforcement = enforcement(cgroups.as_ref().map(|d| &d.tree), uid == 0);
        // Or the first sign of it is a job that should have been stopped and was not.
        let missing = unlimited(hardware.enforcement);
        if !missing.is_empty() {
            log(format!("jobs are not limited in: {missing}"));
        }
        let socket = spool::socket_path(&paths::node(&options.run_dir))?;
        let listener = Listener::bind(&socket.path, if uid == 0 { 0o666 } else { 0o600 })?;
        let poller = Poller::new()?;
        poller.add(stop, STOP, false)?;
        poller.add(&listener, LISTENER, false)?;
        let tree = cgroups.as_ref().map(|d| Group(d.tree.root.clone()));
        let health = Health::new(HEALTH, &options.name, &options.run_dir, tree);
        let mut daemon = Self {
            scrub_enrolled,
            scrub_recovery: None,
            health,
            probes: probes::Probes::default(),
            epoch: spool::epoch(&options.spool_dir)?,
            leader_fence: epoch::LeaderFence::load(&options.spool_dir),
            gpus,
            slices,
            options,
            uid,
            poller,
            cgroups,
            hardware,
            topology,
            listener,
            link: None,
            welcomed: false,
            params: NodeParams::default(),
            restart: None,
            retry_at: Instant::now(),
            backoff: RETRY.0,
            vitals_at: Instant::now(),
            placement_at: None,
            relays: relay::Relays::default(),
            runs: BTreeMap::new(),
            hardware_owner: None,
            hardware_fault: None,
            tenant_owner: None,
            tenant_fault: None,
            shepherds: HashMap::new(),
            callers: HashMap::new(),
            exiting: Vec::new(),
            dying: Vec::new(),
            bin: Remover::default(),
            tenants: Tenants::new(METER),
            complaint: String::new(),
            failing: None,
            next: FIRST,
        };
        daemon.recover()?;
        if let Some(run) = crate::gpu_scrub::pending(&daemon.options.spool_dir)? {
            if !daemon.scrub_enrolled
                || daemon.hardware_owner.is_some_and(|r| r != run)
                || crate::equipment::pending(&daemon.options.spool_dir)?.is_some()
                || crate::tenant::pending(&daemon.options.spool_dir)?.is_some()
                || daemon
                    .runs
                    .iter()
                    .any(|(r, record)| record.report.is_none() && (*r != run || !record.scrub))
            {
                return Err(io::Error::other(
                    "ambiguous GPU cleanup ownership at takeover",
                ));
            }
            if daemon.runs.get(&run).is_some_and(|r| r.report.is_none()) {
                daemon.hardware_owner = Some(run);
            } else {
                // No node registration or work until the interrupted
                // clearance is independently verified on this host.
                crate::gpu_scrub::recover(&daemon.options.spool_dir, &daemon.options.name, run)?;
            }
        }
        if let Some(run) = crate::equipment::pending(&daemon.options.spool_dir)? {
            if let Some(record) = daemon.runs.get_mut(&run).filter(|r| r.report.is_none()) {
                record.managed = true;
                daemon.hardware_owner = Some(run);
            } else {
                // A report may have been written before the daemon could
                // acknowledge a failed restoration. Recover before registering.
                crate::equipment::recover(&daemon.options.spool_dir, run)?;
            }
        }
        if let Some(run) = crate::tenant::pending(&daemon.options.spool_dir)? {
            if let Some(r) = daemon.runs.get_mut(&run).filter(|r| r.report.is_none()) {
                r.tenant = true;
                daemon.tenant_owner = Some(run);
            } else {
                crate::tenant::recover(&daemon.options.spool_dir, run)?;
            }
        }
        // An old workload loses its admission on a daemon takeover. It
        // cannot inherit a new generation's network or credentials.
        if let Some(run) = daemon.tenant_owner {
            daemon.stop_tenant(run);
        }
        Ok(daemon)
    }

    /// Finds the runs of an earlier daemon again.
    fn recover(&mut self) -> io::Result<()> {
        for entry in std::fs::read_dir(&self.options.spool_dir)? {
            let entry = entry?;
            let Some(run) = entry.file_name().to_str().and_then(spool::parse_run) else {
                continue;
            };
            let dir = entry.path();
            let facts = std::fs::read_to_string(dir.join(spool::RECORD)).unwrap_or_default();
            let scrub = dir.join(crate::gpu_scrub::MARKER).try_exists()?;
            let mut record = Record {
                scrub,
                managed: scrub || dir.join(crate::equipment::MANAGED).try_exists()?,
                tenant: dir.join(crate::tenant::MARKER).try_exists()?,
                // With the record damaged only root can talk to the run.
                facts: Facts::read(&facts).unwrap_or(Facts {
                    owner: u32::MAX,
                    ..Facts::default()
                }),
                report: stored_report(&dir),
                retry_report_at: None,
                enforce: None,
                shepherd: None,
                process: None,
                dir,
            };
            let mut gone = false;
            if record.report.is_none() {
                if record.managed && self.hardware_owner.replace(run).is_some() {
                    return Err(io::Error::other(
                        "multiple active hardware owners in the spool",
                    ));
                }
                if record.tenant && self.tenant_owner.replace(run).is_some() {
                    return Err(io::Error::other("multiple active tenant leases"));
                }
                match self.listen_to(run, &record.dir) {
                    Ok(shepherd) => {
                        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort spawned marker backfill on live recovered shepherd
                        let _ = spool::create(&record.dir.join(spool::SPAWNED), 0o600);
                        record.shepherd = Some(shepherd);
                        self.tenants.join(run, &record.facts, &record.dir);
                    }
                    Err(ref err)
                        if matches!(
                            err.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                        ) && is_unspawned_staging_dir(
                            &record.dir,
                            record.managed,
                            record.scrub,
                            record.tenant,
                        ) =>
                    {
                        // An earlier daemon was killed while staging `record`/`launch`
                        // before spawning a shepherd. Remove the unspawned directory so
                        // controller reconciliation re-delivers `CtlMsg::Launch`.
                        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort cleanup of unspawned run staging directory
                        let _ = std::fs::remove_dir_all(&record.dir);
                        continue;
                    }
                    Err(_) => gone = true,
                }
            } else {
                spool::settle(&record.dir)?;
            }
            self.runs.insert(run, record);
            if gone {
                self.abandon(run);
            }
        }
        Ok(())
    }

    fn token(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    fn serve(&mut self) -> io::Result<()> {
        if let Some(ready) = self.options.ready.take()
            && ready.recv().is_err()
        {
            return Ok(());
        }
        let mut ready = Vec::new();
        loop {
            self.connect();
            self.poller.wait(self.timeout(), &mut ready)?;
            for r in &ready {
                match r.token {
                    STOP => return self.leave(),
                    LISTENER => self.accept(),
                    CONTROLLER => self.controller_ready(),
                    METER => {
                        let words = self.tenants.measured(&self.poller);
                        self.act(words);
                    }
                    HEALTH => self.health.ended(&self.poller),
                    token if self.shepherds.contains_key(&token) => self.shepherd_ready(token),
                    token => self.caller_ready(token),
                }
            }
            self.tick();
        }
    }

    fn stop_tenant(&mut self, run: Run) {
        if let Err(e) = crate::tenant::interrupt(&self.options.spool_dir, run) {
            self.tenant_fault = Some(format!("tenant revocation failed: {e}"));
        }
        if let Some(record) = self.runs.get_mut(&run) {
            if let Some(group) = runs::watching(&record.dir).group {
                Group(group).kill();
            }
            record.enforce = Some((Instant::now() + HEEDLESS, 0));
        }
        self.order(
            run,
            purr_core::msg::CtlMsg::End {
                run,
                cause: purr_core::job::EndCause::NodeFail,
            },
        );
    }

    fn leave(&mut self) -> io::Result<()> {
        self.probes.cancel();
        if let Some(run) = self.tenant_owner {
            self.stop_tenant(run);
        }
        self.tenants.stop(&self.poller);
        self.health.stop();
        let idle = self.runs.values().all(|r| r.report.is_some());
        if let Some(cgroups) = &mut self.cgroups {
            cgroups.release(idle);
        }
        // Give every outstanding report a final attempt, even if one disk write fails.
        let mut failure = None;
        for record in self.runs.values().filter(|r| r.retry_report_at.is_some()) {
            if let Some(report) = &record.report
                && let Err(error) = spool::report(&record.dir, &crate::proto::encode_report(report))
            {
                failure.get_or_insert(error);
            }
        }
        failure.map_or(Ok(()), Err)
    }

    // --- time ---------------------------------------------------------------------------

    fn tick(&mut self) {
        self.exiting
            .retain_mut(|c| matches!(c.try_wait(), Ok(None)));
        self.bury();
        self.poll_scrub();
        let now = Instant::now();
        let late: Vec<(u64, bool)> = self
            .callers
            .iter()
            .filter(|(_, c)| c.deadline() <= now)
            .map(|(t, c)| (*t, c.knock.as_ref().is_some_and(names_a_job)))
            .collect();
        for (token, step) in late {
            if step {
                self.refuse(token, "Invalid job id specified");
            } else {
                self.refuse(token, "the job did not arrive on this node");
            }
        }
        let mut due = Vec::new();
        for (&run, record) in &mut self.runs {
            if let Some(report) = &record.report {
                runs::retry_report(&record.dir, report, &mut record.retry_report_at, now);
            } else if record.enforce.is_some_and(|(at, _)| at <= now) {
                due.push(run);
            }
        }
        for run in due {
            self.enforce(run);
        }
        let words = self.tenants.tick(&self.poller);
        self.act(words);
        self.health.tick(&self.poller, now);
        self.poll_probes(now);
        self.poll_restart(now);
        self.poll_placement(now);
        self.poll_relays(now);
        if self.welcomed && now >= self.vitals_at {
            self.vitals_at = now + VITALS;
            let load = std::fs::read_to_string("/proc/loadavg").unwrap_or_default();
            let load: f32 = load
                .split_whitespace()
                .next()
                .and_then(|l| l.parse().ok())
                .unwrap_or(0.0);
            self.send(&NodeMsg::Vitals {
                free_mem_mb: hardware::meminfo("MemAvailable"),
                load: (load * 100.0) as u32,
            });
        }
    }

    fn timeout(&self) -> Option<Duration> {
        let now = Instant::now();
        let retry = self.link.is_none().then_some(self.retry_at);
        let vitals = self.welcomed.then_some(self.vitals_at);
        let gpus = self.tenants.deadline();
        let exiting = (!self.exiting.is_empty()).then(|| now + Duration::from_millis(50));
        let dying = (!self.dying.is_empty() || self.scrub_recovery.is_some())
            .then(|| now + Duration::from_millis(5));
        let callers = self.callers.values().map(Caller::deadline);
        let deadlines = self.runs.values().filter_map(|record| {
            if record.report.is_some() {
                record.retry_report_at
            } else {
                record.enforce.map(|e| e.0)
            }
        });
        [retry, vitals, exiting, dying, gpus, self.health.deadline()]
            .into_iter()
            .flatten()
            .chain(callers)
            .chain(self.probes.deadline())
            .chain(self.placement_at.filter(|_| self.welcomed))
            .chain(self.relays.deadline())
            .chain(
                self.restart
                    .as_ref()
                    .map(|_| now + Duration::from_millis(50)),
            )
            .chain(deadlines)
            .min()
            .map(|t| t.saturating_duration_since(now))
    }
}

/// True when `dir` was created during `start_run` by a daemon that died before spawning
/// a shepherd process (and without arming managed hardware, GPU scrub, or tenant state).
fn is_unspawned_staging_dir(dir: &Path, managed: bool, scrub: bool, tenant: bool) -> bool {
    !managed
        && !scrub
        && !tenant
        && matches!(dir.join(spool::SPAWNED).try_exists(), Ok(false))
        && matches!(dir.join(spool::SHEPHERD).try_exists(), Ok(false))
        && stored_report(dir).is_none()
}

#[cfg(test)]
mod tests {
    use super::*;
    use purr_core::ids::JobId;
    use purr_core::step::{FileRelaySpec, FileSpec};

    #[test]
    fn file_relay_knock_names_a_job_for_fast_unknown_timeout() {
        let knock = Knock::FileRelay(Box::new(FileRelaySpec {
            spec: FileSpec {
                job: JobId(42),
                ..FileSpec::default()
            },
            treewidth: 4,
            targets: Vec::new(),
        }));
        assert!(names_a_job(&knock));
    }

    #[test]
    fn unspawned_staging_dir_detection_requires_no_markers_or_privileges() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("job2.0");
        spool::make_dir(&dir, 0o711).unwrap();
        spool::write(&dir.join(spool::RECORD), b"owner 1000\n").unwrap();
        assert!(is_unspawned_staging_dir(&dir, false, false, false));
        assert!(!is_unspawned_staging_dir(&dir, true, false, false));
        assert!(!is_unspawned_staging_dir(&dir, false, true, false));
        assert!(!is_unspawned_staging_dir(&dir, false, false, true));

        spool::create(&dir.join(spool::SPAWNED), 0o600).unwrap();
        assert!(!is_unspawned_staging_dir(&dir, false, false, false));
    }

    #[test]
    fn what_is_not_limited_is_named() {
        let mut can = Enforcement::default();
        assert_eq!(unlimited(can), "memory, cores, cpu_time, devices");
        (can.memory, can.cpu_time) = (true, true);
        assert_eq!(unlimited(can), "cores, devices");
        (can.cores, can.devices) = (true, true);
        assert_eq!(unlimited(can), "");
    }

    #[test]
    fn old_kernels_are_refused_with_the_reason() {
        for good in ["5.7.0", "5.15.0-91-generic", "6.1.0+", "7.0.0-48-generic"] {
            assert!(check_kernel(good).is_ok(), "{good}");
        }
        for bad in ["4.18.0-553.el8.x86_64", "5.4.0", "5.6"] {
            let e = check_kernel(bad).unwrap_err().to_string();
            assert!(e.contains("5.7") && e.contains(bad), "{e}");
        }
    }
}
