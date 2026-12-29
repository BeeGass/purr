//! A controller in miniature: the real state machine, fed with random requests and node
//! reports, writing what comes out into a store the way the controller does. What it wrote
//! is kept here as the model that recovery is compared with.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use purr_core::cluster::{ClusterConfig, NodeConfig, PartitionConfig};
use purr_core::event::Event;
use purr_core::ids::{BlobId, ConnId, NodeIdx, Run};
use purr_core::job::{Exit, Job, NodeEnd};
use purr_core::machine::{Core, Effect, Input};
use purr_core::msg::{Hardware, JobSel, NodeHello, NodeMsg, Report, Request, SignalScope};
use purr_core::spec::{ArraySpec, Cred, JobSpec, MemReq, Resources, TaskRange};
use purr_core::state::State;
use purr_core::time::{Span, Time};
use purr_core::view::{HistoryFilter, Names};
use purr_store::{Options, Store};
use serde::{Deserialize, Serialize};

const NODES: u32 = 2;

/// Deterministic pseudo-random numbers (xorshift).
pub(crate) struct Rng(pub(crate) u64);

impl Rng {
    pub(crate) fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

/// What one commit held.
#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Commit {
    pub(crate) events: Vec<Event>,
    pub(crate) records: Vec<Job>,
    pub(crate) blobs: Vec<(BlobId, Vec<u8>)>,
}

pub(crate) struct World {
    core: Core,
    rng: Rng,
    now: i64,
    running: Vec<(NodeIdx, Run)>,
    /// Every commit made, in order.
    pub(crate) log: Vec<Commit>,
    /// What the next commit holds.
    pub(crate) pending: Commit,
    /// News from the same transitions, if the test chooses to journal it.
    pub(crate) news: Vec<std::sync::Arc<purr_core::news::News>>,
    /// The state after all of them.
    pub(crate) state: State,
}

fn config() -> ClusterConfig {
    let names: Vec<String> = (0..NODES).map(|i| format!("n{i}")).collect();
    ClusterConfig {
        name: "test".into(),
        nodes: names
            .iter()
            .map(|n| NodeConfig::simple(n, 8, 2, 32_000))
            .collect(),
        partitions: vec![PartitionConfig::simple("batch", names)],
        ..ClusterConfig::default()
    }
}

impl World {
    /// A new cluster.
    pub(crate) fn new(seed: u64, store: &mut Store) -> Self {
        let mut world = Self::resume(State::default(), Vec::new(), seed, store);
        world.commit(store);
        world
    }

    /// A controller that starts again from a recovered state. `log` is what led to it.
    pub(crate) fn resume(state: State, log: Vec<Commit>, seed: u64, store: &mut Store) -> Self {
        let now = (log.len() as i64 + 1) * 1_000_000;
        let mut running = Vec::new();
        for job in state.jobs.iter() {
            let nodes = job.alloc.iter().flat_map(|a| a.nodes.iter().enumerate());
            running.extend(
                nodes
                    .filter(|(rank, _)| job.active.contains(*rank))
                    .map(|(_, a)| (a.node, job.run())),
            );
        }
        let mut world = Self {
            core: Core::with_news(config(), state.clone(), Time(now)),
            rng: Rng(seed | 1),
            now,
            running,
            log,
            pending: Commit::default(),
            news: Vec::new(),
            state,
        };
        for node in 0..NODES {
            let held = world.running.iter().filter(|(n, _)| n.0 == node);
            let held = held.map(|(_, run)| *run).collect();
            world.core.handle(Time(now), hello(node, held));
        }
        world.core.settle(Time(now));
        world.drain(store);
        world
    }

    /// Feeds one random input to the controller and commits what comes out.
    pub(crate) fn step(&mut self, store: &mut Store) {
        self.advance(store);
        self.commit(store);
    }

    /// Commits what [`Self::advance`] appended.
    pub(crate) fn commit(&mut self, store: &mut Store) {
        let pending = std::mem::take(&mut self.pending);
        self.news.clear();
        // The store counts no commit if all there was to add were blobs it has.
        if store.commit() > self.log.len() as u64 {
            self.log.push(pending);
        }
        assert_eq!(store.commit(), self.log.len() as u64);
    }

