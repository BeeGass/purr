//! Real daemons in a temporary directory, run by whoever runs the tests, and the real
//! commands against them. Nothing outlives a test, also when it fails.

// Helpers of tests fail their test by panicking, and not every test uses all of them.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, dead_code)]

mod commit_mode;

use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process};

/// How long anything may take before a test gives up.
pub(crate) const PATIENCE: Duration = Duration::from_secs(30);

/// The binary under test.
pub(crate) const PURR: &str = env!("CARGO_BIN_EXE_purr");

pub(crate) struct Site {
    pub(crate) dir: tempfile::TempDir,
    daemons: Vec<Child>,
    /// Keep separately prepared sites from being assigned the same port.
    reservations: Vec<TcpListener>,
}

pub(crate) fn hostname() -> String {
    let uname = rustix::system::uname();
    let full = uname.nodename().to_string_lossy().into_owned();
    full.split('.').next().unwrap_or_default().to_owned()
}

/// Reserves a loopback listener below Linux/macOS ephemeral `connect()` port ranges
/// (`12000..32000`, below `32768..60999`), unique across all calls in this test binary.
pub(crate) fn reserve_listener() -> TcpListener {
    static USED: std::sync::Mutex<std::collections::BTreeSet<u16>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    let mut used = USED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let base = 12_000u32;
    let span = 20_000u32;
    let seed = std::process::id().wrapping_mul(257);
    for step in 0..span {
        let candidate = u16::try_from(base + ((seed.wrapping_add(step)) % span)).unwrap_or(15_000);
        if used.contains(&candidate) {
            continue;
        }
        if let Ok(listener) = TcpListener::bind(("127.0.0.1", candidate)) {
            used.insert(candidate);
            return listener;
        }
    }
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    used.insert(listener.local_addr().unwrap().port());
    listener
}

/// A port nobody listens on right now, unique across all calls in this test process.
pub(crate) fn free_port() -> u16 {
    reserve_listener().local_addr().unwrap().port()
}

