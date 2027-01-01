//! Clusters for tests: the daemons run as transient services of the user, just as the unit in
//! `packaging/systemd` runs them, each with a cgroup of its own. So one machine can be many nodes.

#[path = "../common/commit_mode.rs"]
mod commit_mode;

use std::fmt::Write as _;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use purr_core::ids::JobId;
use purr_core::msg::{JobChange, JobSel, PROTOCOL, Reply, Request};
use purr_core::time::Span;
use purr_net::{ClientMsg, Conn, Hello, Role, ServerMsg};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::process::Pid;
use tempfile::TempDir;

pub(crate) const BINARY: &str = env!("CARGO_BIN_EXE_purr");

/// How long anything may take. Generous, because the machine may be busy.
const PATIENCE: Duration = Duration::from_secs(10);

/// Runs `systemctl --user`.
fn systemctl(args: &[&str]) -> bool {
    let mut cmd = Command::new("systemctl");
    let cmd = cmd.arg("--user").args(args);
    let status = cmd.stdout(Stdio::null()).stderr(Stdio::null()).status();
    status.is_ok_and(|s| s.success())
}

/// False where there is no user session with systemd, as in some containers.
pub(crate) fn can_run() -> bool {
    let there = systemctl(&["show-environment"]);
    if !there {
        eprintln!("skipped: no systemd user session");
    }
    there
}

/// Keep each port until its daemon starts. Dropping the socket here lets the kernel give
/// several nodes the same port, even while preparing just one cluster.
pub(crate) fn reserve_port() -> TcpListener {
    TcpListener::bind("127.0.0.1:0").unwrap()
}

#[test]
fn the_ports_of_a_prepared_cluster_are_taken() {
    let plan = Plan {
        nodes: vec![1; 64],
        ..Plan::default()
    };
    let c = Cluster::prepared(plan, reserve_port());
    let conf = c.read("slurm.conf");
    let mut ports = std::collections::BTreeSet::new();
    for word in conf.split_whitespace() {
        let node = word.strip_prefix("Port=");
        if let Some(port) = node.or_else(|| word.strip_prefix("SlurmctldPort=")) {
            let port = port.parse::<u16>().unwrap();
            assert!(ports.insert(port), "port {port} was assigned twice");
            let error = TcpListener::bind(("127.0.0.1", port)).unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse);
        }
    }
    assert_eq!(ports.len(), c.nodes.len() + 1);
}

/// A daemon in a transient service. Everything in it is killed when this is dropped.
pub(crate) struct Service {
    unit: String,
}

impl Service {
    fn start(binary: &Path, args: &[String]) -> Self {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let n = COUNT.fetch_add(1, Ordering::Relaxed);
        let unit = format!("purr-test-{}-{n}", std::process::id());
        let mut cmd = Command::new("systemd-run");
        cmd.args(["--user", "--quiet", "--service-type=exec"]);
        cmd.arg(format!("--unit={unit}"));
        for property in [
            "Delegate=yes",
            "DelegateSubgroup=daemon",
            "KillMode=process",
            "Restart=always",
            "RestartSec=100ms",
            "StartLimitBurst=100",
            // In case nobody lives to stop it.
            "RuntimeMaxSec=600",
        ] {
            cmd.args(["-p", property]);
        }
        let status = cmd.arg("--").arg(binary).args(args).status().unwrap();
        assert!(status.success(), "systemd-run {args:?}");
        Self { unit }
    }

    /// Stops the daemon and starts what is now installed in its place.
    pub(crate) fn restart(&self) {
        assert!(systemctl(&["restart", &self.unit]));
    }

    /// Kills the daemon the hard way. systemd starts it again.
    pub(crate) fn crash(&self) {
        let kill = ["kill", "--signal=KILL", "--kill-whom=main", &self.unit];
        assert!(systemctl(&kill));
    }

    /// What the daemon has written.
    pub(crate) fn log(&self) -> String {
        let mut cmd = Command::new("journalctl");
        cmd.args(["--user", "--quiet", "--no-pager", "-o", "cat", "-u"]);
        let out = cmd.arg(&self.unit).output().unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        systemctl(&["kill", "--signal=KILL", "--kill-whom=all", &self.unit]);
        systemctl(&["stop", &self.unit]);
        systemctl(&["reset-failed", &self.unit]);
    }
}