    /// Like [`Self::step`] without the commit.
    pub(crate) fn advance(&mut self, store: &mut Store) {
        let input = self.input(store);
        self.core.handle(Time(self.now), input);
        self.core.settle(Time(self.now));
        self.drain(store);
    }

    /// Appends what the controller produced.
    fn drain(&mut self, store: &mut Store) {
        let out = self.core.take();
        assert!(out.fatal.is_none(), "{:?}", out.fatal);
        self.news.extend(out.news);
        for event in out.events {
            store.append(&event);
            self.state.apply(&event).expect("events apply");
            self.pending.events.push(event);
        }
        for effect in out.effects {
            match effect {
                Effect::History(job) => {
                    store.append_history(&job);
                    self.pending.records.push(*job);
                }
                Effect::Launch { node, info, .. } => self.running.push((node, info.run)),
                _ => {}
            }
        }
    }

    fn input(&mut self, store: &mut Store) -> Input {
        for _ in 0..8 {
            let choice = self.rng.below(12);
            let request = match choice {
                0..=3 => Some(self.submission(store)),
                4..=6 if !self.running.is_empty() => {
                    let i = self.rng.below(self.running.len() as u64) as usize;
                    let (node, run) = self.running.swap_remove(i);
                    return report(node, run, &mut self.rng);
                }
                7 => self.pick(|j| j.end.is_none()).map(|(job, uid)| {
                    let jobs = vec![JobSel::job(job)];
                    let scope = SignalScope::Steps;
                    (
                        uid,
                        Request::Cancel {
                            jobs,
                            signal: None,
                            scope,
                        },
                    )
                }),
                8 => self.pick(Job::holds_resources).map(|(job, uid)| {
                    let jobs = vec![JobSel::job(job)];
                    (
                        uid,
                        Request::Requeue {
                            jobs,
                            hold: false,
                            incomplete: false,
                        },
                    )
                }),
                9 => self.pick(|j| j.end.is_none()).map(|(job, uid)| {
                    let jobs = vec![JobSel::job(job)];
                    if self.rng.below(2) == 0 {
                        (
                            uid,
                            Request::Hold {
                                jobs,
                                as_user: true,
                            },
                        )
                    } else {
                        (uid, Request::Release(jobs))
                    }
                }),
                _ => None,
            };
            if let Some((uid, request)) = request {
                return Input::Request {
                    conn: ConnId(1),
                    caller: cred(uid).into(),
                    request,
                };
            }
            if choice >= 10 {
                break;
            }
        }
        // Time passes, so that finished jobs are purged.
        self.now += 1000 * (1 + self.rng.below(400) as i64);
        Input::Closed(ConnId(9))
    }

    fn pick(&mut self, wanted: impl Fn(&Job) -> bool) -> Option<(purr_core::ids::JobId, u32)> {
        let jobs: Vec<_> = self
            .core
            .state()
            .jobs
            .iter()
            .filter(|j| wanted(j))
            .map(|j| (j.id, j.spec.cred.uid))
            .collect();
        let n = jobs.len() as u64;
        (n > 0).then(|| jobs[self.rng.below(n) as usize])
    }

    fn submission(&mut self, store: &mut Store) -> (u32, Request) {
        let serial = self.rng.below(1_000_000);
        let uid = 1000 + self.rng.below(3) as u32;
        let script = format!("#!/bin/sh\necho {serial}\n").into_bytes();
        let env = format!("PATH=/usr/bin\0VARIANT={}\0", self.rng.below(4)).into_bytes();
        let script_id = store.put_blob(&script);
        let env_id = store.put_blob(&env);
        self.pending
            .blobs
            .extend([(script_id, script), (env_id, env)]);
        let array = (self.rng.below(5) == 0).then(|| ArraySpec {
            ranges: vec![TaskRange {
                first: 0,
                last: 1 + self.rng.below(3) as u32,
                step: 1,
            }],
            max_running: None,
        });
        let spec = JobSpec {
            name: format!("job{}", serial % 5),
            cred: cred(uid),
            script: Some(script_id),
            env: env_id,
            argv: vec!["job.sh".into()],
            cwd: "/home/user".into(),
            submit_line: "sbatch job.sh".into(),
            limit: Some(Span::from_secs(600)),
            res: Resources {
                ntasks: Some(1),
                cpus_per_task: Some(1 + self.rng.below(8) as u32),
                mem: Some(MemReq::PerNode(1024)),
                ..Resources::default()
            },
            hold: self.rng.below(8) == 0,
            array,
            ..JobSpec::default()
        };
        (uid, Request::Submit(Box::new(spec)))
    }
}

