//! A scripted controller, node daemons to talk to, jobs to give them and clients.

use std::collections::{BTreeMap, VecDeque};
use std::io::{self, Read};
use std::os::fd::BorrowedFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use purr_core::cluster::{DeviceConfig, NodeParams, SelectBy, Sharing};
use purr_core::ids::{JobId, NodeIdx, Run};
use purr_core::job::{Alloc, Exit, NodeAlloc, NodeEnd};
use purr_core::mpi::{Hub, Up};
use purr_core::msg::{CtlMsg, GpuReport, Launch, NodeHello, NodeMsg, Peer, Report, RunInfo};
use purr_core::spec::{Cred, JobKind, JobSpec, MemReq};
use purr_core::step::{FromStep, Knock, StepNode, StepRequest, StepSpec, ToStep};
use purr_core::time::{Span, Time};
use purr_net::{Conn, Hello, Role, paths};

/// A variable of the submitting environment, to see that it arrives.
pub const MARK: &str = "from-submit";
/// How long anything may take before a test gives up.
pub const PATIENCE: Duration = Duration::from_secs(20);

/// Polls until `done` says so.
pub fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < PATIENCE, "waited in vain for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

pub fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// Waits for a file to hold a whole line and returns it.
pub fn line_of(path: &Path) -> String {
    let mut text = String::new();
    wait_until(&format!("a line in {}", path.display()), || {
        text = std::fs::read_to_string(path).unwrap_or_default();
        text.contains('\n')
    });
    text.lines().next().unwrap_or_default().to_owned()
}

/// The state of a process and its parent.
pub fn stat(pid: u32) -> Option<(char, u32)> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let mut words = text.rsplit_once(')')?.1.split_whitespace();
    let state = words.next()?.chars().next()?;
    Some((state, words.next()?.parse().ok()?))
}

/// What a process has computed so far, in hundredths of a second.
pub fn cpu_time(pid: u32) -> u64 {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let words: Vec<&str> = text
        .rsplit_once(')')
        .unwrap()
        .1
        .split_whitespace()
        .collect();
    let ticks = |at: usize| words[at].parse::<u64>().unwrap();
    ticks(11) + ticks(12)
}

/// True if the process exists and is not a zombie.
pub fn alive(pid: u32) -> bool {
    stat(pid).is_some_and(|(state, _)| state != 'Z' && state != 'X')
}

pub fn descendants(root: u32) -> Vec<u32> {
    let all: Vec<(u32, u32)> = std::fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse().ok())
        .filter_map(|pid| Some((pid, stat(pid)?.1)))
        .collect();
    let mut found = vec![root];
    let mut at = 0;
    while at < found.len() {
        let parent = found[at];
        found.extend(all.iter().filter(|(_, p)| *p == parent).map(|(c, _)| *c));
        at += 1;
    }
    found.split_off(1)
}

pub fn now() -> Time {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    Time(since.as_millis() as i64)
}

pub fn own_cred() -> Cred {
    Cred {
        uid: rustix::process::geteuid().as_raw(),
        gid: rustix::process::getegid().as_raw(),
        groups: rustix::process::getgroups()
            .unwrap()
            .into_iter()
            .map(rustix::process::Gid::as_raw)
            .collect(),
    }
}

/// How a node daemon is started.
#[derive(Clone)]
pub struct Setup {
    pub params: NodeParams,
    /// Give it a cgroup of its own with these controllers, through the user's systemd.
    pub scope: bool,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            // The node waits at least five seconds whatever this says.
            params: NodeParams {
                kill_wait: Span::from_secs(1),
                ..NodeParams::default()
            },
            scope: false,
        }
    }
}

/// A directory for one test, with the controller's socket in it.
pub struct Ctl {
    pub dir: tempfile::TempDir,
    listener: Arc<UnixListener>,
}

impl Ctl {
    pub fn new() -> Self {
        Self::in_dir(&std::env::temp_dir())
    }