/// What a command said.
#[derive(Debug)]
pub(crate) struct Said {
    /// Exit status; 128 and more for a signal.
    pub(crate) code: i32,
    pub(crate) out: String,
    pub(crate) err: String,
}

impl Said {
    /// The output of a command that must have worked.
    #[track_caller]
    pub(crate) fn ok(self) -> String {
        assert_eq!(self.code, 0, "{self:?}");
        self.out
    }

    /// The first line of the output of a command that must have worked.
    #[track_caller]
    pub(crate) fn line(self) -> String {
        self.ok().lines().next().unwrap_or_default().to_owned()
    }
}

/// What to build.
#[derive(Clone)]
pub(crate) struct Plan {
    pub(crate) name: String,
    /// CPUs of each node. A single node runs together with the controller.
    pub(crate) nodes: Vec<u32>,
    pub(crate) mem_mb: u32,
    /// More lines for slurm.conf.
    pub(crate) conf: String,
    /// More lines for purr.conf.
    pub(crate) own: String,
    pub(crate) binary: PathBuf,
}

impl Default for Plan {
    fn default() -> Self {
        Self {
            name: "alpha".into(),
            nodes: vec![4],
            mem_mb: 1000,
            conf: String::new(),
            own: String::new(),
            binary: BINARY.into(),
        }
    }
}

/// A running cluster.
pub(crate) struct Cluster {
    pub(crate) plan: Plan,
    /// The controller, or everything on a one-machine cluster.
    pub(crate) controller: Option<Service>,
    pub(crate) nodes: Vec<Option<Service>>,
    /// The directory whose sockets the commands use.
    pub(crate) from: PathBuf,
    pub(crate) config: PathBuf,
    dir: TempDir,
    controller_port: Option<TcpListener>,
    node_ports: Vec<Option<TcpListener>>,
}

impl Drop for Cluster {
    fn drop(&mut self) {
        self.controller = None;
        self.nodes.clear();
        // Jobs outlive their daemons in a scope of their own.
        for i in 0..self.plan.nodes.len() {
            let note = std::fs::read_to_string(self.path(&format!("spool-n{i}/purr/scope")));
            if let Some(scope) = note.unwrap_or_default().lines().next() {
                let _ = std::fs::write(Path::new(scope).join("cgroup.kill"), "1");
            }
        }
    }
}

impl Cluster {
    pub(crate) fn single() -> Self {
        Self::new(Plan::default())
    }

    pub(crate) fn new(plan: Plan) -> Self {
        let c = Self::prepared(plan, reserve_port());
        c.started()
    }

    /// Writes the files but starts nothing yet.
    pub(crate) fn prepared(plan: Plan, controller: TcpListener) -> Self {
        let port = controller.local_addr().unwrap().port();
        let dir = tempfile::Builder::new()
            .prefix("purr")
            .tempdir_in(std::env::temp_dir())
            .unwrap();
        let several = plan.nodes.len() > 1;
        let host = if several { "control" } else { "localhost" };
        let at = dir.path().display();
        let mut conf = format!(
            "ClusterName={}\nSlurmctldHost={host}(127.0.0.1)\nSlurmctldPort={port}\n\
             StateSaveLocation={at}/state\nSlurmdSpoolDir={at}/spool-%n\nReturnToService=1\n\
             SelectTypeParameters=CR_CPU_Memory\nDefMemPerCPU=50\nKillWait=1\n{}\n",
            plan.name, plan.conf
        );
        let mut node_ports = Vec::with_capacity(plan.nodes.len());
        for (i, cpus) in plan.nodes.iter().enumerate() {
            let listener = reserve_port();
            let (port, mem) = (listener.local_addr().unwrap().port(), plan.mem_mb);
            node_ports.push(Some(listener));
            let _ = writeln!(
                conf,
                "NodeName=n{i} NodeAddr=127.0.0.1 Port={port} CPUs={cpus} RealMemory={mem}"
            );
        }
        let _ = writeln!(
            conf,
            "PartitionName=main Nodes=ALL Default=YES MaxTime=INFINITE State=UP"
        );
        std::fs::write(dir.path().join("slurm.conf"), conf).unwrap();
        std::fs::write(
            dir.path().join("cgroup.conf"),
            "ConstrainRAMSpace=yes\nConstrainSwapSpace=yes\nAllowedSwapSpace=0\n",
        )
        .unwrap();
        let mut own = plan.own.clone();
        if several || !own.is_empty() {
            let key = dir.path().join("cluster.key");
            keygen(&key);
            let _ = writeln!(own, "KeyFile={}", key.display());
        }
        std::fs::write(dir.path().join("purr.conf"), own).unwrap();
        Self {
            controller_port: Some(controller),
            node_ports,
            controller: None,
            nodes: plan.nodes.iter().map(|_| None).collect(),
            from: dir.path().join("ctl"),
            config: dir.path().join("slurm.conf"),
            dir,
            plan,
        }
    }

