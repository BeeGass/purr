//! The part of the cgroup tree that belongs to us, and the groups in it.
//!
//! ```text
//! <root>/daemon       the node daemon, or in a scope made for the jobs
//! <root>/keeper       what keeps that scope open
//! <root>/shepherds    the shepherds, outside the limits of their jobs
//! <root>/job_N        limits of job N
//! <root>/job_N/step_S its processes
//! ```

use std::ffi::{CStr, OsStr};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use purr_core::job::{Oom, Throttling, Usage};
use purr_net::poll::Poller;
use rustix::fs::Access;
use serde::{Deserialize, Serialize};

/// Where cgroup v2 is mounted.
pub(crate) const MOUNT: &str = "/sys/fs/cgroup";
const DAEMON: &str = "daemon";
const KEEPER: &str = "keeper";
const SHEPHERDS: &str = "shepherds";
/// How long systemd has to make a scope.
const SCOPE_WAIT: Duration = Duration::from_secs(10);
/// How often a keeper looks whether it is still wanted.
const KEEP_CHECK: Duration = Duration::from_secs(5);
/// What a keeper is called among the processes.
const KEEPER_NAME: &CStr = c"purr-keeper";
/// How long processes that are killed may take to be gone.
const END_WAIT: Duration = Duration::from_secs(5);

// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal flags (memory, cpu, cpuset, pids, io)
/// Where job cgroups go, and which controllers work there.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Tree {
    pub(crate) root: PathBuf,
    pub(crate) memory: bool,
    pub(crate) cpu: bool,
    pub(crate) cpuset: bool,
    pub(crate) pids: bool,
    pub(crate) io: bool,
}

/// A tree taken over by the daemon.
#[derive(Debug)]
pub(crate) struct Delegation {
    pub(crate) tree: Tree,
    /// The group the daemon was in, if it had to move.
    was: Option<PathBuf>,
    /// The tree is a scope of its own, and the keeper is ours if we started it.
    scope: bool,
    keeper: Option<Child>,
}

fn writable(dir: &Path) -> bool {
    let procs = dir.join("cgroup.procs");
    rustix::fs::access(dir, Access::WRITE_OK).is_ok()
        && rustix::fs::access(&procs, Access::WRITE_OK).is_ok()
}

fn make(dir: &Path) -> io::Result<()> {
    match std::fs::create_dir(dir) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => Err(e),
        _ => Ok(()),
    }
}

/// Lets the children of a group use what it may use itself.
fn enable(group: &Path) {
    let have = std::fs::read_to_string(group.join("cgroup.controllers")).unwrap_or_default();
    let wanted = ["cpuset", "cpu", "memory", "pids", "io"];
    for c in wanted
        .iter()
        .filter(|c| have.split_whitespace().any(|h| h == **c))
    {
        // Refused where other processes share the group; what worked is read back.
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort controller delegation; actual controllers are read back
        let _ = std::fs::write(group.join("cgroup.subtree_control"), format!("+{c}"));
    }
}

/// The group a process is in, from the text of its `/proc/<pid>/cgroup`.
pub(crate) fn group_of(mount: &Path, text: &str) -> Option<PathBuf> {
    let path = text.lines().find_map(|l| l.strip_prefix("0::/"))?;
    Some(mount.join(path))
}

/// Sets up a tree below `root`, which holds no processes of its own.
fn tree(root: PathBuf) -> io::Result<Tree> {
    make(&root.join(SHEPHERDS))?;
    enable(&root);
    let on = std::fs::read_to_string(root.join("cgroup.subtree_control"))?;
    let has = |c: &str| on.split_whitespace().any(|h| h == c);
    Ok(Tree {
        memory: has("memory"),
        cpu: has("cpu"),
        cpuset: has("cpuset"),
        pids: has("pids"),
        io: has("io"),
        root,
    })
}

/// Takes over the tree below `root` and moves the daemon into its own group there.
fn occupy(root: PathBuf, own: &Path) -> io::Result<Delegation> {
    let daemon = root.join(DAEMON);
    let mut was = None;
    if own != daemon {
        make(&daemon)?;
        std::fs::write(daemon.join("cgroup.procs"), "0")?;
        was = Some(own.to_owned());
    }
    Ok(Delegation {
        tree: tree(root)?,
        was,
        scope: false,
        keeper: None,
    })
}