fn cred(uid: u32) -> Cred {
    Cred {
        uid,
        gid: uid,
        groups: Vec::new(),
    }
}

fn hello(node: u32, running: Vec<Run>) -> Input {
    Input::Hello {
        conn: ConnId(100 + u64::from(node)),
        hello: Box::new(NodeHello {
            name: format!("n{node}"),
            version: String::new(),
            epoch: [1; 16],
            hardware: Hardware {
                sockets: 1,
                cores_per_socket: 8,
                threads_per_core: 2,
                mem_mb: 64_000,
                ..Hardware::default()
            },
            running,
            finished: Vec::new(),
        }),
    }
}

fn report(node: NodeIdx, run: Run, rng: &mut Rng) -> Input {
    let (end, code) = match rng.below(8) {
        0 => (NodeEnd::TimeLimit, 0),
        1 => (NodeEnd::OutOfMemory, 0),
        2 => (NodeEnd::Ended, 3),
        _ => (NodeEnd::Ended, 0),
    };
    Input::Node {
        conn: ConnId(100 + u64::from(node.0)),
        node,
        msg: NodeMsg::Report(Box::new(Report {
            run,
            end,
            exit: Exit { code, signal: 0 },
            ..Report::default()
        })),
    }
}

// --- stores and what they should hold ----------------------------------------------------

/// Options for tests: nothing has to survive a power cut here.
pub(crate) fn options(snapshot_after: u64) -> Options {
    Options {
        sync: false,
        snapshot_after,
    }
}

pub(crate) fn open(dir: &Path, options: Options) -> (Store, State) {
    Store::open(dir, options, || ()).expect("the store opens")
}

/// How many commits a store holds that was just opened. The state alone does not tell, since
/// a commit need not have events.
pub(crate) fn commits(store: &Store) -> usize {
    store.durable() as usize
}

/// Waits until a commit is written.
pub(crate) fn wait(store: &Store, ticket: u64) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while store.durable() < ticket {
        assert!(
            Instant::now() < deadline,
            "commit {ticket} was never written"
        );
        thread::sleep(Duration::from_micros(50));
    }
}

/// The state after the given commits.
pub(crate) fn replay(log: &[Commit]) -> State {
    let mut state = State::default();
    for event in log.iter().flat_map(|c| &c.events) {
        state.apply(event).expect("events apply");
    }
    state
}

pub(crate) fn assert_same(found: &State, expected: &State) {
    let jobs = |s: &State| s.jobs.iter().map(|j| Job::clone(j)).collect::<Vec<_>>();
    assert_eq!(jobs(found), jobs(expected));
    assert_eq!(found.node_names, expected.node_names);
    assert_eq!(found.part_names, expected.part_names);
    assert_eq!(found.gres_names, expected.gres_names);
    assert_eq!(found.nodes, expected.nodes);
    assert_eq!(found.part_states, expected.part_states);
    assert_eq!(found.arrays, expected.arrays);
    assert_eq!(found.outcomes, expected.outcomes);
    assert_eq!(found.next_job, expected.next_job);
    assert_eq!(found.applied, expected.applied);
}

/// The history that the given commits should give, by job and attempt.
pub(crate) fn records(log: &[Commit]) -> Vec<Job> {
    let records = log.iter().flat_map(|c| &c.records);
    let by_run: BTreeMap<_, _> = records.map(|j| ((j.id, j.attempt), j.clone())).collect();
    by_run.into_values().collect()
}

