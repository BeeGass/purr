//! Agent mode at the controller: connections that have entered a scope.

// Helpers of tests fail their test by panicking, as the tests themselves may.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::sync::Arc;

use std::io;
use std::thread::JoinHandle;

use common::{Client, Cluster, PATIENCE, batch, until};
use purr_core::ids::{JobId, Run};
use purr_core::job::{Exit, Job, JobState, Tail};
use purr_core::jobenv::job_env;
use purr_core::msg::{
    CtlMsg, ErrorCode, GpuReport, GpuUse, JobEvent, JobSel, NodeMsg, PROTOCOL, Reply, Report,
    Request, SignalScope,
};
use purr_core::news::{NewsFilter, What};
use purr_core::scope::Limits;
use purr_core::spec::{JobKind, JobSpec};
use purr_core::step::{FromStep, Knock};
use purr_core::time::Span;
use purr_core::view::{Answer, HistoryFilter, JobFilter, Query, ScopeFilter};
use purr_net::poll::Waker;
use purr_net::{ClientMsg, Conn, Hello, Listener, Role, ServerMsg, paths};

fn open_scope(client: &mut Client, path: &str) {
    let request = Request::OpenScope {
        path: path.into(),
        limits: Box::new(Limits::default()),
    };
    assert_eq!(client.request(request), Reply::Failed(Vec::new()), "{path}");
}

fn enter(path: &str) -> ClientMsg {
    ClientMsg::Enter {
        scope: path.into(),
        job: None,
    }
}

/// A connection that has entered the scope.
fn confined(cluster: &Cluster, path: &str) -> Client {
    let mut client = cluster.client();
    client.send(&enter(path));
    assert!(matches!(client.recv(), ServerMsg::Done(Ok(()))), "{path}");
    client
}

fn in_scope(name: &str, path: &str) -> JobSpec {
    JobSpec {
        scope: Some(path.into()),
        ..batch(name)
    }
}

/// The jobs that a listing of the queue shows, by name.
fn listed(client: &mut Client) -> Vec<String> {
    let answer = client.query(Query::Jobs(JobFilter::default()));
    let Answer::Jobs(view) = answer else {
        panic!("expected jobs, got {answer:?}");
    };
    names(&view.jobs)
}

fn names(jobs: &[Arc<Job>]) -> Vec<String> {
    let mut names: Vec<String> = jobs.iter().map(|j| j.spec.name.clone()).collect();
    names.sort();
    names
}

