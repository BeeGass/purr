//! The controller from outside: real sockets, a scripted node and scripted clients. Jobs from
//! submission to history, and what the controller does with its clients.

// Helpers of tests fail their test by panicking, as the tests themselves may.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use common::{Client, Cluster, Node, PATIENCE, all_history, batch, refusal, until, vouched};
use purr_core::ids::JobId;
use purr_core::job::{JobState, NodeEnd};
use purr_core::msg::{
    CtlMsg, ErrorCode, JobEvent, NodeMsg, NodeTarget, PROTOCOL, Reply, Report, Request,
};
use purr_core::spec::{JobKind, JobSpec};
use purr_core::time::Span;
use purr_core::view::{Answer, Query};
use purr_net::{ClientMsg, ControlOperation, Hello, Role, ServerMsg, paths};

#[test]
fn a_waiting_job_is_explained() {
    let cluster = Cluster::start();
    let _node = cluster.node();
    let mut client = cluster.client();
    let whole_node = || {
        let mut spec = batch("whole");
        spec.res.exclusive = true;
        spec.limit = Some(Span::from_mins(10));
        spec
    };
    let first = client.queue_job(whole_node());
    let second = client.queue_job(whole_node());
    let Answer::Explained(why) = client.query(Query::Explain(second)) else {
        panic!("an explanation");
    };
    assert_eq!(why.len(), 1);
    assert_eq!(why[0].after, [first]);
    assert!(why[0].start.is_some());
    // Nothing to explain about a job that runs.
    assert!(matches!(client.query(Query::Explain(first)), Answer::Explained(e) if e.is_empty()));
}

/// Waits until a job has been dropped from memory, which takes a few seconds: the core
/// drops finished jobs in batches.
#[test]
fn a_job_dropped_from_memory_stays_in_the_history() {
    let cluster = Cluster::with(|s| s.cluster.params.min_job_age = Span::from_secs(1));
    let mut node = cluster.node();
    let mut client = cluster.client();
    let id = client.queue_job(batch("short-lived"));
    let run = node.launch().info.run;
    node.report(run, 0);
    until("the job is dropped", || {
        client.jobs(id).is_empty().then_some(())
    });
    let records = client.history(all_history());
    assert_eq!(records.len(), 1);
    assert_eq!((records[0].id, records[0].state), (id, JobState::Completed));
}

#[test]
fn what_a_refused_submission_stored_is_written_out() {
    let cluster = Cluster::start();
    let mut client = cluster.client();
    let spec = JobSpec {
        partitions: vec!["nowhere".into()],
        ..batch("refused")
    };
    client.send(&ClientMsg::Submit {
        spec: Box::new(spec),
        script: Some(vec![b'#'; 1 << 20]),
        env: Vec::new(),
        test: false,
        strict: false,
    });
    assert!(matches!(client.reply(), Reply::Refused(_)));
    until("the script has left memory for the log", || {
        let Answer::Stats(stats) = client.query(Query::Stats) else {
            panic!("stats");
        };
        (stats.log[1] > 1 << 20).then_some(())
    });
}

#[test]
fn a_job_goes_from_submission_to_history() {
    let cluster = Cluster::start();
    let mut node = cluster.node();
    let mut client = cluster.client();
    let id = client.queue_job(batch("first"));

    let launch = node.launch();
    assert_eq!(launch.info.run.job, id);
    assert_eq!(launch.script.as_deref(), Some(&b"#!/bin/sh\ntrue\n"[..]));
    assert_eq!(launch.env, b"A=1\0");
    assert_eq!(client.job(id).state, JobState::Running);

    let mut watcher = cluster.client();
    let Reply::Event(JobEvent::Started(info)) = watcher.request(Request::Watch(id)) else {
        panic!("the job is running");
    };
    assert_eq!(info.run, launch.info.run);

    node.report(launch.info.run, 3);
    let CtlMsg::Confirm(run) = node.recv() else {
        panic!("the report is confirmed");
    };
    assert_eq!(run, launch.info.run);
    let Reply::Event(JobEvent::Finished(job)) = watcher.reply() else {
        panic!("the watcher hears of the end");
    };
    assert_eq!((job.state, job.exit.code), (JobState::Failed, 3));

    // Whoever heard of the end sees it, in memory and in the history, and once.
    assert_eq!(watcher.job(id).state, JobState::Failed);
    let records = watcher.history(all_history());
    assert_eq!(records.len(), 1);
    assert_eq!((records[0].id, records[0].state), (id, JobState::Failed));

    let Answer::Stats(stats) = client.query(Query::Stats) else {
        panic!("stats");
    };
    assert_eq!(
        (stats.submitted, stats.started_jobs, stats.finished),
        (1, 1, 1)
    );
    assert!(stats.rss_kb > 0);
}