    /// Private /tmp tests keep the controller, spool, and working directory
    /// outside the job's temporary mounts.
    pub fn in_dir(parent: &Path) -> Self {
        // Short: a client of `node.sock` has to fit its path into 107 bytes.
        let dir = tempfile::Builder::new()
            .prefix("purr")
            .tempdir_in(parent)
            .unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let listener = UnixListener::bind(dir.path().join("ctl.sock")).unwrap();
        listener.set_nonblocking(true).unwrap();
        Self {
            dir,
            listener: Arc::new(listener),
        }
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// A node whose daemon something else runs, once that has registered.
    pub fn adopt(&self, name: &str, params: &NodeParams) -> Node {
        let (conn, hello) = register(&self.listener, params, None);
        Node {
            name: name.to_owned(),
            dir: self.path(name),
            conn,
            hello,
            setup: Setup::default(),
            ctl: self.path("ctl.sock"),
            listener: Arc::clone(&self.listener),
            daemon: None,
            pending: VecDeque::new(),
            gpus: None,
        }
    }

    pub fn node(&self, name: &str) -> Node {
        self.start(name, Setup::default())
    }

    pub fn start(&self, name: &str, setup: Setup) -> Node {
        let dir = self.path(name);
        std::fs::create_dir_all(dir.join("work")).unwrap();
        let ctl = self.path("ctl.sock");
        let mut process = spawn_daemon(name, &dir, &ctl, &setup);
        let (conn, hello) = register(&self.listener, &setup.params, Some(&mut process));
        Node {
            name: name.to_owned(),
            dir,
            conn,
            hello,
            setup,
            ctl,
            listener: Arc::clone(&self.listener),
            daemon: Some(process),
            pending: VecDeque::new(),
            gpus: None,
        }
    }
}

/// Starts a daemon that reports to the controller at `ctl`.
pub fn spawn_daemon(name: &str, dir: &Path, ctl: &Path, setup: &Setup) -> Child {
    let exe = std::env::current_exe().unwrap();
    let mut command = if setup.scope {
        let mut c = Command::new("systemd-run");
        c.args(["--user", "--scope", "--quiet", "--collect"])
            .args(["-p", "Delegate=yes", "-p", "MemoryMax=2G"])
            // Or a job that runs out of memory would end the daemon's scope with it.
            .args(["-p", "OOMPolicy=continue", "--"])
            .arg(&exe);
        c
    } else {
        Command::new(&exe)
    };
    command
        .args(["noded", name])
        .arg(ctl)
        .arg(dir.join("run"))
        .arg(dir.join("spool"))
        .arg("stop");
    if crate::gpu_mode::emulated()
        && setup
            .params
            .gpu_pools
            .values()
            .any(|p| matches!(p.backend, purr_core::gpu_mode::Backend::Mig))
    {
        command.env("PURR_EMULATE_MIG", "1");
    }
    for (name, _) in std::env::vars_os() {
        let text = name.to_string_lossy();
        if text.starts_with("SLURM_") || text == paths::RUN_DIR_VAR {
            command.env_remove(&name);
        }
    }
    command.stdin(Stdio::piped()).spawn().unwrap()
}

/// Takes the registration of a daemon and welcomes it.
pub fn register(
    listener: &UnixListener,
    params: &NodeParams,
    daemon: Option<&mut Child>,
) -> (Conn, NodeHello) {
    let mut conn = accept(listener, daemon);
    let hello: Hello = conn.recv().unwrap().unwrap();
    assert_eq!(hello.role, Role::Node);
    let node: NodeHello = conn.recv().unwrap().unwrap();
    conn.send(&CtlMsg::Welcome {
        node: NodeIdx(0),
        cluster: "test".into(),
        params: Box::new(params.clone()),
    })
    .unwrap();
    (conn, node)
}

/// Waits for a daemon to connect; `daemon` must not die meanwhile.
pub fn accept(listener: &UnixListener, mut daemon: Option<&mut Child>) -> Conn {
    let start = Instant::now();
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(PATIENCE)).unwrap();
                return Conn::new(stream);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                assert!(start.elapsed() < PATIENCE, "no daemon came");
                if let Some(daemon) = daemon.as_deref_mut() {
                    assert!(daemon.try_wait().unwrap().is_none(), "the daemon died");
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(e) => panic!("{e}"),
        }
    }
}

