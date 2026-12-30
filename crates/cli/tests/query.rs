//! The query and control commands against a scripted controller on unix sockets: exit codes,
//! streams and the requests that are made, which is what scripts depend on.
//!
//! This test binary is the command as well: with `PURR_AS` set it runs that command instead
//! of the tests, so that every case has a real process with its own streams.

// Clippy knows tests by their attribute, which these, run by a main of their own, do not have.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

use purr_core::bits::BitSet;
use purr_core::cluster::{ClusterConfig, NodeConfig, Params, PartitionConfig};
use purr_core::ids::{JobId, NodeIdx, PartIdx};
use purr_core::job::{ArrayTask, Exit, Job, JobState, NodeEnd, Reason, Usage};
use purr_core::msg::{
    ApiError, ErrorCode, JobSel, NodeStatus, NodeTarget, Reply, Request, SignalScope,
};
use purr_core::news::NewsView;
use purr_core::sched::Explanation;
use purr_core::spec::{Cred, JobKind, JobSpec};
use purr_core::time::{Span, Time};
use purr_core::view::{Answer, ClusterView, JobFilter, JobsView, ME, Names, NodeView, Query};
use purr_net::{ClientMsg, Conn, Hello, ServerMsg};

type Test = (&'static str, fn());

macro_rules! tests {
    ($($name:ident),* $(,)?) => { const TESTS: &[Test] = &[$((stringify!($name), $name)),*]; };
}

tests![
    polling_a_job_over_its_life,
    an_array_task_asked_for_by_its_id_keeps_it,
    an_unreachable_controller_is_an_error_that_names_itself,
    control_commands_make_the_requests_they_say,
    scancel_undo_uses_the_restore_request,
    soak_and_quarantine_are_distinct_administrative_actions,
    several_clusters_are_listed_one_after_the_other,
    an_id_on_two_clusters_is_not_cancelled,
    a_refused_question_shows_the_controllers_words,
    why_tells_each_job_apart,
];

fn main() {
    if let Ok(name) = std::env::var("PURR_AS") {
        let args: Vec<String> = std::env::args().skip(1).collect();
        std::process::exit(match name.as_str() {
            "squeue" => purr_cli::squeue::run(args),
            "sinfo" => purr_cli::sinfo::run(args),
            "sacct" => purr_cli::sacct::run(args),
            "scontrol" => purr_cli::scontrol::run(args),
            "scancel" => purr_cli::scancel::run(args),
            "sdiag" => purr_cli::sdiag::run(args),
            "why" => purr_cli::why::run(args),
            "gpus" => purr_cli::gpus::run(args),
            _ => 99,
        });
    }
    let wanted: Vec<String> = std::env::args()
        .skip(1)
        .filter(|a| !a.starts_with('-'))
        .collect();
    let chosen = TESTS
        .iter()
        .filter(|(name, _)| wanted.is_empty() || wanted.iter().any(|w| name.contains(w)));
    let mut failed = 0;
    let mut total = 0;
    for (name, test) in chosen {
        total += 1;
        let ok = std::panic::catch_unwind(test).is_ok();
        println!("test {name} ... {}", if ok { "ok" } else { "FAILED" });
        failed += i32::from(!ok);
    }
    println!("\ntest result: {} passed; {failed} failed", total - failed);
    std::process::exit(i32::from(failed > 0));
}

// --- the fake controller ---------------------------------------------------------------------

fn job(id: u32, state: JobState) -> Job {
    let spec = JobSpec {
        kind: JobKind::Batch,
        name: format!("job{id}"),
        cred: Cred {
            uid: rustix::process::getuid().as_raw(),
            gid: rustix::process::getgid().as_raw(),
            groups: Vec::new(),
        },
        cwd: "/".into(),
        ..JobSpec::default()
    };
    let now = purr_cli::text::now();
    let started = (state != JobState::Pending).then_some(now);
    Job {
        id: JobId(id),
        array: None,
        spec: Arc::new(spec),
        parts: vec![PartIdx(0)],
        state,
        ending: None,
        reason: Reason::None,
        note: None,
        hold: None,
        priority: 1,
        priority_fixed: false,
        submit: now,
        eligible: now,
        start: started,
        end: started.filter(|_| state.is_final()),
        limit: Span::from_mins(60),
        uncut: None,
        attempt: 0,
        launch_failures: 0,
        alloc: None,
        active: BitSet::default(),
        exit: Exit::default(),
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
    }
}

/// A controller that has these jobs, one node and one partition, and notes what it is asked
/// to do.
#[derive(Clone)]
struct Fake {
    name: &'static str,
    jobs: Vec<Job>,
    requests: Arc<Mutex<Vec<Request>>>,
    /// Whether every question is turned down, as for a user the daemon does not serve.
    refuses: bool,
}

impl Fake {
    fn new(name: &'static str, jobs: Vec<Job>) -> Self {
        Self {
            name,
            jobs,
            requests: Arc::default(),
            refuses: false,
        }
    }

    fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }

    fn serve(&self, socket: &Path) {
        let listener = UnixListener::bind(socket).unwrap();
        let fake = self.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let fake = fake.clone();
                let mut conn = Conn::new(stream.unwrap());
                thread::spawn(move || {
                    let Ok(Some(_)) = conn.recv::<Hello>() else {
                        return;
                    };
                    while let Ok(Some(message)) = conn.recv::<ClientMsg>() {
                        let answer = match message {
                            ClientMsg::Query(_) if fake.refuses => {
                                let why = "this controller serves only its own user";
                                let error = ApiError::new(ErrorCode::WrongUser, why);
                                ServerMsg::Reply(Reply::Refused(error))
                            }
                            ClientMsg::Query(query) => ServerMsg::Answer(fake.answer(query)),
                            ClientMsg::Request(request) => ServerMsg::Reply(fake.act(request)),
                            _ => ServerMsg::Done(Ok(())),
                        };
                        if conn.send(&answer).is_err() {
                            return;
                        }
                    }
                });
            }
        });
    }

    fn matching(&self, sel: &JobSel) -> impl Iterator<Item = &Job> {
        let id = sel.job;
        self.jobs.iter().filter(move |j| j.id == id)
    }

    fn view(&self, filter: &JobFilter) -> JobsView {
        let me = rustix::process::getuid().as_raw();
        let mut uids = filter.uids.clone();
        for uid in uids.iter_mut().filter(|uid| **uid == ME) {
            *uid = me;
        }
        let wanted = |job: &&Job| {
            (filter.jobs.is_empty() || filter.jobs.iter().any(|s| s.job == job.id))
                && (filter.names.is_empty() || filter.names.contains(&job.spec.name))
                && (uids.is_empty() || uids.contains(&job.spec.cred.uid))
                && (filter.states.is_empty() || filter.states.contains(&job.state))
        };
        let missing = filter.jobs.iter();
        JobsView {
            now: purr_cli::text::now(),
            names: Names {
                cluster: self.name.into(),
                nodes: Arc::new(vec!["n1".into()]),
                partitions: Arc::new(vec!["main".into()]),
                gres: Arc::default(),
            },
            threads: Arc::new(vec![2]),
            jobs: (self.jobs.iter().filter(wanted))
                .map(|j| Arc::new(j.clone()))
                .collect(),
            planned: Vec::new(),
            throttles: Vec::new(),
            missing: missing
                .filter(|s| self.matching(s).next().is_none())
                .cloned()
                .collect(),
            me,
            users: Vec::new(),
        }
    }

    fn config(&self) -> ClusterConfig {
        let mut main = PartitionConfig::simple("main", vec!["n1".into()]);
        main.max_time = Span::from_mins(60);
        ClusterConfig {
            name: self.name.into(),
            nodes: vec![NodeConfig::simple("n1", 4, 2, 8192)],
            partitions: vec![main],
            gres_types: Vec::new(),
            params: Params::default(),
            topology: purr_core::topology::Topology::default(),
        }
    }

    fn answer(&self, query: Query) -> Answer {
        match query {
            Query::Queue(filter) => Answer::Queue(Box::new(purr_cli::squeue::project_jobs_view(
                &self.view(&filter.to_job_filter()),
            ))),
            Query::Jobs(filter) => Answer::Jobs(self.view(&filter)),
            Query::History(filter) => {
                let jobs = JobFilter {
                    jobs: filter.jobs,
                    ..JobFilter::default()
                };
                Answer::History(self.view(&jobs))
            }
            Query::Config => Answer::Config(Box::new(self.config())),
            Query::ExportConfig => {
                Answer::ConfigFile("slurm.conf".into(), false, "ClusterName=test\n".into())
            }
            Query::Cluster => {
                let config = self.config();
                let node = NodeView {
                    node: NodeIdx(0),
                    config: Arc::new(config.nodes[0].clone()),
                    status: NodeStatus::default(),
                    hardware: Some(Arc::default()),
                    responding: true,
                    seen: None,
                    alloc_cpus: 0,
                    alloc_mem_mb: 0,
                    alloc_devices: Vec::new(),
                    alloc_counts: Vec::new(),
                    jobs: 0,
                    completing: false,
                    planned: false,
                    free_mem_mb: 0,
                    load: 0,
                    gpus: None,
                    health: None,
                    reboot: None,
                };
                Answer::Cluster(ClusterView {
                    reservations: Vec::new(),
                    now: purr_cli::text::now(),
                    name: self.name.into(),
                    nodes: vec![node],
                    partitions: config.partitions,
                    licenses: Vec::new(),
                })
            }
            Query::Stats => Answer::Stats(Box::default()),
            Query::Accounts => Answer::Accounts(Box::default()),
            Query::Priorities => Answer::Priorities(Box::default()),
            Query::Report(_) => Answer::Report(Box::default()),
            Query::Accounting => Answer::Accounting(false),
            Query::Ping => Answer::Pong {
                cluster: self.name.into(),
                version: "0".into(),
                host: "head".into(),
                started: Time::from_secs(0),
            },
            Query::Script(_) => Answer::Script(Some(b"#!/bin/sh\n".to_vec())),
            Query::Bundle(_) => Answer::Bundle(Box::default()),
            Query::News(_) => Answer::News(NewsView::default()),
            Query::Scopes(_) => Answer::Scopes(Time(0), Vec::new()),
            Query::Explain(_) => Answer::Explained(vec![Explanation {
                part: PartIdx(0),
                blocked: None,
                missing: Vec::new(),
                guest: false,
                ahead: 1,
                start: None,
                after: Vec::new(),
                changes: Vec::new(),
                limit: None,
                licenses: Vec::new(),
                switches: None,
            }]),
            Query::Crontab(_) => Answer::Crontab(None),
            Query::Triggers(_) => Answer::Triggers(Vec::new()),
            Query::Ecosystem => Answer::Ecosystem(Box::default()),
        }
    }

    fn act(&self, request: Request) -> Reply {
        self.requests.lock().unwrap().push(request.clone());
        let sels = match request {
            Request::Undo(jobs) => {
                return Reply::Undone {
                    back: Vec::new(),
                    failed: jobs
                        .into_iter()
                        .map(|sel| {
                            (
                                sel,
                                ApiError::new(
                                    ErrorCode::JobState,
                                    "the cancellation is outside UndoWindow",
                                ),
                            )
                        })
                        .collect(),
                };
            }
            Request::Cancel { jobs, .. }
            | Request::Hold { jobs, .. }
            | Request::Release(jobs)
            | Request::Requeue { jobs, .. }
            | Request::Suspend { jobs, .. } => jobs,
            Request::Update { jobs, .. } => vec![jobs],
            _ => Vec::new(),
        };
        let failed = sels.into_iter().filter_map(|sel| {
            let code = match self.matching(&sel).next() {
                None => ErrorCode::InvalidJobId,
                Some(j) if j.state.is_final() => ErrorCode::AlreadyDone,
                Some(_) => return None,
            };
            Some((sel, code.into()))
        });
        Reply::Failed(failed.collect())
    }
}