/// Every record the store has.
pub(crate) fn stored_records(store: &Store) -> std::io::Result<Vec<Job>> {
    let filter = HistoryFilter {
        duplicates: true,
        ..HistoryFilter::default()
    };
    let found = store.history().query(&filter, &Names::default())?;
    Ok(found.iter().map(|j| Job::clone(j)).collect())
}

/// What was put under each name, over all commits.
pub(crate) fn blobs(log: &[Commit]) -> HashMap<BlobId, Vec<u8>> {
    log.iter().flat_map(|c| c.blobs.iter().cloned()).collect()
}

/// Every blob that a job in `state` refers to can be read, and is what was put.
pub(crate) fn assert_blobs(store: &Store, state: &State, put: &HashMap<BlobId, Vec<u8>>) {
    for job in state.jobs.iter() {
        for id in job.spec.script.into_iter().chain([job.spec.env]) {
            let found = store.blob(id).expect("a referenced blob is there");
            assert_eq!(&found, &put[&id], "job {}", job.id);
        }
    }
}

/// Recovery in `dir` has to give the state after the first `k` commits for some `k` in
/// `from..=log.len()`, with history and blobs to match. Returns `k`.
pub(crate) fn assert_prefix(dir: &Path, log: &[Commit], from: usize) -> usize {
    let (store, state) = open(dir, options(u64::MAX));
    let k = commits(&store);
    assert!(
        (from..=log.len()).contains(&k),
        "{k} of {} commits are there, and {from} have to be",
        log.len()
    );
    assert_same(&state, &replay(&log[..k]));
    assert_eq!(stored_records(&store).expect("history"), records(&log[..k]));
    assert_blobs(&store, &state, &blobs(&log[..k]));
    k
}

// --- files -------------------------------------------------------------------------------

pub(crate) fn copy(from: &Path, to: &Path) {
    for entry in fs::read_dir(from).expect("a directory") {
        let entry = entry.expect("an entry");
        fs::copy(entry.path(), to.join(entry.file_name())).expect("a copy");
    }
}

/// Files of `dir` whose names start and end like this, in order.
pub(crate) fn files(dir: &Path, start: &str, end: &str) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = fs::read_dir(dir)
        .expect("a directory")
        .map(|e| e.expect("an entry").path())
        .filter(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            name.starts_with(start) && name.ends_with(end)
        })
        .collect();
    found.sort();
    found
}

pub(crate) fn newest(dir: &Path, start: &str, end: &str) -> PathBuf {
    files(dir, start, end).pop().expect("there is such a file")
}

pub(crate) fn len(path: &Path) -> u64 {
    fs::metadata(path).expect("a file").len()
}

/// Where the frames of a log end. It is filled with zeros behind them.
pub(crate) fn used(log: &Path) -> u64 {
    let data = fs::read(log).expect("reads");
    let mut at = 24;
    while let Some(len) = data[at..].first_chunk() {
        match u64::from_le_bytes(*len) {
            0 => break,
            len => at += 16 + len as usize,
        }
    }
    at as u64
}

/// Cuts a file off, or fills it with zeros up to this length.
pub(crate) fn cut(path: &Path, len: u64) {
    let file = fs::OpenOptions::new().write(true).open(path);
    file.and_then(|f| f.set_len(len)).expect("truncates");
}

/// True in a process that should do the work of `test`. In the first process it runs the
/// test again in one whose standard error is thrown away, since recovering thousands of torn
/// logs says so thousands of times, and reports how that went.
pub(crate) fn quietly(test: &str) -> bool {
    const INNER: &str = "PURR_STORE_QUIET";
    if std::env::var_os(INNER).is_some() {
        return true;
    }
    let out = std::process::Command::new(std::env::current_exe().expect("this test"))
        .args(["--exact", test, "--test-threads=1"])
        .env(INNER, "1")
        .stderr(std::process::Stdio::null())
        .output()
        .expect("runs");
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && said.contains("1 passed"), "{said}");
    false
}