/// A node daemon and the controller's connection to it.
pub struct Node {
    pub name: String,
    pub dir: PathBuf,
    pub conn: Conn,
    pub hello: NodeHello,
    pub setup: Setup,
    ctl: PathBuf,
    pub listener: Arc<UnixListener>,
    pub daemon: Option<Child>,
    pending: VecDeque<NodeMsg>,
    /// The latest report of the GPUs.
    pub gpus: Option<GpuReport>,
}

impl Node {
    pub fn send(&mut self, message: &CtlMsg) {
        self.conn.send(message).unwrap();
    }

    pub fn run_dir(&self) -> PathBuf {
        self.dir.join("run")
    }

    pub fn spool(&self, run: Run) -> PathBuf {
        self.dir
            .join("spool")
            .join(format!("job{}.{}", run.job, run.attempt))
    }

    /// The next message that is not about the node's load or its GPUs.
    pub fn next(&mut self) -> NodeMsg {
        if let Some(m) = self.pending.pop_front() {
            return m;
        }
        loop {
            match self.conn.recv::<NodeMsg>() {
                Ok(Some(NodeMsg::Vitals { .. })) => {}
                Ok(Some(NodeMsg::Gpus(report))) => self.gpus = Some(*report),
                Ok(Some(m)) => return m,
                other => panic!("the daemon of {} said nothing: {other:?}", self.name),
            }
        }
    }

    /// Reads until a report of the GPUs satisfies `wanted`.
    pub fn gpu_report(&mut self, wanted: impl Fn(&GpuReport) -> bool) -> GpuReport {
        let start = Instant::now();
        loop {
            match self.conn.recv::<NodeMsg>() {
                Ok(Some(NodeMsg::Gpus(report))) if wanted(&report) => return *report,
                Ok(Some(NodeMsg::Vitals { .. } | NodeMsg::Gpus(_))) => {}
                Ok(Some(m)) => self.pending.push_back(m),
                other => panic!("the daemon of {} said nothing: {other:?}", self.name),
            }
            // What else came says why, when a job ended early for instance.
            assert!(
                start.elapsed() < PATIENCE * 2,
                "no such report; meanwhile: {:?}",
                self.pending
            );
        }
    }

    /// Waits for the report of a run without confirming it.
    pub fn report_unconfirmed(&mut self, run: Run) -> Report {
        let mut others = Vec::new();
        let report = loop {
            match self.next() {
                NodeMsg::Report(r) if r.run == run => break *r,
                other => others.push(other),
            }
        };
        self.pending.extend(others);
        report
    }

    pub fn report(&mut self, run: Run) -> Report {
        let report = self.report_unconfirmed(run);
        self.send(&CtlMsg::Confirm(run));
        report
    }

    /// True if nothing about a run arrives for a while.
    pub fn quiet(&mut self, how_long: Duration) -> bool {
        self.conn.stream().set_read_timeout(Some(how_long)).unwrap();
        let quiet = loop {
            match self.conn.recv::<NodeMsg>() {
                Ok(Some(NodeMsg::Vitals { .. } | NodeMsg::Gpus(_))) => {}
                Ok(Some(m)) => {
                    self.pending.push_back(m);
                    break false;
                }
                Ok(None) => break false,
                Err(_) => break true,
            }
        };
        self.conn.stream().set_read_timeout(Some(PATIENCE)).unwrap();
        quiet
    }

    /// The pid of the shepherd of a run.
    pub fn shepherd(&self, run: Run) -> u32 {
        let file = self.spool(run).join("shepherd");
        wait_until("the shepherd file", || file.exists());
        let text = read(&file);
        let line = text.lines().find_map(|l| l.strip_prefix("pid "));
        line.unwrap().parse().unwrap()
    }