#[test]
fn an_interactive_job_ends_with_its_client() {
    let cluster = Cluster::start();
    let mut node = cluster.node();
    let mut client = cluster.client();
    let spec = JobSpec {
        kind: JobKind::Run,
        argv: vec!["true".into()],
        ..batch("interactive")
    };
    let id = client.queue_job(spec);
    let Reply::Event(JobEvent::Started(info)) = client.reply() else {
        panic!("it starts at once");
    };
    assert_eq!(node.launch().info.run, info.run);

    drop(client);
    let CtlMsg::End { run, .. } = node.recv() else {
        panic!("the node is told to end it");
    };
    assert_eq!(run.job, id);
    let report = Report {
        run,
        end: NodeEnd::ClientGone,
        ..Report::default()
    };
    let report = NodeMsg::Report(Box::new(report));
    node.conn.send(&report).unwrap();
    let mut client = cluster.client();
    until("the job is cancelled", || {
        (client.job(id).state == JobState::Cancelled).then_some(())
    });
}

#[test]
fn answers_come_in_the_order_of_the_questions() {
    let cluster = Cluster::start();
    let mut client = cluster.client();
    let script = Some(b"#!/bin/sh\n".to_vec());
    for round in 0..3 {
        client.conn.queue(&ClientMsg::Query(Query::Ping));
        client.conn.queue(&ClientMsg::Submit {
            spec: Box::new(batch(&format!("job{round}"))),
            script: script.clone(),
            env: Vec::new(),
            test: false,
            strict: false,
        });
        client
            .conn
            .queue(&ClientMsg::Query(Query::History(all_history())));
        client
            .conn
            .queue(&ClientMsg::Request(Request::Release(Vec::new())));
        client.conn.queue(&ClientMsg::Query(Query::Cluster));
    }
    client.conn.flush().unwrap();
    for round in 0..3 {
        assert!(
            matches!(client.recv(), ServerMsg::Answer(Answer::Pong { .. })),
            "{round}"
        );
        assert!(
            matches!(client.recv(), ServerMsg::Reply(Reply::Submitted { .. })),
            "{round}"
        );
        assert!(
            matches!(client.recv(), ServerMsg::Answer(Answer::History(_))),
            "{round}"
        );
        assert!(
            matches!(client.recv(), ServerMsg::Reply(Reply::Failed(_))),
            "{round}"
        );
        assert!(
            matches!(client.recv(), ServerMsg::Answer(Answer::Cluster(_))),
            "{round}"
        );
    }
}

#[test]
fn a_client_that_never_reads_is_dropped_and_others_are_served() {
    let cluster = Cluster::start();
    let socket = paths::controller(&cluster.run_dir());
    let flood = std::thread::spawn(move || {
        let mut stream = UnixStream::connect(socket).unwrap();
        stream.set_write_timeout(Some(PATIENCE)).unwrap();
        let mut bytes = Vec::new();
        let hello = Hello {
            protocol: PROTOCOL,
            role: Role::Client,
        };
        purr_net::encode(&hello, &mut bytes);
        stream.write_all(&bytes).unwrap();
        bytes.clear();
        for _ in 0..10_000 {
            purr_net::encode(&ClientMsg::Query(Query::Config), &mut bytes);
        }
        // Ends when the controller hangs up.
        let started = Instant::now();
        while stream.write_all(&bytes).is_ok() {
            assert!(started.elapsed() < PATIENCE * 3, "never dropped");
        }
    });
    let mut client = cluster.client();
    let mut slowest = Duration::ZERO;
    while !flood.is_finished() {
        let asked = Instant::now();
        client.ping();
        slowest = slowest.max(asked.elapsed());
        std::thread::sleep(Duration::from_millis(2));
    }
    flood.join().unwrap();
    assert!(slowest < Duration::from_secs(1), "{slowest:?}");
}

#[test]
fn two_hundred_clients_are_served_at_once() {
    let cluster = Cluster::start();
    let run_dir = cluster.run_dir();
    let clients: Vec<_> = (0..200)
        .map(|i| {
            let run_dir = run_dir.clone();
            std::thread::spawn(move || {
                let mut client = Client::connect(&run_dir);
                let id = client.queue_job(batch(&format!("c{i}")));
                assert_eq!(client.job(id).spec.name, format!("c{i}"));
                id
            })
        })
        .collect();
    let mut ids: Vec<JobId> = clients.into_iter().map(|c| c.join().unwrap()).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), 200);
}