    pub(crate) fn started(self) -> Self {
        let c = self.launched();
        c.wait("all nodes are there", |c| {
            let idle = c.run("sinfo", &["-h", "-N", "-p", "main", "-o", "%T"]).out;
            idle.lines().filter(|l| *l == "idle").count() == c.nodes.len()
        });
        c
    }

    /// Starts the daemons and does not wait for anything.
    pub(crate) fn launched(mut self) -> Self {
        commit_mode::configure(&self.path("purr.conf"));
        self.install_commands(&self.plan.binary);
        let several = self.nodes.len() > 1;
        self.controller_port = None;
        self.controller = Some(if several {
            self.daemon("ctld", "ctl", None)
        } else {
            self.node_ports.clear();
            self.daemon("daemon", "ctl", Some("n0"))
        });
        if several {
            for i in 0..self.nodes.len() {
                self.start_node(i);
            }
        }
        self
    }

    pub(crate) fn start_node(&mut self, i: usize) {
        let name = format!("n{i}");
        self.node_ports[i] = None;
        self.nodes[i] = Some(self.daemon("noded", &name, Some(&name)));
    }

    /// Installs the commands of a version of purr.
    pub(crate) fn install_commands(&self, binary: &Path) {
        let mut links = Command::new(binary);
        let linked = links.arg("links").arg(self.bin()).output().unwrap();
        assert!(linked.status.success(), "{linked:?}");
        let itself = self.bin().join("purr");
        let _ = std::fs::remove_file(&itself);
        std::os::unix::fs::symlink(binary, &itself).unwrap();
    }

    /// The binary that the daemon with this run directory runs is a link, so that another can
    /// be installed in its place.
    fn install_daemon(&self, run_dir: &str, binary: &Path) -> PathBuf {
        let link = self.path(&format!("program-{run_dir}"));
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(binary, &link).unwrap();
        link
    }

    /// Replaces the daemon of a host, the controller's or that of a node, by another version.
    pub(crate) fn upgrade(&self, node: Option<usize>, binary: &Path) {
        let (run_dir, service) = match node {
            Some(i) => (format!("n{i}"), &self.nodes[i]),
            None => ("ctl".into(), &self.controller),
        };
        self.install_daemon(&run_dir, binary);
        service.as_ref().unwrap().restart();
    }

    fn daemon(&self, role: &str, run_dir: &str, name: Option<&str>) -> Service {
        let mut args = vec![
            role.to_owned(),
            format!("--config={}", self.config.display()),
            format!("--run-dir={}", self.path(run_dir).display()),
        ];
        args.extend(name.map(|n| format!("--name={n}")));
        Service::start(&self.install_daemon(run_dir, &self.plan.binary), &args)
    }

    pub(crate) fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn bin(&self) -> PathBuf {
        self.path("bin")
    }

    /// Uses the commands as on the host of a node.
    pub(crate) fn on_node(&mut self, i: usize) {
        self.from = self.path(&format!("n{i}"));
    }

    /// Starts `purr login` with this file, as on a host that belongs to no cluster, and uses
    /// its sockets from then on.
    pub(crate) fn log_in(&mut self, config: &Path, run_dir: &Path) -> Service {
        let args = [
            "login".to_owned(),
            format!("--config={}", config.display()),
            format!("--run-dir={}", run_dir.display()),
        ];
        let login = Service::start(Path::new(BINARY), &args);
        run_dir.clone_into(&mut self.from);
        login
    }