/// True if a group is that of a systemd service, `DelegateSubgroup` or not.
fn of_service(own: &Path) -> bool {
    let unit = if own.ends_with(DAEMON) {
        own.parent()
    } else {
        Some(own)
    };
    unit.and_then(Path::extension)
        .is_some_and(|e| e == "service")
}

/// Asks systemd for a scope and leaves a keeper in it, which tells where it is.
fn start_scope(name: &str, note: &Path, user: bool, oom: bool) -> io::Result<(PathBuf, Child)> {
    static MADE: AtomicU32 = AtomicU32::new(0);
    let plain: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let number = MADE.fetch_add(1, Ordering::Relaxed);
    let me = std::process::id();
    let mut command = Command::new("systemd-run");
    if user {
        command.arg("--user");
    }
    command.args(["--scope", "--quiet", "--collect"]);
    command.args(["-p", "Delegate=yes", "-p", "TasksMax=infinity"]);
    if oom {
        // By default one job that runs out of memory takes the whole scope with it. Systemd
        // older than 253 knows no such property, and does not act on scopes either.
        command.args(["-p", "OOMPolicy=continue"]);
    }
    let mut keeper = command
        .arg(format!("--unit=purr-{plain}-jobs-{me}-{number}.scope"))
        .arg(format!("--description=Jobs of purr on node {name}"))
        .arg("--")
        // Of this process, so that it works after the binary was replaced.
        .arg(format!("/proc/{me}/exe"))
        .args(["shepherd", "--keep"])
        .arg(note)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let said = keeper.stdout.take().map(first_line).transpose();
    match said {
        Ok(Some(line)) if Path::new(&line).starts_with(MOUNT) => Ok((line.into(), keeper)),
        _ => {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort cleanup of failed systemd-run keeper
            let _ = keeper.kill();
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort reap of failed systemd-run keeper
            let _ = keeper.wait();
            Err(io::Error::other("systemd-run made no scope"))
        }
    }
}

fn first_line(from: ChildStdout) -> io::Result<String> {
    let poller = Poller::new()?;
    poller.add(&from, 0, false)?;
    let mut ready = Vec::new();
    poller.wait(Some(SCOPE_WAIT), &mut ready)?;
    let mut line = String::new();
    if !ready.is_empty() {
        BufReader::new(from).read_line(&mut line)?;
    }
    line.truncate(line.trim_end().len());
    Ok(line)
}

/// A scope of its own for the jobs. That of an earlier daemon is used again while its keeper
/// lives.
fn in_scope(name: &str, spool: &Path, own: &Path) -> io::Result<Delegation> {
    let note = spool.join("scope");
    let kept = std::fs::read_to_string(&note)
        .ok()
        .and_then(|text| text.lines().next().map(PathBuf::from))
        .filter(|root| root.starts_with(MOUNT) && kept_open(root));
    let (root, keeper) = if let Some(root) = kept {
        (root, None)
    } else {
        let user = own.iter().any(|part| part.as_bytes().starts_with(b"user@"));
        let (root, keeper) = start_scope(name, &note, user, true)
            .or_else(|_| start_scope(name, &note, user, false))?;
        (root, Some(keeper))
    };
    // The keeper leaves once the daemon named here is gone and nothing is left to keep.
    let text = format!("{}\n{}\n", root.display(), std::process::id());
    crate::spool::write(&note, text.as_bytes())?;
    Ok(Delegation {
        tree: tree(root)?,
        was: None,
        scope: true,
        keeper,
    })
}

fn kept_open(root: &Path) -> bool {
    !Group(root.join(KEEPER)).pids().is_empty()
}

