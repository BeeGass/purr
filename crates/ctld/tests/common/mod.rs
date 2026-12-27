//! A controller on a thread of its own, and hand-driven clients and nodes.

// Helpers of tests fail their test by panicking, as the tests themselves may, and not every
// test binary uses all of them.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, dead_code)]

use std::io::{self, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use purr_core::cluster::{ClusterConfig, NodeConfig, PartitionConfig};
use purr_core::ids::{JobId, Run};
use purr_core::job::{Exit, Job};
use purr_core::msg::{
    CtlMsg, Enforcement, ErrorCode, Hardware, Launch, NodeHello, NodeMsg, PROTOCOL, Reply, Report,
    Request,
};
use purr_core::spec::{Cred, JobKind, JobSpec, MemReq, Resources};
use purr_core::time::Time;
use purr_core::view::{Answer, HistoryFilter, JobFilter, Query};
use purr_ctld::{Options, Settings};
use purr_net::poll::Waker;
use purr_net::tunnel::{Key, Tunnel};
use purr_net::{ClientMsg, Conn, Hello, Role, ServerMsg, paths};

/// How long anything may take before a test gives up.
pub(crate) const PATIENCE: Duration = Duration::from_secs(10);

pub(crate) struct Cluster {
    pub(crate) dir: tempfile::TempDir,
    pub(crate) settings: Arc<Mutex<Settings>>,
    stop: Waker,
    thread: Option<JoinHandle<io::Result<()>>>,
    /// The controller's way to other hosts, if it has a cluster key.
    pub(crate) tunnel: Option<Arc<Tunnel>>,
}

/// One node of 4 cores with 2 threads and 8000 MB, in the partition `main`.
pub(crate) fn small_cluster() -> ClusterConfig {
    ClusterConfig {
        name: "test".into(),
        nodes: vec![NodeConfig::simple("n1", 4, 2, 8000)],
        partitions: vec![PartitionConfig::simple("main", vec!["n1".into()])],
        ..ClusterConfig::default()
    }
}

impl Cluster {
    pub(crate) fn start() -> Self {
        Self::with(|_| {})
    }

    pub(crate) fn with(change: impl FnOnce(&mut Settings)) -> Self {
        Self::new(None, change)
    }

    pub(crate) fn new(key: Option<Key>, change: impl FnOnce(&mut Settings)) -> Self {
        let mut settings = Settings {
            cluster: small_cluster(),
            ..Settings::default()
        };
        change(&mut settings);
        let mut cluster = Self {
            dir: tempfile::tempdir().unwrap(),
            settings: Arc::new(Mutex::new(settings)),
            stop: Waker::new().unwrap(),
            thread: None,
            tunnel: key
                .map(|key| Arc::new(Tunnel::start(key, |line| eprintln!("{line}")).unwrap())),
        };
        cluster.run();
        cluster
    }

    pub(crate) fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    pub(crate) fn run_dir(&self) -> PathBuf {
        self.path("run")
    }

    fn run(&mut self) {
        until("the state is free", || {
            self.start_controller().then_some(())
        });
    }

    /// Starts the controller and waits until it listens. False if the lock on the state is
    /// still held: by a process that another test has forked and that has not become its
    /// program yet. A real restart begins after the old process has exited.
    fn start_controller(&mut self) -> bool {
        let settings = Arc::clone(&self.settings);
        let load = move || Ok(settings.lock().unwrap().clone());
        let options = Options {
            node: None,
            run_dir: self.run_dir(),
            state_dir: self.path("state"),
            commands: self.path("commands"),
            tunnel: self.tunnel.clone(),
            port: None,
        };
        self.stop = Waker::new().unwrap();
        let stop = self.stop.clone();
        self.thread = Some(std::thread::spawn(move || {
            purr_ctld::run(load, options, stop, None)
        }));
        let socket = paths::controller(&self.run_dir());
        until("the controller listens", || {
            if self.thread.as_ref().is_some_and(JoinHandle::is_finished) {
                let ended = self.thread.take().map(JoinHandle::join);
                let held = matches!(&ended, Some(Ok(Err(e))) if e.to_string().contains("in use"));
                assert!(held, "the controller stopped: {ended:?}");
                return Some(false);
            }
            answers(&socket).then_some(true)
        })
    }

    /// Asks the controller to stop and waits for it.
    pub(crate) fn stop(&mut self) {
        if let Some(thread) = self.thread.take() {
            self.stop.wake();
            thread.join().unwrap().unwrap();
        }
    }

    pub(crate) fn restart(&mut self) {
        self.stop();
        self.run();
    }

    /// True once the controller thread has ended.
    pub(crate) fn stopped(&self) -> bool {
        self.thread.as_ref().is_none_or(JoinHandle::is_finished)
    }

    pub(crate) fn client(&self) -> Client {
        Client::connect(&self.run_dir())
    }

    pub(crate) fn node(&self) -> Node {
        Node::register(&self.run_dir(), Vec::new(), Vec::new())
    }
}

impl Drop for Cluster {
    fn drop(&mut self) {
        // Also when a test fails: the thread must not outlive its directory.
        if let Some(thread) = self.thread.take() {
            self.stop.wake();
            let ended = thread.join();
            if !std::thread::panicking() {
                ended.unwrap().unwrap();
            }
        }
    }
}

/// Whether a controller answers there. A connection alone may still be taken by the socket of
/// the one before, which a process that another test has just forked keeps open until it has
/// become its program; it is reset then, without ever having been read.
fn answers(socket: &Path) -> bool {
    let Ok(mut conn) = Conn::connect(socket) else {
        return false;
    };
    let short = Some(Duration::from_secs(1));
    if conn.stream().set_read_timeout(short).is_err() {
        return false;
    }
    conn.queue(&Hello {
        protocol: PROTOCOL,
        role: Role::Client,
    });
    conn.send(&ClientMsg::Query(Query::Ping)).is_ok()
        && matches!(conn.recv::<ServerMsg>(), Ok(Some(_)))
}

/// A connection that the tunnel would have opened for this user, which has said its hello.
pub(crate) fn vouched(cluster: &Cluster, role: Role, uid: u32, guest: bool) -> UnixStream {
    let mut stream = UnixStream::connect(paths::controller(&cluster.run_dir())).unwrap();
    stream.set_read_timeout(Some(PATIENCE)).unwrap();
    let mut bytes = Vec::new();
    let cred = Cred {
        uid,
        gid: uid,
        groups: Vec::new(),
    };
    purr_net::encode(&(cred, guest), &mut bytes);
    bytes[3] |= 0x80;
    purr_net::encode(
        &Hello {
            protocol: PROTOCOL,
            role,
        },
        &mut bytes,
    );
    stream.write_all(&bytes).unwrap();
    stream
}

/// A question for the records of every finished job.
pub(crate) fn all_history() -> HistoryFilter {
    HistoryFilter::default()
}

/// Why a request was refused.
pub(crate) fn refusal(answer: ServerMsg) -> ErrorCode {
    match answer {
        ServerMsg::Reply(Reply::Refused(e)) => e.code,
        other => panic!("not refused: {other:?}"),
    }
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
        std::thread::sleep(Duration::from_millis(5));
    }
}

