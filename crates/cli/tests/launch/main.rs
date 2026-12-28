//! `sbatch`, `srun` and `salloc` against scripted peers that play the controller and the node
//! daemon on unix sockets.
//!
//! This test binary is the command as well: with `PURR_AS` set it runs that command instead
//! of the tests, so that every case has a real process with its own streams and signals.
//!
//! The harness is here; each topic has a file of its own.

// Clippy knows tests by their attribute, which these, run by a main of their own, do not have.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use purr_core::bits::BitSet;
use purr_core::cluster::{SelectBy, Sharing};
use purr_core::ids::{JobId, NodeIdx, Run};
use purr_core::job::{Alloc, Exit, Job, JobState, NodeAlloc, NodeEnd, Reason, Usage};
use purr_core::msg::{JobEvent, Peer, Reply, Request, RunInfo};
use purr_core::spec::JobSpec;
use purr_core::step::{FromStep, Knock, StepNode};
use purr_core::time::{Span, Time};
use purr_core::view::{Answer, JobsView, Query};
use purr_net::{ClientMsg, Conn, Hello, Role, ServerMsg};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::process::{Pid, Signal};
use serde::Serialize;
use serde::de::DeserializeOwned;

/// Nothing in here should take anywhere near this long.
const PATIENCE: Duration = Duration::from_secs(20);

// --- the harness -----------------------------------------------------------------------------

