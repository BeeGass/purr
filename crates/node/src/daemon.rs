//! The node daemon: it registers the node, starts a shepherd for every run and passes on the
//! orders of the controller and the connections of clients. No run depends on it: it may be
//! stopped and started while jobs run.

mod callers;
mod controller;
mod launch;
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
const RETRY: (Duration, Duration) = (Duration::from_millis(50), Duration::from_secs(5));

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

/// What the daemon knows about a run: one that goes on, or one whose report it keeps.
struct Record {
    dir: PathBuf,
    facts: Facts,
    /// When the daemon ends the run itself unless its shepherd does, and how often it tried.
    enforce: Option<(Instant, u8)>,
    /// The connection to the shepherd, while there is one.
    shepherd: Option<(u64, Endpoint)>,
    /// The shepherd as our child, if this daemon started it.
    process: Option<Child>,
    report: Option<Report>,
}

/// A client whose connection has not been passed on yet.
struct Caller {
    end: Endpoint,
    knock: Option<Knock>,
    since: Instant,
}

impl Caller {
    fn deadline(&self) -> Instant {
        self.since
            + match &self.knock {
                None => QUIET,
                Some(Knock::Step(_)) => UNKNOWN,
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
    listener: Listener,
    link: Option<Endpoint>,
    welcomed: bool,
    params: NodeParams,
    retry_at: Instant,
    backoff: Duration,
    vitals_at: Instant,
    runs: BTreeMap<Run, Record>,
    shepherds: HashMap<u64, Run>,
    callers: HashMap<u64, Caller>,
    /// Shepherds that have said goodbye and are about to exit.
    exiting: Vec<Child>,
    dying: Vec<Dying>,
    /// Run directories to be removed.
    bin: mpsc::Sender<PathBuf>,
    health: Health,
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

/// Removes run directories, in a thread of its own: on a busy disk that takes a tenth of a
/// second, which the daemon's loop must not wait for.
fn remover() -> io::Result<mpsc::Sender<PathBuf>> {
    let (bin, full) = mpsc::channel::<PathBuf>();
    let thread = std::thread::Builder::new().name("remove".into());
    thread.spawn(move || {
        for dir in full {
            match std::fs::remove_dir_all(&dir) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => {
                    log(format!("cannot remove {}: {e}", dir.display()));
                }
                _ => {}
            }
        }
    })?;
    Ok(bin)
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
        if spool::is_new(&options.spool_dir) {
            cgroup::end_unknown(&options.spool_dir);
        }
        let cgroups = cgroup::delegate(&options.name, &options.spool_dir);
        let topology = hardware::own_topology();
        let mut hardware = hardware::describe(&topology);
        // The site's own meter is only known once the controller has spoken; ours is asked.
        let (found, slices) = hardware::found_gpus(&topology, None);
        hardware.gpus = found;
        let gpus = hardware
            .gpus
            .iter()
            .map(|g| PathBuf::from(&g.file))
            .collect();
        hardware.gpu_driver = hardware::gpu_driver(Path::new("/sys"), &hardware.gpus);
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
            health,
            epoch: spool::epoch(&options.spool_dir)?,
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
            retry_at: Instant::now(),
            backoff: RETRY.0,
            vitals_at: Instant::now(),
            runs: BTreeMap::new(),
            shepherds: HashMap::new(),
            callers: HashMap::new(),
            exiting: Vec::new(),
            dying: Vec::new(),
            bin: remover()?,
            tenants: Tenants::new(METER),
            complaint: String::new(),
            failing: None,
            next: FIRST,
        };
        daemon.recover()?;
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
            let mut record = Record {
                // With the record damaged only root can talk to the run.
                facts: Facts::read(&facts).unwrap_or(Facts {
                    owner: u32::MAX,
                    ..Facts::default()
                }),
                report: stored_report(&dir),
                enforce: None,
                shepherd: None,
                process: None,
                dir,
            };
            let mut gone = false;
            if record.report.is_none() {
                match self.listen_to(run, &record.dir) {
                    Ok(shepherd) => {
                        record.shepherd = Some(shepherd);
                        self.tenants.join(run, &record.facts, &record.dir);
                    }
                    Err(_) => gone = true,
                }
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
        let mut ready = Vec::new();
        loop {
            self.connect();
            self.poller.wait(self.timeout(), &mut ready)?;
            for r in &ready {
                match r.token {
                    STOP => {
                        self.leave();
                        return Ok(());
                    }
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

    fn leave(&mut self) {
        self.health.stop();
        let idle = self.runs.values().all(|r| r.report.is_some());
        if let Some(cgroups) = &mut self.cgroups {
            cgroups.release(idle);
        }
    }

    // --- time ---------------------------------------------------------------------------

    fn tick(&mut self) {
        self.exiting
            .retain_mut(|c| matches!(c.try_wait(), Ok(None)));
        self.bury();
        let now = Instant::now();
        let late: Vec<(u64, bool)> = self
            .callers
            .iter()
            .filter(|(_, c)| c.deadline() <= now)
            .map(|(t, c)| (*t, matches!(c.knock, Some(Knock::Step(_)))))
            .collect();
        for (token, step) in late {
            if step {
                self.refuse(token, "Invalid job id specified");
            } else {
                self.refuse(token, "the job did not arrive on this node");
            }
        }
        let due = self
            .runs
            .iter()
            .filter(|(_, r)| r.enforce.is_some_and(|(at, _)| at <= now));
        let due: Vec<Run> = due.map(|(run, _)| *run).collect();
        for run in due {
            self.enforce(run);
        }
        let words = self.tenants.tick(&self.poller);
        self.act(words);
        self.health.tick(&self.poller, now);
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
        let dying = (!self.dying.is_empty()).then(|| now + Duration::from_millis(5));
        let callers = self.callers.values().map(Caller::deadline);
        let enforced = self.runs.values().filter_map(|r| r.enforce.map(|e| e.0));
        [retry, vitals, exiting, dying, gpus, self.health.deadline()]
            .into_iter()
            .flatten()
            .chain(callers)
            .chain(enforced)
            .min()
            .map(|t| t.saturating_duration_since(now))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