// --- running a command -----------------------------------------------------------------------

struct Ran {
    status: i32,
    out: String,
    err: String,
}

/// Runs `command args...` with the sockets of `dir`.
fn run(dir: &Path, line: &str) -> Ran {
    let mut words = line.split_whitespace();
    let name = words.next().unwrap();
    let out = Command::new(std::env::current_exe().unwrap())
        .args(words)
        .env_clear()
        .env("PURR_AS", name)
        .env("PURR_RUN_DIR", dir)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    Ran {
        status: out.status.code().unwrap_or(-1),
        out: String::from_utf8_lossy(&out.stdout).into_owned(),
        err: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

#[track_caller]
fn check(ran: &Ran, status: i32, out: &str, err: &str) {
    assert_eq!(
        (ran.status, ran.out.as_str(), ran.err.as_str()),
        (status, out, err)
    );
}

fn one_cluster(jobs: Vec<Job>) -> (tempfile::TempDir, Fake) {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::new("home", jobs);
    fake.serve(&dir.path().join("ctl.sock"));
    (dir, fake)
}

fn two_clusters(home: Vec<Job>, west: Vec<Job>) -> (tempfile::TempDir, Fake, Fake) {
    let (dir, home) = one_cluster(home);
    let west = Fake::new("west", west);
    std::fs::create_dir(dir.path().join("clusters")).unwrap();
    west.serve(&dir.path().join("clusters/west.sock"));
    (dir, home, west)
}

// --- the tests -------------------------------------------------------------------------------

fn polling_a_job_over_its_life() {
    let (dir, _) = one_cluster(vec![job(5, JobState::Running), job(6, JobState::Completed)]);
    let d = dir.path();
    let gone = "slurm_load_jobs error: Invalid job id specified\n";
    check(&run(d, "squeue -h -j 5 -o %T"), 0, "RUNNING\n", "");
    check(&run(d, "squeue -h -j 6 -o %T"), 0, "", "");
    check(&run(d, "squeue -h -j 7 -o %T"), 1, "", gone);
    check(&run(d, "squeue -h -j 5,7 -o %i"), 0, "5\n", "");
    check(&run(d, "scontrol show job 7"), 1, "", gone);
    let json = run(d, "scontrol show job 7 --json");
    assert_eq!(json.status, 0, "{}", json.err);
    assert!(json.out.contains("\"jobs\": []"), "{}", json.out);
    let done = run(d, "scontrol show job 6 -o");
    assert_eq!(done.status, 0, "{}", done.err);
    assert!(done.out.contains(" JobState=COMPLETED "), "{}", done.out);
    check(&run(d, "sacct -n -P -X -j 7 -o JobID"), 0, "", "");
    check(
        &run(d, "sacct -n -P -X -j 6 -o JobID,State"),
        0,
        "6|COMPLETED\n",
        "",
    );
    check(
        &run(d, "scontrol ping"),
        0,
        "Slurmctld(primary) at head is UP\n",
        "",
    );
    check(
        &run(d, "scontrol write batch_script 5 -"),
        0,
        "#!/bin/sh\n",
        "",
    );
}

fn an_array_task_asked_for_by_its_id_keeps_it() {
    let task = |index| {
        let mut job = job(30 + index, JobState::Pending);
        job.array = Some(ArrayTask {
            base: JobId(30),
            task: index,
        });
        Arc::make_mut(&mut job.spec).name = "sweep".into();
        job
    };
    let (dir, _) = one_cluster(vec![task(0), task(1)]);
    let first = |line: &str| {
        let ran = run(dir.path(), line);
        assert_eq!(ran.status, 0, "{}", ran.err);
        let words: Vec<&str> = ran.out.split_whitespace().take(3).collect();
        words.join(" ")
    };
    let one = first("scontrol show job 31 -o");
    assert_eq!(one, "JobId=31 ArrayJobId=30 ArrayTaskId=1");
    let all = first("scontrol show job -o");
    assert_eq!(all, "JobId=30 ArrayJobId=30 ArrayTaskId=0-1");
}

fn an_unreachable_controller_is_an_error_that_names_itself() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let why = "Unable to contact slurm controller (connect failure)\n";
    check(
        &run(d, "squeue"),
        1,
        "",
        &format!("slurm_load_jobs error: {why}"),
    );
    let ping = run(d, "scontrol ping");
    assert_eq!(ping.status, 1);
    assert!(ping.out.ends_with(" is DOWN\n"), "{}", ping.out);
    let cancel = run(d, "scancel 3");
    let expected = format!("scancel: error: Kill job error on job id 3: {why}");
    check(&cancel, 1, "", &expected);
    let info = run(d, "sinfo");
    assert_eq!((info.status, info.out.as_str()), (1, ""), "{}", info.err);
    assert!(info.err.ends_with(why), "{}", info.err);
}

fn scancel_undo_uses_the_restore_request() {
    let (dir, fake) = one_cluster(Vec::new());
    check(
        &run(dir.path(), "scancel --undo 7"),
        1,
        "",
        "scancel: error: job 7: the cancellation is outside UndoWindow\n",
    );
    assert_eq!(
        fake.requests(),
        [Request::Undo(vec![JobSel::job(JobId(7))])]
    );
}

fn soak_and_quarantine_are_distinct_administrative_actions() {
    let (dir, fake) = one_cluster(Vec::new());
    for command in ["State=QUARANTINE Reason=test", "State=SOAK"] {
        check(
            &run(
                dir.path(),
                &format!("scontrol update NodeName=n1 {command}"),
            ),
            0,
            "",
            "",
        );
    }
    let update = |state, reason| Request::UpdateNode {
        nodes: vec!["n1".into()],
        state: Some(state),
        reason,
    };
    assert_eq!(
        fake.requests(),
        [
            update(NodeTarget::Quarantine, Some("test".into())),
            update(NodeTarget::Soak, None),
        ]
    );
}

fn control_commands_make_the_requests_they_say() {
    let jobs = vec![job(7, JobState::Running), job(8, JobState::Pending)];
    let (dir, fake) = one_cluster(jobs);
    let d = dir.path();
    let sel = |ids: &[u32]| {
        ids.iter()
            .map(|i| JobSel::job(JobId(*i)))
            .collect::<Vec<_>>()
    };
    check(&run(d, "scancel 7 99"), 0, "", "");
    check(&run(d, "scancel --signal=KILL 7 8"), 0, "", "");
    check(
        &run(d, "scancel -s USR1 -b 99"),
        1,
        "",
        "scancel: error: Kill job error on job id 99: Invalid job id specified\n",
    );
    check(&run(d, "scontrol release 8"), 0, "", "");
    check(&run(d, "scontrol requeuehold incomplete 7,8"), 0, "", "");
    check(&run(d, "scontrol uhold Name=job8"), 0, "", "");
    check(
        &run(d, "scontrol update NodeName=n1 State=RESUME"),
        0,
        "",
        "",
    );
    check(
        &run(d, "scontrol hold 99"),
        1,
        "",
        "Invalid job id specified for job 99\n",
    );
    check(&run(d, "scontrol -Q hold 99"), 1, "", "");
    check(
        &run(d, "scontrol update NodeName=n1 State=DRAIN"),
        1,
        "",
        "You must specify a reason when DOWNING or DRAINING a node. Request denied\n",
    );
    let cancel = |ids: &[u32], signal, scope| Request::Cancel {
        jobs: sel(ids),
        signal,
        scope,
    };
    let held = |ids: &[u32], as_user| Request::Hold {
        jobs: sel(ids),
        as_user,
    };
    assert_eq!(
        fake.requests(),
        [
            cancel(&[7, 99], None, SignalScope::Steps),
            cancel(&[7, 8], Some(9), SignalScope::Steps),
            cancel(&[99], Some(10), SignalScope::Batch),
            Request::Release(sel(&[8])),
            Request::Requeue {
                jobs: sel(&[7, 8]),
                hold: true,
                incomplete: true,
            },
            held(&[8], true),
            Request::UpdateNode {
                nodes: vec!["n1".into()],
                state: Some(NodeTarget::Resume),
                reason: None,
            },
            held(&[99], false),
            held(&[99], false),
        ]
    );
}

fn several_clusters_are_listed_one_after_the_other() {
    let (dir, ..) = two_clusters(
        vec![job(1, JobState::Running)],
        vec![job(2, JobState::Pending)],
    );
    let d = dir.path();
    let both = run(d, "squeue -M all -o %i");
    check(
        &both,
        0,
        "CLUSTER: home\nJOBID\n1\n\nCLUSTER: west\nJOBID\n2\n",
        "",
    );
    let one = run(d, "squeue -M west -h -o %i");
    check(&one, 0, "2\n", "");
    let unknown = "squeue: error: No cluster 'moon' is known here, only: home, west\n";
    check(&run(d, "squeue -M west,moon"), 1, "", unknown);
    // One that cannot be reached is named, and the others are still shown.
    std::fs::write(d.join("clusters/dead.sock"), "").unwrap();
    let dead = run(d, "squeue -M dead,west -h -o %i");
    let why = "squeue: error: dead: Unable to contact slurm controller (connect failure)\n";
    check(&dead, 1, "2\n", why);
    std::fs::remove_file(d.join("clusters/dead.sock")).unwrap();
    // One document for all, one table for the history, and one cluster for scontrol.
    for command in ["squeue -M all --json", "sacct -M all --json"] {
        let json = run(d, command);
        assert_eq!(json.status, 0, "{}", json.err);
        assert_eq!(json.out.matches("\"jobs\":").count(), 1, "{}", json.out);
        for cluster in ["home", "west"] {
            let named = format!("\"cluster\": \"{cluster}\"");
            assert!(json.out.contains(&named), "{named} in {}", json.out);
        }
    }
    // Without headers the default layouts name the cluster in a first column.
    for (command, column) in [
        ("squeue -M all -h", ["home       ", "west       "]),
        ("sinfo -M all -h", ["home    main", "west    main"]),
    ] {
        let ran = run(d, command);
        let rows: Vec<&str> = ran.out.lines().collect();
        assert_eq!((ran.status, rows.len()), (0, 2), "{}{}", ran.out, ran.err);
        for (row, start) in rows.iter().zip(column) {
            assert!(row.starts_with(start), "{row:?}");
        }
    }
    let none = "There are no GPUs here.\n";
    let both = format!("CLUSTER: home\n{none}\nCLUSTER: west\n{none}");
    check(&run(d, "gpus -M all"), 0, &both, "");
    let history = run(d, "sacct -M all -X -n -P -o JobID");
    check(&history, 0, "1\n2\n", "");
    let one = "scontrol: fatal: Only one cluster can be used at a time with scontrol\n";
    check(&run(d, "scontrol -M all ping"), 1, "", one);
    let west = run(d, "scontrol -M west show job 2 -o");
    assert!(west.out.starts_with("JobId=2 "), "{}{}", west.out, west.err);
}

fn an_id_on_two_clusters_is_not_cancelled() {
    let (dir, home, west) = two_clusters(
        vec![job(1, JobState::Running), job(2, JobState::Running)],
        vec![job(2, JobState::Running), job(3, JobState::Running)],
    );
    let d = dir.path();
    let twice =
        "scancel: error: Job 2 is on more than one cluster: home, west. Name one with -M.\n";
    check(&run(d, "scancel -M all 2 3"), 1, "", twice);
    assert_eq!(home.requests(), []);
    let only = |id| Request::Cancel {
        jobs: vec![JobSel::job(JobId(id))],
        signal: None,
        scope: SignalScope::Steps,
    };
    assert_eq!(west.requests(), [only(3)]);
    check(&run(d, "scancel -M home 2"), 0, "", "");
    assert_eq!(home.requests(), [only(2)]);
}

fn a_refused_question_shows_the_controllers_words() {
    let dir = tempfile::tempdir().unwrap();
    let mut fake = Fake::new("home", Vec::new());
    fake.refuses = true;
    fake.serve(&dir.path().join("ctl.sock"));
    let d = dir.path();
    let why = "Invalid user id\nthis controller serves only its own user\n";
    for (command, call) in [
        ("squeue", "slurm_load_jobs error: "),
        ("scontrol show job", "slurm_load_jobs error: "),
        ("sinfo", "slurm_load_partitions: "),
    ] {
        let ran = run(d, command);
        assert_eq!((ran.status, ran.out.as_str()), (1, ""), "{command}");
        assert_eq!(ran.err, format!("{call}{why}"), "{command}");
    }
    let ping = run(d, "scontrol ping");
    assert_eq!(ping.status, 0, "{}", ping.out);
    assert!(ping.out.ends_with(" is UP\n"), "{}", ping.out);
}

fn why_tells_each_job_apart() {
    let mut pending = job(8, JobState::Pending);
    pending.submit = Time::from_secs(0);
    let (dir, _) = one_cluster(vec![
        job(5, JobState::Running),
        job(6, JobState::Completed),
        pending,
    ]);
    let ran = run(dir.path(), "why 5 6,8 99");
    assert_eq!(ran.status, 1);
    assert_eq!(ran.err, "purr why: error: Invalid job id specified: 99\n");
    for part in [
        ") has been running on ",
        "Job 6 (job6, ",
        ") completed at ",
        "Job 8 (job8, ",
        ") is waiting.\n",
        "1 waiting job is considered before it.",
    ] {
        assert!(ran.out.contains(part), "{part:?} in\n{}", ran.out);
    }
}