    pub fn stop_daemon(&mut self, kill: bool) {
        let Some(mut daemon) = self.daemon.take() else {
            return;
        };
        if kill {
            daemon.kill().unwrap();
        }
        drop(daemon.stdin.take());
        wait_until("the daemon to stop", || {
            daemon.try_wait().unwrap().is_some()
        });
    }

    /// Starts a daemon over the same spool and takes its registration.
    pub fn start_daemon(&mut self) -> NodeHello {
        let mut daemon = spawn_daemon(&self.name, &self.dir, &self.ctl, &self.setup);
        let (conn, hello) = register(&self.listener, &self.setup.params, Some(&mut daemon));
        self.conn = conn;
        self.daemon = Some(daemon);
        self.pending.clear();
        self.gpus = None;
        hello
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        // Nothing a failed test started may stay behind.
        for entry in std::fs::read_dir(self.dir.join("spool"))
            .into_iter()
            .flatten()
            .flatten()
        {
            if std::thread::panicking()
                && let Ok(log) = std::fs::read_to_string(entry.path().join("shepherd.log"))
                && !log.is_empty()
            {
                eprintln!("{}: {log}", entry.path().display());
            }
            let Ok(text) = std::fs::read_to_string(entry.path().join("shepherd")) else {
                continue;
            };
            let value = |key: &str| text.lines().find_map(|l| l.strip_prefix(key));
            if entry.path().join("report").exists() {
                continue;
            }
            if let Some(group) = value("group ").filter(|g| !g.is_empty()) {
                let _ = std::fs::write(Path::new(group).join("cgroup.kill"), "1");
            }
            if let Some(pid) = value("pid ").and_then(|p| p.parse::<u32>().ok())
                && alive(pid)
            {
                for p in descendants(pid).into_iter().chain([pid]) {
                    let _ = purr_sys::process::kill(p as i32, libc::SIGKILL);
                }
            }
        }
        self.stop_daemon(false);
    }
}

// --- jobs ------------------------------------------------------------------------------

static NEXT_JOB: AtomicU32 = AtomicU32::new(0);

/// A job id no other test running now uses.
pub fn job_id() -> u32 {
    let base = (std::process::id() % 20_000) * 1000;
    base + NEXT_JOB.fetch_add(1, Ordering::Relaxed) + 1
}

/// A job of the current user on one core of a node, working in the node's `work` directory.
pub struct Job {
    pub info: RunInfo,
    pub script: Option<String>,
    pub env: Vec<u8>,
}

/// The CPUs of one core of a node.
pub fn core_cpus(node: &Node) -> u32 {
    u32::from(node.hello.hardware.threads_per_core.max(1))
}

pub fn peer(node: &Node, index: u32) -> Peer {
    Peer {
        node: NodeIdx(index),
        name: node.name.clone(),
        addr: "127.0.0.1".into(),
        port: 0,
        devices: Vec::new(),
        network: Default::default(),
    }
}

pub fn share(node: &Node, index: u32) -> NodeAlloc {
    NodeAlloc {
        application: None,
        node: NodeIdx(index),
        cores: [0].into_iter().collect(),
        cpus: core_cpus(node),
        mem_mb: 200,
        tasks: 1,
        devices: Vec::new(),
        counts: Vec::new(),
    }
}

impl Job {
    pub fn new(node: &Node, kind: JobKind) -> Self {
        let id = job_id();
        let spec = JobSpec {
            kind,
            name: "t".into(),
            cred: own_cred(),
            cwd: node.dir.join("work").to_str().unwrap().to_owned(),
            umask: 0o022,
            submit_host: "login".into(),
            ..JobSpec::default()
        };
        let info = RunInfo {
            run: Run {
                job: JobId(id),
                attempt: 0,
            },
            cluster: "test".into(),
            partition: "main".into(),
            array: None,
            spec: Arc::new(spec),
            alloc: Arc::new(Alloc {
                nodes: vec![share(node, 0)],
                ..Alloc::default()
            }),
            peers: vec![peer(node, 0)],
            gres_names: Vec::new(),
            select: SelectBy::Core,
            started: now(),
            limit: Span::from_mins(5),
            mem: Some(MemReq::PerNode(200)),
            sharing: Sharing::default(),
            resume_from: None,
        };
        let env = format!("PATH=/usr/local/bin:/usr/bin:/bin\0MARK={MARK}\0").into_bytes();
        Self {
            info,
            script: None,
            env,
        }
    }