/// The scopes that are held open for daemons with this spool. Its directory may have been
/// cleared meanwhile, but whoever holds a scope still has its name.
fn scopes_of(spool: &Path) -> io::Result<Vec<PathBuf>> {
    let (proc, spool) = (Path::new("/proc"), std::fs::canonicalize(spool)?);
    // The same name means another place in another container.
    let view = std::fs::read_link("/proc/self/ns/mnt")?;
    let mut found = Vec::new();
    for entry in std::fs::read_dir(proc)?.flatten() {
        let dir = entry.path();
        let text = |file: &str| std::fs::read_to_string(dir.join(file)).unwrap_or_default();
        if text("comm").trim_end() != KEEPER_NAME.to_string_lossy() {
            continue;
        }
        let command = std::fs::read(dir.join("cmdline")).unwrap_or_default();
        let mut args = command.split(|b| *b == 0).skip_while(|a| *a != b"--keep");
        let note = args.nth(1).map(|a| Path::new(OsStr::from_bytes(a)));
        let kept_for = note.and_then(|n| std::fs::canonicalize(n.parent()?).ok());
        if kept_for.is_none_or(|s| s != spool)
            || std::fs::read_link(dir.join("ns/mnt")).ok().as_ref() != Some(&view)
        {
            continue;
        }
        let group = group_of(Path::new(MOUNT), &text("cgroup")).filter(|g| g.ends_with(KEEPER));
        found.extend(group.as_deref().and_then(Path::parent).map(Path::to_owned));
    }
    Ok(found)
}