fn answer(stream: UnixStream, message: &ClientMsg) -> ServerMsg {
    let mut conn = purr_net::Conn::new(stream);
    conn.send(message).unwrap();
    conn.recv().unwrap().expect("closed")
}

#[test]
fn strangers_and_guests_get_no_more_than_their_due() {
    let cluster = Cluster::start();
    let own = rustix::process::geteuid().as_raw();
    let ping = ClientMsg::Query(Query::Ping);
    // Another user, on a daemon that serves only its own; root from another cluster.
    for (uid, guest) in [(own + 1, false), (u32::MAX, true), (0, true)] {
        let stranger = vouched(&cluster, Role::Client, uid, guest);
        assert_eq!(
            refusal(answer(stranger, &ping)),
            ErrorCode::WrongUser,
            "{uid}"
        );
    }
    // A guest matched with the daemon's own user is served as that user, but it is never an
    // operator there.
    let guest = vouched(&cluster, Role::Client, own, true);
    assert!(matches!(
        answer(guest, &ping),
        ServerMsg::Answer(Answer::Pong { .. })
    ));
    for (order, op) in [
        (ClientMsg::Shutdown, ControlOperation::Shutdown),
        (ClientMsg::Reconfigure, ControlOperation::Reconfigure),
        (ClientMsg::ResetStats, ControlOperation::ResetStats),
    ] {
        let guest = vouched(&cluster, Role::Client, own, true);
        assert!(
            matches!(answer(guest, &order), ServerMsg::Done(Err(_))),
            "{order:?}"
        );
        let guest = vouched(&cluster, Role::Client, own, true);
        let reply = answer(guest, &ClientMsg::DetailedControl(op));
        assert_eq!(refusal(reply), ErrorCode::AccessDenied);
    }
    let drain = Request::UpdateNode {
        nodes: vec!["n1".into()],
        state: Some(NodeTarget::Drain),
        reason: Some("guest".into()),
    };
    let guest = vouched(&cluster, Role::Client, own, true);
    assert_eq!(
        refusal(answer(guest, &ClientMsg::Request(drain))),
        ErrorCode::AccessDenied
    );
    // Node daemons are root's or the controller's own, and never another cluster's.
    for (uid, guest) in [(own + 1, false), (own, true)] {
        let mut conn = purr_net::Conn::new(vouched(&cluster, Role::Node, uid, guest));
        let refused = conn.recv::<CtlMsg>().unwrap();
        assert!(matches!(refused, Some(CtlMsg::Refused(_))), "{refused:?}");
    }
}

#[test]
fn old_client_capabilities_end_at_the_documented_subset() {
    let cluster = Cluster::start();
    let mut current = cluster.client();
    let mut task = batch("shared");
    task.hold = true;
    let id = current.queue_job(task);
    for version in 1..PROTOCOL {
        let open = || {
            let mut conn = purr_net::Conn::connect(&paths::controller(&cluster.run_dir())).unwrap();
            conn.stream().set_read_timeout(Some(PATIENCE)).unwrap();
            conn.send(&Hello {
                protocol: version,
                role: Role::Client,
            })
            .unwrap();
            conn
        };
        let mut old = open();
        old.send(&ClientMsg::Query(Query::Jobs(
            purr_core::view::JobFilter::default(),
        )))
        .unwrap();
        let answer = purr_core::format::read_as(version, || old.recv::<ServerMsg>()).unwrap();
        let Some(ServerMsg::Answer(Answer::Jobs(jobs))) = answer else {
            panic!("{answer:?}")
        };
        assert_eq!(jobs.jobs.len(), 1);
        assert_eq!(jobs.jobs[0].id, id);
        for request in [
            ClientMsg::Reconfigure,
            ClientMsg::Shutdown,
            ClientMsg::ResetStats,
            ClientMsg::Token {
                token: "unused".into(),
                user: None,
            },
            ClientMsg::Query(Query::Stats),
        ] {
            let mut denied = open();
            denied.send(&request).unwrap();
            assert!(matches!(
                denied.recv::<ServerMsg>().unwrap(),
                Some(ServerMsg::WrongVersion {
                    protocol: PROTOCOL,
                    ..
                })
            ));
            assert!(denied.recv::<ServerMsg>().unwrap().is_none());
        }
        current.ping();
        assert_eq!(current.job(id).state, JobState::Pending);
    }
}