pub(crate) fn open(run_dir: &Path, role: Role) -> Conn {
    let mut conn = Conn::connect(&paths::controller(run_dir)).unwrap();
    conn.stream().set_read_timeout(Some(PATIENCE)).unwrap();
    conn.queue(&Hello {
        protocol: PROTOCOL,
        role,
    });
    conn
}

pub(crate) struct Client {
    pub(crate) conn: Conn,
}

/// A batch job asking for one CPU and a little memory.
pub(crate) fn batch(name: &str) -> JobSpec {
    JobSpec {
        kind: JobKind::Batch,
        name: name.into(),
        cwd: "/tmp".into(),
        res: Resources {
            mem: Some(MemReq::PerNode(10)),
            ..Resources::default()
        },
        ..JobSpec::default()
    }
}

impl Client {
    pub(crate) fn connect(run_dir: &Path) -> Self {
        Self {
            conn: open(run_dir, Role::Client),
        }
    }

    pub(crate) fn send(&mut self, message: &ClientMsg) {
        self.conn.send(message).unwrap();
    }

    pub(crate) fn recv(&mut self) -> ServerMsg {
        self.conn.recv().unwrap().expect("the controller closed")
    }

    pub(crate) fn reply(&mut self) -> Reply {
        match self.recv() {
            ServerMsg::Reply(reply) => reply,
            other => panic!("expected a reply, got {other:?}"),
        }
    }

    pub(crate) fn request(&mut self, request: Request) -> Reply {
        self.send(&ClientMsg::Request(request));
        self.reply()
    }