    /// A command of this cluster, with nothing of the surrounding session in it.
    pub(crate) fn command(&self, name: &str, args: &[&str]) -> Command {
        let mut cmd = Command::new(self.bin().join(name));
        let foreign = |k: &str| {
            let ours = [
                "SLURM", "SBATCH", "SALLOC", "SRUN", "SQUEUE", "SINFO", "SACCT", "PURR",
            ];
            ours.iter().any(|p| k.starts_with(p))
        };
        for (key, _) in std::env::vars_os() {
            if foreign(&key.to_string_lossy()) {
                cmd.env_remove(&key);
            }
        }
        let path = std::env::var("PATH").unwrap_or_default();
        cmd.args(args)
            .current_dir(self.dir.path())
            .env("PURR_RUN_DIR", &self.from)
            .env("SLURM_CONF", &self.config)
            .env("XDG_STATE_HOME", self.path("home"))
            .env("PATH", format!("{}:{path}", self.bin().display()))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    /// Runs a command to its end.
    #[track_caller]
    pub(crate) fn run(&self, name: &str, args: &[&str]) -> Said {
        self.run_with(name, args, "")
    }

    /// Runs a command to its end with something on its standard input.
    #[track_caller]
    pub(crate) fn run_with(&self, name: &str, args: &[&str], input: &str) -> Said {
        self.finish(self.command(name, args), input)
    }

    /// Runs a command of this cluster that was prepared further, to its end.
    #[track_caller]
    pub(crate) fn finish(&self, mut command: Command, input: &str) -> Said {
        use std::os::unix::process::ExitStatusExt;
        let mut child = command.stdin(Stdio::piped()).spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let input = input.to_owned();
        let feed = std::thread::spawn(move || {
            // The command may end without reading everything.
            let _ = stdin.write_all(input.as_bytes());
        });
        let read = |mut from: Box<dyn Read + Send>| {
            std::thread::spawn(move || {
                let mut all = Vec::new();
                let _ = from.read_to_end(&mut all);
                String::from_utf8_lossy(&all).into_owned()
            })
        };
        let out = read(Box::new(child.stdout.take().unwrap()));
        let err = read(Box::new(child.stderr.take().unwrap()));
        let started = Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if started.elapsed() > 2 * PATIENCE {
                let _ = child.kill();
                let said = (out.join(), err.join());
                panic!("{command:?} does not end: {said:?}\n{}", self.logs());
            }
            std::thread::sleep(Duration::from_millis(2));
        };
        feed.join().unwrap();
        Said {
            code: status
                .code()
                .unwrap_or_else(|| 128 + status.signal().unwrap_or(0)),
            out: out.join().unwrap(),
            err: err.join().unwrap(),
        }
    }

    /// Submits a script and returns the job id.
    #[track_caller]
    pub(crate) fn sbatch(&self, options: &[&str], script: &str) -> u32 {
        let mut args = vec!["--parsable"];
        args.extend(options);
        let script = format!("#!/bin/bash\n{script}\n");
        let said = self.run_with("sbatch", &args, &script).line();
        said.parse().unwrap_or_else(|_| panic!("{said}"))
    }

    /// One field of a job from `sacct`.
    #[track_caller]
    pub(crate) fn sacct(&self, job: u32, field: &str) -> String {
        let job = job.to_string();
        let args = ["-X", "-n", "-P", "-j", &job, "-o", field];
        self.run("sacct", &args).line()
    }

    /// One field of a job from `scontrol show job`.
    #[track_caller]
    pub(crate) fn shown(&self, job: u32, field: &str) -> String {
        let job = job.to_string();
        let all = self.run("scontrol", &["show", "job", &job]).ok();
        let mut words = all.split_whitespace();
        let found = words.find_map(|w| w.strip_prefix(field)?.strip_prefix('='));
        found.unwrap_or_else(|| panic!("{field} in {all}")).into()
    }

    /// Sets the time limit of a job to a number of seconds. The commands only know minutes.
    #[track_caller]
    pub(crate) fn limit(&self, job: u32, secs: i64) {
        let mut conn = Conn::connect(&self.from.join("ctl.sock")).unwrap();
        conn.queue(&Hello {
            protocol: PROTOCOL,
            role: Role::Client,
        });
        let change = Request::Update {
            jobs: JobSel::job(JobId(job)),
            changes: vec![JobChange::Limit(Span::from_secs(secs))],
        };
        conn.send(&ClientMsg::Request(change)).unwrap();
        let reply: Option<ServerMsg> = conn.recv().unwrap();
        let done = matches!(&reply, Some(ServerMsg::Reply(Reply::Failed(f))) if f.is_empty());
        assert!(done, "{reply:?}");
    }