    pub fn batch(node: &Node, script: &str) -> Self {
        let mut job = Self::new(node, JobKind::Batch);
        job.script = Some(script.to_owned());
        job
    }

    /// An `srun` job that runs a shell command.
    pub fn srun(node: &Node, command: &str) -> Self {
        let mut job = Self::new(node, JobKind::Run);
        job.spec().argv = sh(command);
        job
    }

    pub fn spec(&mut self) -> &mut JobSpec {
        Arc::make_mut(&mut self.info.spec)
    }

    pub fn alloc(&mut self) -> &mut Vec<NodeAlloc> {
        &mut Arc::make_mut(&mut self.info.alloc).nodes
    }

    pub fn run(&self) -> Run {
        self.info.run
    }

    pub fn work(&self) -> PathBuf {
        PathBuf::from(&self.info.spec.cwd)
    }

    /// Where a batch script's output goes by default.
    pub fn out(&self) -> PathBuf {
        self.work().join(format!("slurm-{}.out", self.info.run.job))
    }

    pub fn launch_message(&self, rank: u32) -> CtlMsg {
        CtlMsg::Launch(Box::new(Launch {
            info: Arc::new(self.info.clone()),
            rank,
            script: self.script.as_ref().map(|s| s.as_bytes().to_vec()),
            env: self.env.clone(),
        }))
    }

    pub fn launch(&self, node: &mut Node) -> Run {
        node.send(&self.launch_message(0));
        self.run()
    }
}

/// A shell command as an argument vector.
pub fn sh(command: &str) -> Vec<String> {
    vec!["/bin/sh".into(), "-c".into(), command.into()]
}

/// The path of this test binary, for jobs that run its helpers.
pub fn me() -> String {
    std::env::current_exe()
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned()
}

// --- clients ------------------------------------------------------------------------------

/// A step of a shell command.
pub fn step(command: &str, cwd: &Path) -> StepSpec {
    StepSpec {
        argv: sh(command),
        cwd: cwd.to_str().unwrap().to_owned(),
        env: b"PATH=/usr/local/bin:/usr/bin:/bin\0".to_vec(),
        umask: 0o022,
        ..StepSpec::default()
    }
}

pub fn request(job: &Job, spec: StepSpec) -> Knock {
    Knock::Step(Box::new(StepRequest {
        job: job.run().job,
        spec,
        immediate: false,
    }))
}

/// What came back from a step.
#[derive(Debug, Default)]
pub struct Outcome {
    /// Output by (standard error, task).
    pub output: BTreeMap<(bool, u32), Vec<u8>>,
    pub exits: BTreeMap<u32, Exit>,
    pub ended: Option<(Exit, NodeEnd)>,
    pub refused: Option<String>,
    pub granted: Option<(u32, Vec<StepNode>)>,
    pub waited: bool,
    /// What the PMI server of the step said.
    pub mpi: Vec<Up>,
    /// The last word of how much input the tasks have taken.
    pub took: Option<u64>,
}

impl Outcome {
    pub fn text(&self, err: bool) -> String {
        let parts = self.output.iter().filter(|((e, _), _)| *e == err);
        String::from_utf8_lossy(&parts.flat_map(|(_, d)| d.clone()).collect::<Vec<_>>())
            .into_owned()
    }
}

pub struct Client {
    pub conn: Conn,
    pub outcome: Outcome,
    /// As `srun` keeps one for a step.
    hub: Hub,
}

impl Client {
    pub fn connect(node: &Node) -> Self {
        let conn = Conn::connect(&paths::node(&node.run_dir())).unwrap();
        conn.stream().set_read_timeout(Some(PATIENCE)).unwrap();
        Self {
            conn,
            outcome: Outcome::default(),
            hub: Hub::default(),
        }
    }