/// Ends what an earlier daemon with this spool left running, for one that finds it empty: with
/// the records gone the controller counts these jobs as lost, and may start them again at once.
pub(crate) fn end_unknown(spool: &Path) {
    for root in scopes_of(spool).unwrap_or_default() {
        let group = Group(root);
        if group.pids().len() > 1 {
            crate::daemon::log("jobs still run here, but their records are gone: they are ended");
        }
        group.kill();
        let until = Instant::now() + END_WAIT;
        while group.populated() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// `shepherd --keep NOTE`: holds a scope open. It says where the scope is, moves into a group
/// of its own so that the scope can hand out controllers, and stays until the daemon named in
/// `note` is gone and the scope holds nothing else.
pub(crate) fn keep(note: &Path) -> io::Result<()> {
    // Not to be ended with the terminal or session of whoever started the daemon.
    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort setsid; keeper may already be session leader
    let _ = rustix::process::setsid();
    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort process name decoration
    let _ = rustix::thread::set_name(KEEPER_NAME);
    let text = std::fs::read_to_string("/proc/self/cgroup")?;
    let own = group_of(Path::new(MOUNT), &text)
        .ok_or_else(|| io::Error::other("no cgroup v2 hierarchy"))?;
    let keeper = own.join(KEEPER);
    make(&keeper)?;
    std::fs::write(keeper.join("cgroup.procs"), "0")?;
    let mut out = io::stdout();
    out.write_all(own.as_os_str().as_bytes())?;
    out.write_all(b"\n")?;
    out.flush()?;
    loop {
        std::thread::sleep(KEEP_CHECK);
        let owner = std::fs::read_to_string(note)
            .ok()
            .and_then(|text| text.lines().nth(1)?.parse::<u32>().ok());
        let waited_for = owner.is_some_and(|pid| Path::new("/proc").join(pid.to_string()).exists());
        if !waited_for && Group(own.clone()).pids() == [std::process::id()] {
            return Ok(());
        }
    }
}

/// Finds the cgroup tree for the jobs.
///
/// A daemon that systemd runs as a service cannot keep them below its own group: a restart of
/// the service takes the controllers of that group away, and with them every limit below it,
/// or fails on them. It makes a scope for the jobs instead, as slurmd does. Otherwise the tree
/// is the group the daemon was started in, or its parent if that is a `DelegateSubgroup`, and
/// root can always make one of its own.
pub(crate) fn delegate(name: &str, spool: &Path) -> Option<Delegation> {
    let mount = Path::new(MOUNT);
    if !mount.join("cgroup.controllers").exists() {
        return None;
    }
    let own = group_of(mount, &std::fs::read_to_string("/proc/self/cgroup").ok()?)?;
    let started = std::env::var("SYSTEMD_EXEC_PID");
    if of_service(&own) && started.is_ok_and(|pid| pid == std::process::id().to_string()) {
        match in_scope(name, spool, &own) {
            Ok(found) => return Some(found),
            Err(e) => crate::daemon::log(format!(
                "no scope for the jobs ({e}): they share the service's cgroup, where a restart \
                 of the service disturbs them"
            )),
        }
    }
    let parent = own
        .parent()
        .filter(|p| *p != mount && own.ends_with(DAEMON) && writable(p));
    let first = parent.map(Path::to_owned).or_else(|| {
        // The root of the whole hierarchy is never ours to carve up.
        (own != mount && writable(&own)).then(|| own.clone())
    });
    let mut found = first.and_then(|root| occupy(root, &own).ok());
    if !found.as_ref().is_some_and(|d| d.tree.memory) && rustix::process::geteuid().is_root() {
        let ours = mount.join("purr");
        enable(mount);
        if make(&ours).is_ok() {
            let now = found
                .as_ref()
                .map_or_else(|| own.clone(), |d| d.tree.root.join(DAEMON));
            if let Ok(mut d) = occupy(ours, &now) {
                d.was = Some(own);
                found = Some(d);
            }
        }
    }
    found
}

impl Delegation {
    /// True if the tree was a scope and nothing holds it open any more.
    pub(crate) fn gone(&self) -> bool {
        self.scope && !kept_open(&self.tree.root)
    }

    /// Undoes what can be undone when the daemon stops: jobs that still run stay.
    pub(crate) fn release(&mut self, idle: bool) {
        let root = &self.tree.root;
        if self.scope {
            // The scope goes with its last process.
            if idle {
                for pid in Group(root.join(KEEPER)).pids() {
                    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort keeper kill; process may already have exited
                    let _ = purr_sys::process::kill(pid as i32, libc::SIGKILL);
                }
                if let Some(keeper) = &mut self.keeper {
                    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort reap of stopped keeper child
                    let _ = keeper.wait();
                }
            }
            return;
        }
        if let Some(was) = &self.was {
            // Fails where controllers are in use; the empty group then stays until the unit
            // or session that holds it ends.
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort migration back to original cgroup on release
            let _ = std::fs::write(was.join("cgroup.procs"), "0");
        }
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort empty cgroup removal on release
        let _ = std::fs::remove_dir(root.join(DAEMON));
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort empty cgroup removal on release
        let _ = std::fs::remove_dir(root.join(SHEPHERDS));
        if root.starts_with(MOUNT) && root.ends_with("purr") {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort empty cgroup removal on release
            let _ = std::fs::remove_dir(root);
        }
    }
}

impl Tree {
    /// Moves the calling process out of the daemon's group into that of the shepherds.
    pub(crate) fn join_shepherds(&self) -> io::Result<()> {
        let group = self.root.join(SHEPHERDS);
        make(&group)?;
        std::fs::write(group.join("cgroup.procs"), "0")
    }

    /// Creates the group of a job. An earlier attempt of the same job may still be on its way
    /// out, in which case the name carries the attempt.
    pub(crate) fn job(&self, job: u32, attempt: u32) -> io::Result<Group> {
        let plain = self.root.join(format!("job_{job}"));
        match std::fs::create_dir(&plain) {
            Ok(()) => Ok(Group(plain)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                let other = self.root.join(format!("job_{job}.{attempt}"));
                make(&other)?;
                Ok(Group(other))
            }
            Err(e) => Err(e),
        }
    }

    /// The controllers to pass on to the groups of the steps.
    fn controllers(&self) -> impl Iterator<Item = &'static str> {
        [
            ("cpuset", self.cpuset),
            ("cpu", self.cpu),
            ("memory", self.memory),
            ("pids", self.pids),
            ("io", self.io),
        ]
        .into_iter()
        .filter_map(|(name, on)| on.then_some(name))
    }
}

/// One cgroup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Group(pub(crate) PathBuf);

/// The value after `key` in a file of lines such as `oom_kill 0`.
fn field(text: &str, key: &str) -> u64 {
    counter(text, key).unwrap_or(0)
}

fn counter(text: &str, key: &str) -> Option<u64> {
    text.lines()
        .find_map(|l| l.strip_prefix(key)?.strip_prefix(' '))
        .and_then(|v| v.trim().parse().ok())
}

impl Group {
    fn text(&self, file: &str) -> String {
        std::fs::read_to_string(self.0.join(file)).unwrap_or_default()
    }

    pub(crate) fn set(&self, file: &str, value: &str) -> io::Result<()> {
        std::fs::write(self.0.join(file), value)
            .map_err(|e| io::Error::new(e.kind(), format!("cannot set {file} to {value}: {e}")))
    }

    /// Creates a group below this one.
    pub(crate) fn child(&self, name: &str) -> io::Result<Self> {
        let path = self.0.join(name);
        make(&path)?;
        Ok(Self(path))
    }

    /// Gives the groups below this one the controllers of the tree.
    pub(crate) fn share(&self, tree: &Tree) {
        for c in tree.controllers() {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort controller delegation to child cgroups
            let _ = std::fs::write(self.0.join("cgroup.subtree_control"), format!("+{c}"));
        }
    }

    /// The directory, for starting a process in the group.
    pub(crate) fn dir(&self) -> io::Result<std::fs::File> {
        std::fs::File::open(&self.0)
    }

    fn children(&self) -> impl Iterator<Item = Self> {
        std::fs::read_dir(&self.0)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .map(|e| Self(e.path()))
    }

    /// The processes in the group and below.
    pub(crate) fn pids(&self) -> Vec<u32> {
        let mut out: Vec<u32> = self
            .text("cgroup.procs")
            .lines()
            .filter_map(|l| l.parse().ok())
            .collect();
        for child in self.children() {
            out.extend(child.pids());
        }
        out
    }

    /// True while any process is left.
    pub(crate) fn populated(&self) -> bool {
        field(&self.text("cgroup.events"), "populated") == 1
    }

    /// Sends a signal to every process.
    pub(crate) fn signal(&self, signal: i32) {
        for pid in self.pids() {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort signal; process may already have exited
            let _ = purr_sys::process::kill(pid as i32, signal);
        }
    }

    /// Kills every process, including any that are being created.
    pub(crate) fn kill(&self) {
        // Kernels before 5.14 lack the file.
        if std::fs::write(self.0.join("cgroup.kill"), "1").is_err() {
            self.signal(libc::SIGKILL);
        }
    }

    /// Stops or continues every process.
    pub(crate) fn freeze(&self, on: bool) -> io::Result<()> {
        self.set("cgroup.freeze", if on { "1" } else { "0" })
    }

    /// Removes the group and those below it, which must be empty.
    pub(crate) fn remove(&self) -> io::Result<()> {
        for child in self.children() {
            child.remove()?;
        }
        match std::fs::remove_dir(&self.0) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    /// User and system CPU time in microseconds.
    pub(crate) fn cpu_us(&self) -> (u64, u64) {
        let text = self.text("cpu.stat");
        (field(&text, "user_usec"), field(&text, "system_usec"))
    }

    /// Anonymous and shared memory now in use, in KB.
    pub(crate) fn resident_kb(&self) -> u64 {
        let text = self.text("memory.stat");
        field(&text, "anon").saturating_add(field(&text, "shmem")) / 1024
    }

    /// One read supplies the resident sample and the two disjoint components.
    /// File already includes shared memory, so never add shmem to it again.
    pub(crate) fn sample_memory(&self, usage: &mut Usage) -> u64 {
        let text = self.text("memory.stat");
        let anon = counter(&text, "anon");
        if let (Some(anon), Some(file)) = (anon, counter(&text, "file")) {
            let measured = usage.measurements.get_or_insert_default();
            measured
                .memory
                .get_or_insert_default()
                .observe(anon / 1024, file / 1024);
        }
        anon.unwrap_or(0).saturating_add(field(&text, "shmem")) / 1024
    }

    /// Read the cumulative counters exactly once, before removing the group.
    /// Parent counters already include the children. Never add the two.
    pub(crate) fn finish_usage(&self, usage: &mut Usage) -> u64 {
        self.sample_memory(usage);
        let measured = usage.measurements.get_or_insert_default();
        let cpu = self.text("cpu.stat");
        if let (Some(user), Some(system)) =
            (counter(&cpu, "user_usec"), counter(&cpu, "system_usec"))
        {
            usage.user_us = user;
            usage.sys_us = system;
        }
        if let (Some(periods), Some(throttled), Some(throttled_us)) = (
            counter(&cpu, "nr_periods"),
            counter(&cpu, "nr_throttled"),
            counter(&cpu, "throttled_usec"),
        ) {
            measured.cpu = Some(Throttling {
                nodes: 1,
                periods,
                throttled,
                throttled_us,
            });
        }
        if let Ok(bytes) = self.text("memory.peak").trim().parse::<u64>() {
            usage.mem_peak_kb = bytes / 1024;
            measured.charged_peak_kb = Some(usage.mem_peak_kb);
        }
        let events = self.text("memory.events");
        let kills = counter(&events, "oom_kill");
        if let (Some(events), Some(kills)) = (counter(&events, "oom"), kills) {
            measured.oom = Some(Oom {
                nodes: 1,
                events,
                kills,
            });
        }
        kills.unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyed_files_are_read_by_whole_words() {
        let text = "populated 1\nfrozen 0\n";
        assert_eq!(field(text, "populated"), 1);
        assert_eq!(field(text, "frozen"), 0);
        assert_eq!(field("oom_kill_disable 1\noom_kill 3\n", "oom_kill"), 3);
        assert_eq!(field("anon_thp 9\nanon 5\n", "anon"), 5);
        assert_eq!(field(text, "missing"), 0);
    }

    #[test]
    fn observations_are_coherent_missing_is_distinct_and_totals_are_not_resampled() {
        let dir = tempfile::tempdir().unwrap();
        let g = Group(dir.path().to_owned());
        let write = |file: &str, text: &str| std::fs::write(dir.path().join(file), text).unwrap();
        let mut usage = Usage {
            user_us: 71,
            ..Usage::default()
        };
        assert_eq!(g.finish_usage(&mut usage), 0);
        assert_eq!(
            usage.measurements.unwrap(),
            purr_core::job::Measurements::default()
        );
        assert_eq!(usage.user_us, 71);
        write(
            "cpu.stat",
            "user_usec 2\nsystem_usec 3\nnr_periods 22\nnr_throttled 3\nthrottled_usec 5500\n",
        );
        write(
            "memory.stat",
            "anon_thp 102400\nanon 10240\nfile 2048\nshmem 1024\n",
        );
        assert_eq!(g.sample_memory(&mut usage), 11);
        write("memory.stat", "file 10240\nanon 1024\n");
        write("memory.peak", "20480\n");
        write("memory.events", "oom 17\noom_kill 2\noom_group_kill 1\n");
        assert_eq!(g.finish_usage(&mut usage), 2);
        let m = usage.measurements.unwrap();
        assert_eq!((usage.user_us, usage.sys_us, usage.mem_peak_kb), (2, 3, 20));
        assert_eq!(
            m.cpu.unwrap(),
            Throttling {
                nodes: 1,
                periods: 22,
                throttled: 3,
                throttled_us: 5500
            }
        );
        assert_eq!(
            m.oom.unwrap(),
            Oom {
                nodes: 1,
                events: 17,
                kills: 2
            }
        );
        let split = m.memory.unwrap();
        assert_eq!(
            (split.samples, split.max_anon_kb, split.max_file_kb),
            (2, 10, 10)
        );
        assert_eq!((split.peak_anon_kb, split.peak_file_kb), (10, 2));
    }

    #[test]
    fn the_unified_line_names_the_group() {
        let mount = Path::new("/sys/fs/cgroup");
        let text = "1:name=systemd:/x\n0::/user.slice/a.scope\n";
        assert_eq!(
            group_of(mount, text),
            Some(mount.join("user.slice/a.scope"))
        );
        assert_eq!(group_of(mount, "0::/\n"), Some(mount.to_owned()));
        assert_eq!(group_of(mount, "2:cpu:/y\n"), None);
    }

    #[test]
    fn job_groups_of_two_attempts_do_not_collide() {
        let dir = tempfile::tempdir().unwrap();
        let tree = Tree {
            root: dir.path().to_owned(),
            ..Tree::default()
        };
        let first = tree.job(7, 0).unwrap();
        let second = tree.job(7, 1).unwrap();
        assert_eq!(first.0, dir.path().join("job_7"));
        assert_eq!(second.0, dir.path().join("job_7.1"));
    }
}