#[test]
fn other_protocols_and_garbage_are_turned_away() {
    let cluster = Cluster::start();
    let mut conn = purr_net::Conn::connect(&paths::controller(&cluster.run_dir())).unwrap();
    conn.send(&Hello {
        protocol: PROTOCOL + 1,
        role: Role::Client,
    })
    .unwrap();
    let answer = conn.recv::<ServerMsg>().unwrap();
    assert!(
        matches!(answer, Some(ServerMsg::WrongVersion { protocol, .. }) if protocol == PROTOCOL)
    );
    assert!(
        conn.recv::<ServerMsg>().unwrap().is_none(),
        "closed after that"
    );

    let mut stream = UnixStream::connect(paths::controller(&cluster.run_dir())).unwrap();
    stream.set_read_timeout(Some(PATIENCE)).unwrap();
    stream
        .write_all(&[9, 0, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255])
        .unwrap();
    assert_eq!(stream.read(&mut [0; 64]).unwrap(), 0, "closed");
    cluster.client().ping();
}

#[test]
fn structured_orders_change_only_the_authorized_controllers_state() {
    let mut cluster = Cluster::start();
    let mut client = cluster.client();
    client.queue_job(batch("counted"));
    let Answer::Stats(stats) = client.query(Query::Stats) else {
        panic!("stats")
    };
    assert_eq!(stats.submitted, 1);
    client.send(&ClientMsg::DetailedControl(ControlOperation::ResetStats));
    assert!(matches!(client.recv(), ServerMsg::Done(Ok(()))));
    let Answer::Stats(stats) = client.query(Query::Stats) else {
        panic!("stats")
    };
    assert_eq!(stats.submitted, 0);

    cluster.settings.lock().unwrap().cluster.name = "reloaded".into();
    client.send(&ClientMsg::DetailedControl(ControlOperation::Reconfigure));
    assert!(matches!(client.recv(), ServerMsg::Done(Ok(()))));
    let Answer::Pong { cluster: name, .. } = client.query(Query::Ping) else {
        panic!("pong");
    };
    assert_eq!(name, "reloaded");
    client.send(&ClientMsg::DetailedControl(ControlOperation::Shutdown));
    assert!(matches!(client.recv(), ServerMsg::Done(Ok(()))));
    until("the controller has stopped", || {
        cluster.stopped().then_some(())
    });
    cluster.stop();
}

#[test]
fn the_controller_stops_when_told_and_reads_its_configuration_again() {
    let mut cluster = Cluster::start();
    let mut client = cluster.client();
    cluster.settings.lock().unwrap().cluster.name = "renamed".into();
    client.send(&ClientMsg::Reconfigure);
    assert!(matches!(client.recv(), ServerMsg::Done(Ok(()))));
    let Answer::Pong { cluster: name, .. } = client.query(Query::Ping) else {
        panic!("pong");
    };
    assert_eq!(name, "renamed");

    client.send(&ClientMsg::Shutdown);
    assert!(matches!(client.recv(), ServerMsg::Done(Ok(()))));
    until("it has stopped", || cluster.stopped().then_some(()));
    cluster.stop();
    let refused = UnixStream::connect(paths::controller(&cluster.run_dir())).unwrap_err();
    assert_eq!(refused.kind(), std::io::ErrorKind::ConnectionRefused);
}

#[test]
fn nothing_accepted_is_lost_in_a_restart() {
    let mut cluster = Cluster::start();
    let mut client = cluster.client();
    let id = client.queue_job(batch("lasting"));
    cluster.restart();

    // Pending jobs are still there and start when a node comes.
    let mut node = cluster.node();
    let launch = node.launch();
    assert_eq!((launch.info.run.job, launch.info.run.attempt), (id, 0));
    assert_eq!(launch.env, b"A=1\0", "the environment was kept");
    drop(node);
    cluster.restart();

    // A node that runs the job is not told to start it again.
    let mut node = Node::register(&cluster.run_dir(), vec![launch.info.run], Vec::new());
    assert!(node.quiet(Duration::from_millis(200)));
    node.report(launch.info.run, 0);
    assert!(matches!(node.recv(), CtlMsg::Confirm(run) if run == launch.info.run));
    drop(node);
    cluster.restart();

    let mut client = cluster.client();
    assert_eq!(client.job(id).state, JobState::Completed);
    assert_eq!(client.history(all_history()).len(), 1);
    let next = client.queue_job(batch("later"));
    assert!(next > id, "ids are not reused");
}

#[test]
fn a_node_that_never_got_the_order_gets_it_again() {
    let mut cluster = Cluster::start();
    let node = cluster.node();
    let mut client = cluster.client();
    let id = client.queue_job(batch("again"));
    drop(node);
    cluster.restart();
    let mut node = cluster.node();
    assert_eq!(node.launch().info.run.job, id);
}