/// Tries until something is there.
#[track_caller]
pub(crate) fn until<T>(what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + PATIENCE;
    loop {
        if let Some(found) = probe() {
            return found;
        }
        assert!(Instant::now() < end, "gave up waiting until {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

impl Site {
    /// Writes `slurm.conf` with a partition `main` of the given nodes; `extra` comes first.
    /// The cluster is called `e2e` unless `extra` says otherwise.
    pub(crate) fn new(nodes: &str, extra: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().display();
        let name = if extra.contains("ClusterName=") {
            ""
        } else {
            "ClusterName=e2e"
        };
        let conf = format!(
            "{name}\n\
             StateSaveLocation={path}/state\n\
             SlurmdSpoolDir={path}/spool\n\
             ReturnToService=2\n\
             {extra}\n\
             {nodes}\n\
             PartitionName=main Nodes=ALL Default=YES MaxTime=INFINITE State=UP\n"
        );
        std::fs::write(dir.path().join("slurm.conf"), conf).unwrap();
        Self {
            dir,
            daemons: Vec::new(),
            reservations: Vec::new(),
        }
    }

    pub(crate) fn reserve(&mut self, listener: TcpListener) {
        self.reservations.push(listener);
    }

    /// A one-node cluster of this host.
    pub(crate) fn one_node(extra: &str) -> Self {
        let host = hostname();
        let extra = format!("SlurmctldHost={host}\n{extra}");
        let nodes = format!("NodeName={host} CPUs=4 RealMemory=4000");
        Self::new(&nodes, &extra)
    }

    pub(crate) fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    pub(crate) fn conf(&self) -> PathBuf {
        self.path("slurm.conf")
    }

    /// Writes an executable shell script and returns its path.
    pub(crate) fn script(&self, name: &str, body: &str) -> String {
        let path = self.path(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.display().to_string()
    }

    /// Starts `purr ROLE` with run and state directories under `host`, and waits for its
    /// socket. Returns its position.
    pub(crate) fn start(&mut self, role: &str, host: &str, extra: &[&str]) -> usize {
        self.start_with(Path::new(PURR), role, host, extra)
    }

    pub(crate) fn start_with(
        &mut self,
        binary: &Path,
        role: &str,
        host: &str,
        extra: &[&str],
    ) -> usize {
        commit_mode::configure(&self.path("purr.conf"));
        let dir = self.path(host);
        std::fs::create_dir_all(&dir).unwrap();
        let log = std::fs::File::options()
            .create(true)
            .append(true)
            .open(dir.join(format!("{role}.log")))
            .unwrap();
        self.reservations.clear();
        let child = self
            .environment(Command::new(binary), host)
            .arg(role)
            .arg("--config")
            .arg(self.conf())
            .arg("--run-dir")
            .arg(dir.join("run"))
            .arg("--state-dir")
            .arg(dir.join("state"))
            .arg("--spool-dir")
            .arg(dir.join("spool"))
            .args(extra)
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        self.daemons.push(child);
        let socket = if role == "noded" {
            "node.sock"
        } else {
            "ctl.sock"
        };
        let socket = dir.join("run").join(socket);
        let at = self.daemons.len() - 1;
        until("the daemon listens", || {
            let exited = self.daemons[at].try_wait().unwrap();
            assert!(
                exited.is_none(),
                "{role} stopped with {exited:?}: {}",
                std::fs::read_to_string(dir.join(format!("{role}.log"))).unwrap_or_default()
            );
            // A daemon that was killed leaves its socket behind, so only an answer counts.
            UnixStream::connect(&socket).ok()
        });
        at
    }

    pub(crate) fn pid(&self, at: usize) -> u32 {
        self.daemons[at].id()
    }

    /// Sends a daemon a signal.
    pub(crate) fn signal(&self, at: usize, signal: Signal) {
        let pid = Pid::from_child(&self.daemons[at]);
        kill_process(pid, signal).unwrap();
    }

    /// Waits for a daemon that was told to end.
    pub(crate) fn reap(&mut self, at: usize) -> std::process::ExitStatus {
        until("the daemon has ended", || {
            self.daemons[at].try_wait().unwrap()
        })
    }

    fn environment(&self, mut command: Command, host: &str) -> Command {
        command
            .env_clear()
            // Commands by name must be ours, never those of a scheduler installed here.
            .env(
                "PATH",
                format!(
                    "{}:/usr/bin:/bin",
                    self.path(host).join("run/bin").display()
                ),
            )
            .env("HOME", self.dir.path())
            .env("PURR_RUN_DIR", self.path(host).join("run"))
            .current_dir(self.dir.path());
        command
    }

    /// Starts a command of the cluster, as a user of `host` would.
    pub(crate) fn spawn_on(&self, host: &str, name: &str, args: &[&str]) -> Child {
        let link = self.path(host).join("run/bin").join(name);
        let program = if link.exists() {
            link
        } else {
            // A host without a controller has no links of its own.
            PathBuf::from(PURR)
        };
        let mut command = self.environment(Command::new(&program), host);
        if program == Path::new(PURR) {
            command.arg(name);
        }
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    /// Runs a command of the cluster to its end.
    pub(crate) fn run_on(&self, host: &str, name: &str, args: &[&str]) -> Output {
        Self::finished(self.spawn_on(host, name, args), name)
    }

    /// Waits for a command that was started.
    pub(crate) fn finished(child: Child, name: &str) -> Output {
        let pid = Pid::from_child(&child);
        let (done, waited) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let output = child.wait_with_output();
            let _ = done.send(());
            output
        });
        if waited.recv_timeout(PATIENCE).is_err() {
            let _ = kill_process(pid, Signal::KILL);
            panic!("{name} did not finish");
        }
        waiter.join().unwrap().unwrap()
    }

    pub(crate) fn run(&self, name: &str, args: &[&str]) -> Output {
        self.run_on("a", name, args)
    }

    /// Runs a command that must succeed and returns what it printed.
    #[track_caller]
    pub(crate) fn text(&self, name: &str, args: &[&str]) -> String {
        let output = self.run(name, args);
        assert!(
            output.status.success(),
            "{name} {args:?}: {}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    /// Runs a subcommand of the binary that needs no daemon.
    #[track_caller]
    pub(crate) fn binary(args: &[&str]) -> String {
        let output = Command::new(PURR).args(args).output().unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    /// Waits until a job has left the queue.
    pub(crate) fn finish(&self, job: &str) {
        until(&format!("job {job} is over"), || {
            let output = self.run("squeue", &["-h", "-j", job, "-o", "%T"]);
            output.stdout.is_empty().then_some(())
        });
    }
}

/// Processes that have anything to do with a directory: what tests must not leave behind.
fn belonging_to(dir: &Path) -> Vec<Pid> {
    let needle = dir.as_os_str().as_encoded_bytes();
    let mentions = |bytes: Vec<u8>| bytes.windows(needle.len()).any(|w| w == needle);
    let own = std::process::id().to_string();
    let entries = std::fs::read_dir("/proc").into_iter().flatten().flatten();
    entries
        .filter(|e| e.file_name() != *own)
        .filter(|e| {
            let path = e.path();
            std::fs::read(path.join("cmdline")).is_ok_and(mentions)
                || std::fs::read(path.join("environ")).is_ok_and(mentions)
                || std::fs::read_link(path.join("cwd")).is_ok_and(|c| c.starts_with(dir))
        })
        .filter_map(|e| Pid::from_raw(e.file_name().to_str()?.parse().ok()?))
        .collect()
}

impl Drop for Site {
    fn drop(&mut self) {
        // Jobs first: they outlive their daemons by design.
        if self.path("a/run/bin/scancel").exists() {
            let _ = self.run(
                "scancel",
                &["--user", &rustix::process::getuid().to_string()],
            );
        }
        for child in &mut self.daemons {
            let _ = kill_process(Pid::from_child(child), Signal::TERM);
        }
        let end = Instant::now() + Duration::from_secs(10);
        for child in &mut self.daemons {
            while child.try_wait().ok().flatten().is_none() {
                if Instant::now() > end {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        for pid in belonging_to(self.dir.path()) {
            let _ = kill_process(pid, Signal::KILL);
        }
    }
}