    pub(crate) fn query(&mut self, query: Query) -> Answer {
        self.send(&ClientMsg::Query(query));
        match self.recv() {
            ServerMsg::Answer(answer) => answer,
            other => panic!("expected an answer, got {other:?}"),
        }
    }

    pub(crate) fn submit(&mut self, spec: JobSpec) -> Reply {
        let script = (spec.kind == JobKind::Batch).then(|| b"#!/bin/sh\ntrue\n".to_vec());
        self.send(&ClientMsg::Submit {
            spec: Box::new(spec),
            script,
            env: b"A=1\0".to_vec(),
            test: false,
            strict: false,
        });
        self.reply()
    }

    /// Submits and returns the id.
    pub(crate) fn queue_job(&mut self, spec: JobSpec) -> JobId {
        match self.submit(spec) {
            Reply::Submitted { job, .. } => job,
            other => panic!("not submitted: {other:?}"),
        }
    }

    /// The jobs in memory with this id.
    pub(crate) fn jobs(&mut self, id: JobId) -> Vec<Arc<Job>> {
        let filter = JobFilter {
            jobs: vec![purr_core::msg::JobSel::job(id)],
            ..JobFilter::default()
        };
        match self.query(Query::Jobs(filter)) {
            Answer::Jobs(view) => view.jobs,
            other => panic!("expected jobs, got {other:?}"),
        }
    }

    pub(crate) fn job(&mut self, id: JobId) -> Arc<Job> {
        self.jobs(id).pop().expect("the job is not there")
    }

    pub(crate) fn history(&mut self, filter: HistoryFilter) -> Vec<Arc<Job>> {
        match self.query(Query::History(filter)) {
            Answer::History(view) => view.jobs,
            other => panic!("expected history, got {other:?}"),
        }
    }

    pub(crate) fn ping(&mut self) {
        assert!(matches!(self.query(Query::Ping), Answer::Pong { .. }));
    }
}

pub(crate) struct Node {
    pub(crate) conn: Conn,
}

pub(crate) fn hardware() -> Hardware {
    Hardware {
        sockets: 1,
        cores_per_socket: 4,
        threads_per_core: 2,
        mem_mb: 8000,
        booted: Time::from_secs(1),
        enforcement: Enforcement::default(),
        ..Hardware::default()
    }
}

impl Node {
    /// Registers `n1`, saying what it runs and which reports are not confirmed.
    pub(crate) fn register(run_dir: &Path, running: Vec<Run>, finished: Vec<Report>) -> Self {
        Self::register_as(run_dir, hardware(), running, finished)
    }

    pub(crate) fn register_as(
        run_dir: &Path,
        hardware: Hardware,
        running: Vec<Run>,
        finished: Vec<Report>,
    ) -> Self {
        let mut conn = open(run_dir, Role::Node);
        conn.send(&NodeHello {
            name: "n1".into(),
            version: "test".into(),
            epoch: [7; 16],
            hardware,
            running,
            finished,
        })
        .unwrap();
        let mut node = Self { conn };
        match node.recv() {
            CtlMsg::Welcome { .. } => node,
            other => panic!("not welcomed: {other:?}"),
        }
    }

    pub(crate) fn recv(&mut self) -> CtlMsg {
        self.conn.recv().unwrap().expect("the controller closed")
    }

    /// The next order to launch, skipping confirmations.
    pub(crate) fn launch(&mut self) -> Launch {
        loop {
            match self.recv() {
                CtlMsg::Launch(launch) => return *launch,
                CtlMsg::Confirm(_) => {}
                other => panic!("expected a launch, got {other:?}"),
            }
        }
    }

    /// True if nothing that starts or ends a run arrives for a while.
    pub(crate) fn quiet(&mut self, how_long: Duration) -> bool {
        self.conn.stream().set_read_timeout(Some(how_long)).unwrap();
        let quiet = loop {
            match self.conn.recv::<CtlMsg>() {
                // Confirmations, and how the runs of a node that registers stand.
                Ok(Some(CtlMsg::Confirm(_) | CtlMsg::Limit { .. } | CtlMsg::Freeze { .. })) => {}
                Ok(_) => break false,
                Err(_) => break true,
            }
        };
        self.conn.stream().set_read_timeout(Some(PATIENCE)).unwrap();
        quiet
    }

    pub(crate) fn report(&mut self, run: Run, code: u8) {
        let report = Report {
            run,
            exit: Exit { code, signal: 0 },
            ..Report::default()
        };
        self.conn.send(&NodeMsg::Report(Box::new(report))).unwrap();
    }
}