    pub fn knock(node: &Node, knock: &Knock, fds: &[BorrowedFd<'_>]) -> Self {
        let mut client = Self::connect(node);
        client.conn.send_with(knock, fds).unwrap();
        client
    }

    pub fn send(&mut self, message: &ToStep) {
        self.conn.send(message).unwrap();
    }

    /// Takes one message into the outcome. None at the end of the stream.
    pub fn next(&mut self) -> Option<FromStep> {
        let message = self.conn.recv::<FromStep>().unwrap()?;
        match &message {
            FromStep::Waiting => self.outcome.waited = true,
            FromStep::Granted { step, layout, .. } => {
                self.outcome.granted = Some((*step, layout.clone()));
            }
            FromStep::Output { err, task, data } => {
                let parts = self.outcome.output.entry((*err, *task)).or_default();
                parts.extend_from_slice(data);
            }
            FromStep::TaskExit { task, exit } => {
                self.outcome.exits.insert(*task, *exit);
            }
            FromStep::Ended { exit, end, .. } => self.outcome.ended = Some((*exit, *end)),
            FromStep::Refused(why) => self.outcome.refused = Some(why.clone()),
            FromStep::Took(taken) => self.outcome.took = Some(*taken),
            FromStep::Mpi(up) => {
                self.outcome.mpi.push(up.clone());
                for (_, down) in self.hub.hear(0, up.clone()) {
                    self.send(&ToStep::Mpi(down));
                }
            }
            FromStep::Started
            | FromStep::Ready(..)
            | FromStep::Notified(_)
            | FromStep::Residents(_)
            | FromStep::Holder(_)
            | FromStep::Adopted
            | FromStep::Usage(_)
            | FromStep::StepUsage(_)
            | FromStep::MeasuredSteps(_)
            | FromStep::RankSlots(_)
            | FromStep::DebugPin(..)
            | FromStep::Watching(_)
            | FromStep::Skipped(_)
            | FromStep::X11Open { .. }
            | FromStep::X11Data { .. }
            | FromStep::X11Close { .. } => {}
        }
        Some(message)
    }

    /// Reads until the step says it is over.
    pub fn finish(mut self) -> Outcome {
        while self.outcome.ended.is_none() && self.outcome.refused.is_none() {
            assert!(self.next().is_some(), "closed early: {:?}", self.outcome);
        }
        self.outcome
    }

    pub fn wait_for(&mut self, what: impl Fn(&FromStep) -> bool) -> FromStep {
        loop {
            let message = self
                .next()
                .unwrap_or_else(|| panic!("closed: {:?}", self.outcome));
            if what(&message) {
                return message;
            }
            assert!(
                self.outcome.ended.is_none() && self.outcome.refused.is_none(),
                "over: {:?}",
                self.outcome
            );
        }
    }
}

/// Pipes for a client's standard streams, the writing ends of output to be drained.
pub struct Streams {
    pub stdin: std::io::PipeWriter,
    pub stdout: std::io::PipeReader,
    pub stderr: std::io::PipeReader,
}

impl Streams {
    /// Connects with a knock that passes pipes as the client's standard streams.
    pub fn attach(node: &Node, knock: &Knock) -> (Client, Self) {
        use std::os::fd::AsFd;
        let (in_read, stdin) = std::io::pipe().unwrap();
        let (stdout, out_write) = std::io::pipe().unwrap();
        let (stderr, err_write) = std::io::pipe().unwrap();
        let fds = [in_read.as_fd(), out_write.as_fd(), err_write.as_fd()];
        let client = Client::knock(node, knock, &fds);
        (
            client,
            Self {
                stdin,
                stdout,
                stderr,
            },
        )
    }
}

pub fn read_all(mut from: impl Read) -> String {
    let mut text = String::new();
    from.read_to_string(&mut text).unwrap();
    text
}

/// A device for tests that have no GPU: any file that exists can stand for one.
pub fn fake_gpu(units: u32) -> DeviceConfig {
    DeviceConfig {
        kind: "gpu".into(),
        model: None,
        file: Some("/dev/null".into()),
        units,
        shared_as: None,
    }
}