type Test = (&'static str, fn());

/// The tests of one topic, under the names of their functions.
macro_rules! tests {
    ($($name:ident),* $(,)?) => {
        pub(super) const TESTS: &[crate::Test] = &[$((stringify!($name), $name)),*];
    };
}

mod agent;
mod clusters;
mod connections;
mod mpi;
mod options;
mod salloc;
mod sbatch;
mod srun;
mod steps;
mod streams;
// It makes its terminals with what only Linux has.
#[cfg(target_os = "linux")]
mod terminal;

/// All tests, one list for each topic.
const TOPICS: &[&[Test]] = &[
    agent::TESTS,
    sbatch::TESTS,
    clusters::TESTS,
    connections::TESTS,
    srun::TESTS,
    streams::TESTS,
    steps::TESTS,
    options::TESTS,
    salloc::TESTS,
    #[cfg(target_os = "linux")]
    terminal::TESTS,
    mpi::TESTS,
];

fn main() {
    if let Ok(name) = std::env::var("PURR_AS") {
        let args: Vec<String> = std::env::args().skip(1).collect();
        std::process::exit(match name.as_str() {
            "sbatch" => purr_cli::agent::answer(|| purr_cli::sbatch::run(args)),
            "agent" => purr_cli::agent::run(args),
            "srun" => purr_cli::srun::run(args),
            "salloc" => purr_cli::salloc::run(args),
            _ => 99,
        });
    }
    let wanted: Vec<String> = std::env::args()
        .skip(1)
        .filter(|a| !a.starts_with('-'))
        .collect();
    let chosen = TOPICS
        .iter()
        .copied()
        .flatten()
        .filter(|(name, _)| wanted.is_empty() || wanted.iter().any(|w| name.contains(w)));
    let running: Vec<_> = chosen
        .map(|(name, test)| (name, thread::spawn(*test)))
        .collect();
    let total = running.len();
    let mut failed = Vec::new();
    for (name, test) in running {
        let ok = test.join().is_ok();
        println!("test {name} ... {}", if ok { "ok" } else { "FAILED" });
        if !ok {
            failed.push(*name);
        }
    }
    println!(
        "\ntest result: {} passed; {} failed",
        total - failed.len(),
        failed.len()
    );
    assert!(failed.is_empty(), "{failed:?}");
}

/// A run directory with the sockets of a controller and a node daemon.
struct Site {
    _dir: tempfile::TempDir,
    /// The directory as a process in it is told that it is called, without links.
    path: PathBuf,
    ctl: UnixListener,
    node: UnixListener,
}

fn listen(path: &Path) -> UnixListener {
    let listener = UnixListener::bind(path).unwrap();
    listener.set_nonblocking(true).unwrap();
    listener
}

fn accept(listener: &UnixListener) -> UnixStream {
    let until = Instant::now() + PATIENCE;
    loop {
        if let Ok((stream, _)) = listener.accept() {
            stream.set_nonblocking(false).unwrap();
            stream.set_read_timeout(Some(PATIENCE)).unwrap();
            stream.set_write_timeout(Some(PATIENCE)).unwrap();
            return stream;
        }
        assert!(Instant::now() < until, "nobody connected");
        thread::sleep(Duration::from_millis(2));
    }
}

/// Accepts a connection to a controller and reads what it is for.
fn greeted(listener: &UnixListener) -> (Scripted, Role) {
    let mut peer = Scripted(Conn::new(accept(listener)));
    let hello: Hello = peer.receive();
    assert_eq!(hello.protocol, purr_core::msg::PROTOCOL);
    (peer, hello.role)
}

/// A connection that the controller passes on to a node.
fn tunnel(listener: &UnixListener, node: &str) -> Scripted {
    let (mut peer, role) = greeted(listener);
    assert_eq!(role, Role::Step);
    assert_eq!(peer.receive::<String>(), node);
    peer
}

impl Site {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap();
        let ctl = listen(&path.join("ctl.sock"));
        let node = listen(&path.join("node.sock"));
        // The daemon here is that of node n1, whatever this host is called.
        purr_net::paths::set_local_node(&path, "n1").unwrap();
        Self {
            _dir: dir,
            path,
            ctl,
            node,
        }
    }

    /// Makes this a host that people only log in to: the controller's socket and no node
    /// daemon.
    fn without_node(&self) {
        for file in ["node.sock", "node.name"] {
            std::fs::remove_file(self.path().join(file)).unwrap();
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    /// The environment of a command of this site, and nothing else.
    fn prepare(&self, command: &mut Command, name: &str) {
        command
            .env_clear()
            .env("PURR_AS", name)
            .env("PURR_RUN_DIR", self.path())
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", self.path())
            .current_dir(self.path());
    }

    fn command(&self, name: &str, args: &[&str]) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args(args);
        self.prepare(&mut command, name);
        command
    }

    /// The command started through a shell script, where `"$0" "$@"` stands for it.
    fn shell(&self, script: &str, name: &str, args: &[&str]) -> Command {
        let mut command = Command::new("sh");
        command.arg("-c").arg(script);
        command.arg(std::env::current_exe().unwrap()).args(args);
        self.prepare(&mut command, name);
        command
    }

    fn controller(&self) -> Scripted {
        let (peer, role) = greeted(&self.ctl);
        assert_eq!(role, Role::Client);
        peer
    }

    fn node(&self) -> Scripted {
        Scripted(Conn::new(accept(&self.node)))
    }

    fn nobody_else_knocks(&self) {
        thread::sleep(Duration::from_millis(100));
        assert!(self.node.accept().is_err(), "an extra connection");
    }

    /// The socket this host keeps for another cluster.
    fn neighbour(&self, name: &str) -> UnixListener {
        let clusters = self.path().join("clusters");
        std::fs::create_dir_all(&clusters).unwrap();
        listen(&clusters.join(format!("{name}.sock")))
    }
}

impl Drop for Site {
    /// Whatever a failed test left running goes with it. Everything started for a site has its
    /// run directory in the environment, and nothing else on the host does.
    fn drop(&mut self) {
        let marker = format!("PURR_RUN_DIR={}\0", self.path().display()).into_bytes();
        let processes = std::fs::read_dir("/proc").into_iter().flatten().flatten();
        for process in processes {
            let name = process.file_name();
            let pid = name.to_str().and_then(|n| n.parse().ok());
            let environ = std::fs::read(process.path().join("environ")).unwrap_or_default();
            if environ.windows(marker.len()).any(|w| w == marker)
                && let Some(pid) = pid.and_then(Pid::from_raw)
            {
                let _ = rustix::process::kill_process(pid, Signal::KILL);
            }
        }
    }
}

/// The other end of a connection.
struct Scripted(Conn);

impl Scripted {
    fn receive<T: DeserializeOwned>(&mut self) -> T {
        self.0.recv().unwrap().expect("the command hung up")
    }

    fn send<T: Serialize>(&mut self, message: &T) {
        self.0.send(message).unwrap();
    }

    fn reply(&mut self, reply: Reply) {
        self.send(&ServerMsg::Reply(reply));
    }

    fn event(&mut self, event: JobEvent) {
        self.reply(Reply::Event(event));
    }

    /// A submission: the job, its script, its environment and whether it is only a test.
    fn submission(&mut self) -> (JobSpec, Option<String>, Vec<String>, bool) {
        let mut asked: ClientMsg = self.receive();
        // Before a job with a QOS of its own, the command asks whether QOS mean anything.
        if matches!(asked, ClientMsg::Query(Query::Accounting)) {
            self.send(&ServerMsg::Answer(Answer::Accounting(false)));
            asked = self.receive();
        }
        let ClientMsg::Submit {
            spec,
            script,
            env,
            test,
            ..
        } = asked
        else {
            panic!("expected a submission");
        };
        let script = script.map(|s| String::from_utf8(s).unwrap());
        let env = env
            .split(|b| *b == 0)
            .filter(|v| !v.is_empty())
            .map(|v| String::from_utf8_lossy(v).into_owned())
            .collect();
        (*spec, script, env, test)
    }

    fn request(&mut self) -> Request {
        match self.receive() {
            ClientMsg::Request(request) => request,
            other => panic!("expected a request, not {other:?}"),
        }
    }

    fn submitted(&mut self, job: u32) -> (JobSpec, Option<String>, Vec<String>) {
        let (spec, script, env, test) = self.submission();
        assert!(!test);
        let tasks = spec
            .array
            .as_ref()
            .map_or(0, |a| a.tasks(1000).unwrap().len() as u32);
        self.reply(Reply::Submitted {
            job: JobId(job),
            tasks,
            known: false,
        });
        (spec, script, env)
    }

    /// The `Enter` that comes right behind the greeting, and the job it says it runs in.
    fn entered(&mut self) -> (String, Option<JobId>) {
        let ClientMsg::Enter { scope, job } = self.receive() else {
            panic!("expected to be entered");
        };
        (scope, job)
    }

    /// Nothing more has been sent.
    fn nothing_yet(&mut self) {
        let stream = self.0.stream();
        stream
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let early = self.0.recv::<ClientMsg>();
        assert!(early.is_err(), "{early:?}");
        self.0.stream().set_read_timeout(Some(PATIENCE)).unwrap();
    }

    /// Answers the question for the names of partitions and nodes.
    fn names(&mut self) {
        let asked: ClientMsg = self.receive();
        assert!(
            matches!(asked, ClientMsg::Query(Query::Jobs(_))),
            "{asked:?}"
        );
        self.send(&ServerMsg::Answer(Answer::Jobs(JobsView::default())));
    }

    fn knock(&mut self) -> (Knock, Vec<OwnedFd>) {
        let knock = self.receive();
        (knock, self.0.take_fds())
    }

    /// Ends the step or the job's part of this node.
    fn ended(&mut self, exit: Exit, end: NodeEnd) {
        self.send(&FromStep::Ended {
            exit,
            end,
            note: None,
        });
    }

    fn task(&mut self, task: u32, exit: Exit) {
        self.send(&FromStep::TaskExit { task, exit });
    }

    fn output(&mut self, task: u32, data: &[u8]) {
        self.send(&FromStep::Output {
            err: false,
            task,
            data: data.to_vec(),
        });
    }
}

const OK: Exit = Exit { code: 0, signal: 0 };

fn exit_code(code: u8) -> Exit {
    Exit { code, signal: 0 }
}

fn killed(signal: u8) -> Exit {
    Exit { code: 0, signal }
}

/// A node of this host, by its address.
const HERE: (&str, &str) = ("n1", "127.0.0.1");
/// A node that is somewhere else, by an address reserved for documentation.
const AWAY: (&str, &str) = ("n2", "192.0.2.2");

fn run_info(job: u32, nodes: &[(&str, &str)], tasks: u32) -> Arc<RunInfo> {
    let peer = |(i, (name, addr)): (usize, &(&str, &str))| Peer {
        node: NodeIdx(i as u32),
        name: (*name).into(),
        addr: (*addr).into(),
        port: 0,
        devices: Vec::new(),
        network: Default::default(),
    };
    let share = |i: usize| NodeAlloc {
        node: NodeIdx(i as u32),
        cpus: tasks,
        tasks,
        ..NodeAlloc::default()
    };
    Arc::new(RunInfo {
        run: Run {
            job: JobId(job),
            attempt: 0,
        },
        cluster: "c".into(),
        partition: "p".into(),
        array: None,
        spec: Arc::default(),
        alloc: Arc::new(Alloc {
            nodes: (0..nodes.len()).map(share).collect(),
            ..Alloc::default()
        }),
        peers: nodes.iter().enumerate().map(peer).collect(),
        gres_names: Vec::new(),
        select: SelectBy::Core,
        started: Time(0),
        limit: Span::UNLIMITED,
        mem: None,
        sharing: Sharing::default(),
        resume_from: None,
    })
}

fn record(job: u32, state: JobState, exit: Exit) -> Box<Job> {
    Box::new(Job {
        id: JobId(job),
        array: None,
        spec: Arc::default(),
        parts: Vec::new(),
        state,
        ending: None,
        reason: Reason::None,
        note: None,
        hold: None,
        priority: 0,
        priority_fixed: false,
        submit: Time(0),
        eligible: Time(0),
        start: None,
        end: Some(Time(0)),
        limit: Span::UNLIMITED,
        uncut: None,
        attempt: 0,
        launch_failures: 0,
        alloc: None,
        active: BitSet::new(),
        exit,
        cancelled_by: None,
        usage: Usage::default(),
        steps: Vec::new(),
        tail: None,
        machines: Vec::new(),
        node_end: NodeEnd::Ended,
        suspended: None,
        suspended_for: Span(0),
        work: None,
        trace: None,
        accrual: None,
        suspend_cause: None,
        resumed_at: None,
    })
}

/// A started command whose output is collected as it comes.
struct Running {
    child: Child,
    out: Collected,
    err: Collected,
}

struct Collected(Arc<Mutex<Vec<u8>>>, Option<thread::JoinHandle<()>>);

impl Collected {
    fn from(source: Option<impl Read + Send + 'static>) -> Self {
        let data = Arc::new(Mutex::new(Vec::new()));
        let into = Arc::clone(&data);
        let reader = source.map(|mut source| {
            thread::spawn(move || {
                let mut buffer = [0; 4096];
                while let Ok(n @ 1..) = source.read(&mut buffer) {
                    into.lock().unwrap().extend_from_slice(&buffer[..n]);
                }
            })
        });
        Self(data, reader)
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

struct Done {
    code: i32,
    out: String,
    err: String,
}

impl Running {
    fn start(mut command: Command) -> Self {
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        let out = Collected::from(child.stdout.take());
        let err = Collected::from(child.stderr.take());
        Self { child, out, err }
    }

    /// With nothing on standard input.
    fn quiet(mut command: Command) -> Self {
        command.stdin(Stdio::null());
        Self::start(command)
    }

    fn signal(&self, signal: Signal) {
        let pid = Pid::from_raw(self.child.id() as i32).unwrap();
        rustix::process::kill_process(pid, signal).unwrap();
    }

    /// Waits until a stream shows a text.
    fn shows(&self, err: bool, wanted: &str) {
        let until = Instant::now() + PATIENCE;
        let stream = if err { &self.err } else { &self.out };
        while !stream.text().contains(wanted) {
            let seen = stream.text();
            assert!(Instant::now() < until, "no {wanted:?} in {seen:?}");
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn finish(mut self) -> Done {
        let until = Instant::now() + PATIENCE;
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            let err = self.err.text();
            assert!(Instant::now() < until, "still running; said {err:?}");
            thread::sleep(Duration::from_millis(2));
        };
        for stream in [&mut self.out, &mut self.err] {
            if let Some(reader) = stream.1.take() {
                while !reader.is_finished() {
                    assert!(Instant::now() < until, "someone still holds an output open");
                    thread::sleep(Duration::from_millis(2));
                }
                reader.join().unwrap();
            }
        }
        Done {
            code: status.code().unwrap_or(-1),
            out: self.out.text(),
            err: self.err.text(),
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn write_fd(fd: &OwnedFd, data: &[u8]) {
    File::from(fd.try_clone().unwrap()).write_all(data).unwrap();
}

/// Reads a descriptor to its end, which has to come in time.
fn read_fd(fd: OwnedFd) -> Vec<u8> {
    let until = Instant::now() + PATIENCE;
    let mut file = File::from(fd);
    let mut data = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        let left = until.saturating_duration_since(Instant::now());
        let left = Timespec::try_from(left).unwrap();
        let mut fds = [PollFd::new(&file, PollFlags::IN)];
        let ready = poll(&mut fds, Some(&left)).unwrap();
        assert!(ready > 0, "the input never ended: {data:?}");
        match file.read(&mut buffer).unwrap() {
            0 => return data,
            n => data.extend_from_slice(&buffer[..n]),
        }
    }
}

// --- what several topics use -----------------------------------------------------------------

fn script(site: &Site, name: &str, text: &str) -> PathBuf {
    let path = site.path().join(name);
    std::fs::write(&path, text).unwrap();
    path
}

/// Submits job 8, has it start on `HERE` and returns the node connection.
fn started(site: &Site, ctl: &mut Scripted) -> Scripted {
    ctl.submitted(8);
    ctl.event(JobEvent::Started(run_info(8, &[HERE], 1)));
    let mut node = site.node();
    let (_, fds) = node.knock();
    drop(fds);
    node
}

/// A step of job 5 on this node alone.
fn step_command(site: &Site, args: &[&str]) -> Command {
    let mut command = site.command("srun", args);
    command
        .env("SLURM_JOB_ID", "5")
        .env("SLURM_JOB_NUM_NODES", "1")
        .env("SLURM_NNODES", "1");
    command
}

fn grant(node: &mut Scripted, step: u32, tasks: u32) {
    node.send(&FromStep::Granted {
        info: run_info(5, &[HERE], tasks),
        step,
        layout: vec![StepNode {
            rank: 0,
            first_task: 0,
            tasks,
            cpus: tasks,
        }],
    });
    node.send(&FromStep::Started);
}