    /// Waits until a job is in one of these states.
    #[track_caller]
    pub(crate) fn wait_state(&self, job: u32, states: &[&str]) -> String {
        let mut last = String::new();
        self.wait(&format!("job {job} is {states:?}"), |c| {
            last = c.sacct(job, "State");
            states.iter().any(|s| last.starts_with(s))
        });
        last
    }

    /// Waits until something is true.
    #[track_caller]
    pub(crate) fn wait(&self, what: &str, mut is_so: impl FnMut(&Self) -> bool) {
        let started = Instant::now();
        while !is_so(self) {
            if started.elapsed() > PATIENCE {
                let queue = self.run("squeue", &["-a"]).out;
                panic!("still not so: {what}\n{queue}\n{}", self.logs());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// What a job has written to a file, as soon as it is there.
    #[track_caller]
    pub(crate) fn wait_file(&self, name: &str, text: &str) {
        self.wait(&format!("{name} contains {text:?}"), |c| {
            c.read(name).contains(text)
        });
    }

    pub(crate) fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.path(name)).unwrap_or_default()
    }

    /// The job writes its own PID in this cluster's temporary directory. A pidfd
    /// continues to refer to that process even if the kernel later reuses the PID.
    #[track_caller]
    pub(crate) fn process(&self, name: &str) -> JobProcess {
        let pid = || self.read(name).trim().parse().ok().and_then(Pid::from_raw);
        self.wait(&format!("PID in {name}"), |_| pid().is_some());
        let process = JobProcess(purr_sys::os::process_end(pid().unwrap()).unwrap());
        assert!(process.running(), "{name} already exited");
        process
    }

    fn logs(&self) -> String {
        let all = self.controller.iter().chain(self.nodes.iter().flatten());
        all.fold(String::new(), |mut text, s| {
            let _ = write!(text, "--- {}\n{}", s.unit, s.log());
            text
        })
    }
}

/// Writes a new key.
pub(crate) fn keygen(path: &Path) {
    let done = Command::new(BINARY).arg("keygen").arg(path).output();
    assert!(done.as_ref().unwrap().status.success(), "{done:?}");
}

pub(crate) struct JobProcess(OwnedFd);

impl JobProcess {
    pub(crate) fn running(&self) -> bool {
        let mut fds = [PollFd::new(&self.0, PollFlags::IN)];
        loop {
            match poll(&mut fds, Some(&Timespec::default())) {
                Err(rustix::io::Errno::INTR) => {}
                result => return result.unwrap() == 0,
            }
        }
    }
}

#[test]
fn repeated_starts_keep_fixture_settings_and_one_requested_mode() {
    use purr_core::cluster::CommitMode;

    let c = Cluster::prepared(Plan::default(), reserve_port());
    let path = c.path("purr.conf");
    for mode in [CommitMode::Disk, CommitMode::Crash, CommitMode::Fast] {
        std::fs::write(&path, "KeyFile=/example/key").unwrap();
        commit_mode::install(&path, mode);
        commit_mode::install(&path, mode);
        assert_eq!(
            c.read("purr.conf"),
            format!("KeyFile=/example/key\nCommitMode={}\n", mode.name())
        );
        let daemon = purr_conf::load(&c.config).unwrap().daemon;
        assert_eq!(daemon.key_file, Some(PathBuf::from("/example/key")));
        assert_eq!(daemon.commit_mode, mode);
    }
}

#[test]
fn a_sleeper_with_the_same_arguments_does_not_hide_an_exit() {
    let c = Cluster::prepared(Plan::default(), reserve_port());
    let spawn = || Command::new("sleep").arg("5").spawn().unwrap();
    let mut ours = spawn();
    let mut other = spawn();
    std::fs::write(c.path("child"), ours.id().to_string()).unwrap();
    let child = c.process("child");
    ours.kill().unwrap();
    ours.wait().unwrap();
    assert!(!child.running());
    assert!(other.try_wait().unwrap().is_none());
    other.kill().unwrap();
    other.wait().unwrap();
}