fn refused(client: &mut Client) -> ErrorCode {
    match client.recv() {
        ServerMsg::Reply(Reply::Refused(e)) => e.code,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn cancel(job: JobId) -> Request {
    Request::Cancel {
        jobs: vec![JobSel::job(job)],
        signal: None,
        scope: SignalScope::default(),
    }
}

/// Scopes `a`, `a/b` and `c` with a job in each, and one outside of any.
fn some_scopes(cluster: &Cluster) -> (Client, [JobId; 4]) {
    let mut client = cluster.client();
    for path in ["a", "a/b", "c"] {
        open_scope(&mut client, path);
    }
    let jobs = [
        in_scope("in-a", "a"),
        in_scope("in-b", "a/b"),
        in_scope("in-c", "c"),
        batch("outside"),
    ];
    let ids = jobs.map(|spec| client.queue_job(spec));
    (client, ids)
}

#[test]
fn after_a_refused_entry_nothing_is_carried_out() {
    let cluster = Cluster::start();
    let mut boss = cluster.client();
    let job = boss.queue_job(batch("precious"));
    let mut late = cluster.client();
    // All in one write, as a command that does not wait would send it.
    late.conn.queue(&enter("never-opened"));
    late.conn.queue(&ClientMsg::Request(cancel(job)));
    late.conn.queue(&ClientMsg::Submit {
        spec: Box::new(batch("stray")),
        script: Some(b"#!/bin/sh\n".to_vec()),
        env: Vec::new(),
        test: false,
        strict: false,
    });
    late.conn
        .queue(&ClientMsg::Query(Query::Jobs(JobFilter::default())));
    late.conn.queue(&enter("never-opened"));
    late.send(&ClientMsg::Query(Query::News(NewsFilter::default())));
    for _ in 0..6 {
        assert_eq!(refused(&mut late), ErrorCode::ScopeUnknown);
    }
    late.send(&ClientMsg::Shutdown);
    assert!(matches!(late.recv(), ServerMsg::Done(Err(_))));
    assert_eq!(listed(&mut boss), ["precious"]);
    assert_eq!(boss.job(job).state, JobState::Pending);

    // One that was in a scope before it was refused is still gone once it closes.
    open_scope(&mut boss, "s");
    let mut deeper = confined(&cluster, "s");
    deeper.send(&enter("s/never-opened"));
    assert_eq!(refused(&mut deeper), ErrorCode::ScopeUnknown);
    drop(deeper);
    until("nobody is there any more", || {
        (!attended(&mut boss)).then_some(())
    });
}

/// Whether somebody is in the first scope.
fn attended(client: &mut Client) -> bool {
    let Answer::Scopes(_, scopes) = client.query(Query::Scopes(ScopeFilter::default())) else {
        panic!("scopes");
    };
    scopes[0].attended
}

#[test]
fn what_is_in_a_scope_is_bounded_even_if_its_user_is_not() {
    let cluster = Cluster::start();
    let mut boss = cluster.client();
    open_scope(&mut boss, "s");
    let news = ClientMsg::Query(Query::News(NewsFilter::default()));
    let follow = |mut client: Client| {
        client.send(&news);
        let answer = client.recv();
        (client, answer)
    };
    let followers: Vec<Client> = (0..64)
        .map(|_| {
            let (client, answer) = follow(confined(&cluster, "s"));
            assert!(matches!(answer, ServerMsg::Answer(Answer::News(_))));
            client
        })
        .collect();
    let (_, answer) = follow(confined(&cluster, "s"));
    let ServerMsg::Reply(Reply::Refused(why)) = answer else {
        panic!("{answer:?}");
    };
    assert_eq!(why.code, ErrorCode::Invalid);
    drop(followers);
}

#[test]
fn a_connection_in_a_scope_sees_and_touches_only_what_is_in_it() {
    let cluster = Cluster::start();
    let (mut boss, [in_a, in_b, in_c, outside]) = some_scopes(&cluster);
    let mut agent = confined(&cluster, "a");
    assert_eq!(listed(&mut agent), ["in-a", "in-b"]);
    assert_eq!(agent.jobs(in_c), Vec::new());
    assert_eq!(agent.jobs(outside), Vec::new());
    for hidden in [in_c, outside] {
        let why = agent.query(Query::Explain(hidden));
        let nothing = matches!(&why, Answer::Explained(parts) if parts.is_empty());
        assert!(nothing, "{hidden:?}: {why:?}");
        let script = agent.query(Query::Script(hidden));
        assert!(matches!(script, Answer::Script(None)), "{script:?}");
        let reply = agent.request(cancel(hidden));
        let Reply::Failed(errors) = reply else {
            panic!("{reply:?}");
        };
        assert_eq!(errors.len(), 1);
    }
    let Answer::Script(Some(_)) = agent.query(Query::Script(in_b)) else {
        panic!("the script of a job in the scope is there");
    };
    let filter = JobFilter {
        scope: Some("a/b".into()),
        ..JobFilter::default()
    };
    let Answer::Jobs(view) = agent.query(Query::Jobs(filter)) else {
        panic!("jobs");
    };
    assert_eq!(names(&view.jobs), ["in-b"]);
    let Answer::Scopes(_, scopes) = agent.query(Query::Scopes(ScopeFilter::default())) else {
        panic!("scopes");
    };
    let paths: Vec<&str> = scopes.iter().map(|s| s.path.as_str()).collect();
    assert_eq!(paths, ["a", "a/b"]);
    // It is no operator, though its user is one.
    agent.send(&ClientMsg::Reconfigure);
    assert!(matches!(agent.recv(), ServerMsg::Done(Err(_))));
    agent.send(&ClientMsg::ResetStats);
    assert!(matches!(agent.recv(), ServerMsg::Done(Err(_))));
    // A submission without a scope goes into the one it is in, and nowhere else.
    let own = agent.queue_job(batch("own"));
    assert_eq!(boss.job(own).spec.scope.as_deref(), Some("a"));
    let reply = agent.submit(in_scope("away", "c"));
    assert!(matches!(reply, Reply::Refused(_)), "{reply:?}");
    assert_eq!(boss.job(in_a).state, JobState::Pending);
}

#[test]
fn history_and_news_keep_to_the_scope() {
    let cluster = Cluster::start();
    let (mut boss, ids) = some_scopes(&cluster);
    let mut follower = confined(&cluster, "a");
    follower.send(&ClientMsg::Query(Query::News(NewsFilter::default())));
    assert!(matches!(
        follower.recv(),
        ServerMsg::Answer(Answer::News(_))
    ));
    let mut finished = ids;
    finished.reverse();
    for id in finished {
        assert_eq!(boss.request(cancel(id)), Reply::Failed(Vec::new()));
    }
    // Heard of are only the two of its scope.
    let mut heard = Vec::new();
    until("both ends are told", || {
        let ServerMsg::Answer(Answer::News(view)) = follower.recv() else {
            panic!("news");
        };
        for news in view.news {
            match news.what {
                What::Job { id, .. } => heard.push(id),
                other => panic!("{other:?}"),
            }
        }
        heard.dedup();
        (heard.len() >= 2).then_some(())
    });
    heard.sort();
    heard.dedup();
    assert_eq!(heard, [ids[0], ids[1]]);

    let mut agent = confined(&cluster, "a");
    let all = HistoryFilter::default;
    let found = agent.history(all());
    assert_eq!(names(&found), ["in-a", "in-b"]);
    let by_scope = |path: &str| HistoryFilter {
        scope: Some(path.into()),
        ..all()
    };
    assert_eq!(names(&agent.history(by_scope("a/b"))), ["in-b"]);
    assert_eq!(names(&agent.history(by_scope("c"))), [""; 0]);
    assert_eq!(names(&boss.history(by_scope("c"))), ["in-c"]);
    let by_id = HistoryFilter {
        jobs: vec![JobSel::job(ids[2])],
        ..all()
    };
    assert_eq!(names(&agent.history(by_id)), [""; 0]);
}

#[test]
fn a_job_with_a_key_is_there_for_all_scopes_of_its_user() {
    let cluster = Cluster::start();
    let (mut boss, _) = some_scopes(&cluster);
    let keyed = JobSpec {
        key: Some("commit-1f3a".into()),
        ..in_scope("keyed", "c")
    };
    let job = boss.queue_job(keyed);
    let mut agent = confined(&cluster, "a");
    assert_eq!(listed(&mut agent), ["in-a", "in-b"]);
    assert_eq!(names(&agent.jobs(job)), ["keyed"]);
    let reply = agent.request(Request::Watch(job));
    assert!(
        matches!(reply, Reply::Event(JobEvent::Waiting(_))),
        "{reply:?}"
    );
    // It may look and wait, not touch.
    let reply = agent.request(cancel(job));
    let Reply::Failed(errors) = reply else {
        panic!("{reply:?}");
    };
    assert_eq!(errors.len(), 1);
    // Once it is over, its record in the history is there for them by id too.
    let mut other = confined(&cluster, "a");
    assert_eq!(boss.request(cancel(job)), Reply::Failed(Vec::new()));
    let by_id = HistoryFilter {
        jobs: vec![JobSel::job(job)],
        ..HistoryFilter::default()
    };
    assert_eq!(names(&other.history(by_id)), ["keyed"]);
    let all = other.history(HistoryFilter::default());
    assert_eq!(names(&all), ["in-a", "in-b"]);
}

#[test]
fn the_end_of_an_output_comes_with_a_job_asked_for_by_id() {
    let cluster = Cluster::start();
    let mut node = cluster.node();
    let mut client = cluster.client();
    let spec = JobSpec {
        tail: 1024,
        ..batch("noisy")
    };
    let job = client.queue_job(spec);
    let launch = node.launch();
    let run: Run = launch.info.run;
    let report = Report {
        run,
        exit: Exit { code: 3, signal: 0 },
        tail: Some(Tail {
            text: b"the last line\n".to_vec(),
            bytes: 14,
        }),
        ..Report::default()
    };
    node.conn.send(&NodeMsg::Report(Box::new(report))).unwrap();
    let tail = |job: &Job| job.tail.as_ref().map(|t| t.text.clone());
    let ended = until("the job is over", || {
        let found = client.job(job);
        found.state.is_final().then_some(found)
    });
    assert_eq!(tail(&ended), Some(b"the last line\n".to_vec()));
    let Answer::Jobs(view) = client.query(Query::Jobs(JobFilter::default())) else {
        panic!("jobs");
    };
    assert_eq!(view.jobs.len(), 1);
    assert_eq!(tail(&view.jobs[0]), None, "a listing carries no outputs");
    let by_id = HistoryFilter {
        jobs: vec![JobSel::job(job)],
        ..HistoryFilter::default()
    };
    let found = client.history(by_id);
    assert_eq!(tail(&found[0]), Some(b"the last line\n".to_vec()));
    assert_eq!(tail(&client.history(HistoryFilter::default())[0]), None);
}

#[test]
fn who_only_holds_a_scope_open_is_sent_away_when_it_ends() {
    let cluster = Cluster::start();
    let mut boss = cluster.client();
    for path in ["v", "v/child", "other"] {
        open_scope(&mut boss, path);
    }
    let mut holders = [confined(&cluster, "v"), confined(&cluster, "v/child")];
    let mut asked = confined(&cluster, "v");
    asked.ping();
    let mut elsewhere = confined(&cluster, "other");
    let ended = boss.request(Request::EndScope("v".into()));
    assert_eq!(ended, Reply::Failed(Vec::new()));
    for holder in &mut holders {
        assert!(holder.conn.recv::<ServerMsg>().unwrap().is_none());
    }
    asked.ping();
    elsewhere.ping();
}

#[test]
fn counters_start_anew_when_asked() {
    let cluster = Cluster::start();
    let mut client = cluster.client();
    client.queue_job(batch("counted"));
    let stats = |client: &mut Client| match client.query(Query::Stats) {
        Answer::Stats(stats) => stats,
        other => panic!("{other:?}"),
    };
    let before = stats(&mut client);
    assert_eq!(before.submitted, 1);
    client.send(&ClientMsg::ResetStats);
    assert!(matches!(client.recv(), ServerMsg::Done(Ok(()))));
    let after = stats(&mut client);
    assert_eq!(after.submitted, 0);
    assert!(after.started >= before.now);
    assert_eq!(after.pending, 1);
    client.queue_job(batch("again"));
    assert_eq!(stats(&mut client).submitted, 1);
}

#[test]
fn what_agent_options_may_hold_is_bounded() {
    let cluster = Cluster::start();
    let mut client = cluster.client();
    let label = |name: &str, value: String| (name.to_owned(), value);
    let bad = [
        JobSpec {
            key: Some(String::new()),
            ..batch("empty key")
        },
        JobSpec {
            key: Some("k".repeat(257)),
            ..batch("long key")
        },
        JobSpec {
            key: Some("a\nb".into()),
            ..batch("a key over two lines")
        },
        JobSpec {
            labels: (0..33)
                .map(|i| label(&format!("l{i}"), "v".into()))
                .collect(),
            ..batch("labels")
        },
        JobSpec {
            labels: vec![label("a=b", "v".into())],
            ..batch("label name")
        },
        JobSpec {
            labels: vec![label("a", "v".repeat(1025))],
            ..batch("label value")
        },
        JobSpec {
            tail: (64 << 10) + 1,
            ..batch("tail")
        },
        JobSpec {
            tied: true,
            kind: JobKind::Run,
            argv: vec!["true".into()],
            ..batch("tied run")
        },
        in_scope("long scope", &"s".repeat(2000)),
    ];
    for spec in bad {
        let name = spec.name.clone();
        let reply = client.submit(spec);
        let Reply::Refused(e) = reply else {
            panic!("{name}: {reply:?}");
        };
        assert_eq!(e.code, ErrorCode::Invalid, "{name}: {e:?}");
    }
    let good = JobSpec {
        key: Some("k".repeat(256)),
        labels: (0..32)
            .map(|i| label(&format!("l{i}"), "v".repeat(1024)))
            .collect(),
        tail: 64 << 10,
        ..batch("at the limits")
    };
    client.queue_job(good);
    // Nor can a path be long in a question or a change, and a long one is not quoted back.
    let long = "s".repeat(1 << 20);
    let filter = JobFilter {
        scope: Some(long.clone()),
        ..JobFilter::default()
    };
    client.send(&ClientMsg::Query(Query::Jobs(filter)));
    assert_eq!(refused(&mut client), ErrorCode::Invalid);
    let reply = client.request(Request::EndScope(long.clone()));
    let Reply::Refused(e) = reply else {
        panic!("{reply:?}");
    };
    assert!(format!("{e:?}").len() < 200);
    let mut late = cluster.client();
    late.send(&enter(&long));
    let ServerMsg::Reply(Reply::Refused(e)) = late.recv() else {
        panic!("refused");
    };
    assert!(format!("{e:?}").len() < 200);
    late.send(&ClientMsg::Query(Query::Ping));
    assert_eq!(refused(&mut late), ErrorCode::Invalid);
}

/// The kinds of connections an agent uses, in turns, on the one controller.
#[test]
fn many_short_connections_leave_nothing_behind() {
    let cluster = Cluster::start();
    let mut boss = cluster.client();
    open_scope(&mut boss, "swarm");
    for i in 0..300 {
        let mut client = confined(&cluster, "swarm");
        if i % 3 == 0 {
            client.queue_job(batch("tiny"));
        } else {
            client.ping();
        }
    }
    let Answer::Scopes(_, scopes) = boss.query(Query::Scopes(ScopeFilter::default())) else {
        panic!("scopes");
    };
    assert_eq!(scopes.len(), 1);
    until("nobody is there any more", || {
        (!attended(&mut boss)).then_some(())
    });
}

/// A gate into `scope`, in a directory of its own, stopped when dropped.
struct Gate {
    dir: tempfile::TempDir,
    stop: Waker,
    thread: Option<JoinHandle<io::Result<()>>>,
}

impl Gate {
    fn open(cluster: &Cluster, scope: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let listener = Listener::bind(&dir.path().join("ctl.sock"), 0o600).unwrap();
        let stop = Waker::new().unwrap();
        let controller = paths::controller(&cluster.run_dir());
        let (scope, stopped) = (scope.to_owned(), stop.clone());
        let thread = std::thread::spawn(move || {
            purr_net::gate::serve(listener, controller, scope, None, stopped)
        });
        Self {
            dir,
            stop,
            thread: Some(thread),
        }
    }

    fn client(&self) -> Client {
        Client::connect(self.dir.path())
    }

    /// A connection that says it is `role`, in this version of the protocol or another.
    fn knock(&self, protocol: u32, role: Role) -> Conn {
        let mut conn = Conn::connect(&paths::controller(self.dir.path())).unwrap();
        conn.stream().set_read_timeout(Some(PATIENCE)).unwrap();
        conn.queue(&Hello { protocol, role });
        conn
    }

    fn close(&mut self) {
        if let Some(thread) = self.thread.take() {
            self.stop.wake();
            thread.join().unwrap().unwrap();
        }
    }
}

impl Drop for Gate {
    fn drop(&mut self) {
        self.close();
    }
}

#[test]
fn through_a_gate_only_its_scope_is_reached() {
    let cluster = Cluster::start();
    let (mut boss, [_, _, in_c, _]) = some_scopes(&cluster);
    let mut gate = Gate::open(&cluster, "a");
    let mut agent = gate.client();
    assert_eq!(listed(&mut agent), ["in-a", "in-b"]);
    let reply = agent.request(cancel(in_c));
    assert!(
        matches!(&reply, Reply::Failed(e) if e.len() == 1),
        "{reply:?}"
    );
    let own = agent.queue_job(batch("through"));
    assert_eq!(boss.job(own).spec.scope.as_deref(), Some("a"));
    // Further in, but not elsewhere.
    let mut deeper = gate.client();
    deeper.send(&enter("a/b"));
    assert!(matches!(deeper.recv(), ServerMsg::Done(Ok(()))));
    assert_eq!(listed(&mut deeper), ["in-b"]);
    let mut away = gate.client();
    away.send(&enter("c"));
    assert_eq!(refused(&mut away), ErrorCode::AccessDenied);
    gate.close();
    assert!(agent.conn.recv::<ServerMsg>().unwrap().is_none(), "closed");
}

#[test]
fn a_gate_lets_only_plain_clients_through() {
    let cluster = Cluster::start();
    let gate = Gate::open(&cluster, "never-opened");
    // What the controller refuses, it refuses in its own words.
    let mut client = gate.client();
    client.send(&ClientMsg::Query(Query::Ping));
    assert_eq!(refused(&mut client), ErrorCode::ScopeUnknown);
    // `srun` is told why it cannot run here, a node daemon nothing.
    let mut srun = gate.knock(PROTOCOL, Role::Step);
    srun.queue("n1");
    let run = Run {
        job: JobId(1),
        attempt: 0,
    };
    srun.send(&Knock::Attach(run)).unwrap();
    let answer = srun.recv::<FromStep>().unwrap();
    let said = matches!(&answer, Some(FromStep::Refused(why)) if why.starts_with("srun cannot"));
    assert!(said, "{answer:?}");
    let mut node = gate.knock(PROTOCOL, Role::Node);
    node.flush().unwrap();
    assert!(node.recv::<CtlMsg>().unwrap().is_none());
    let mut newer = gate.knock(PROTOCOL + 1, Role::Client);
    newer.flush().unwrap();
    let answer = newer.recv::<ServerMsg>().unwrap();
    let told = matches!(
        answer,
        Some(ServerMsg::WrongVersion {
            protocol: PROTOCOL,
            ..
        })
    );
    assert!(told, "{answer:?}");
}

#[test]
fn a_job_is_told_its_scope_whoever_submitted_it() {
    let cluster = Cluster::start();
    let mut node = cluster.node();
    let mut boss = cluster.client();
    open_scope(&mut boss, "a");
    // A client that says nothing of a scope, as one behind a gate may.
    let mut agent = confined(&cluster, "a");
    agent.queue_job(batch("nested"));
    let launch = node.launch();
    let env = job_env(&launch.info, Some(0));
    let scope = env.iter().find(|(name, _)| name == "PURR_SCOPE");
    assert_eq!(scope.map(|(_, value)| value.as_str()), Some("a"));
}

#[test]
fn a_confined_view_of_the_cluster_names_only_its_own_gpu_users() {
    let cluster = Cluster::start();
    let mut node = cluster.node();
    let (mut boss, [in_a, _, in_c, _]) = some_scopes(&cluster);
    let user = |job| GpuUse {
        run: Run { job, attempt: 0 },
        memory: Vec::new(),
        busy: 0,
        idle: Span(0),
        frozen: false,
    };
    let report = GpuReport {
        devices: Vec::new(),
        runs: vec![user(in_a), user(in_c)],
    };
    node.conn.send(&NodeMsg::Gpus(Box::new(report))).unwrap();
    let users = |client: &mut Client| {
        let Answer::Cluster(view) = client.query(Query::Cluster) else {
            panic!("the cluster");
        };
        let report = view.nodes[0].gpus.as_ref()?;
        Some(report.runs.iter().map(|r| r.run.job).collect::<Vec<_>>())
    };
    until("the report is in", || {
        (users(&mut boss)? == [in_a, in_c]).then_some(())
    });
    assert_eq!(users(&mut confined(&cluster, "a")), Some(vec![in_a]));
}
