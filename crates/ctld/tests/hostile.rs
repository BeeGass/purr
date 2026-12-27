//! Input that is built to hurt. A test of its own binary: a stack overflow would take the
//! whole process down.

// Helpers of tests fail their test by panicking, as the tests themselves may.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use common::{Client, Cluster, PATIENCE, batch, until, vouched};
use purr_core::ids::JobId;
use purr_core::msg::{
    ErrorCode, JobChange, JobSel, PROTOCOL, Reply, Request, ReserveSpec, SignalScope,
};
use purr_core::news::NewsFilter;
use purr_core::spec::{
    ArraySpec, Constraint, DepJob, DepTerm, Dependency, JobKind, JobSpec, TaskRange,
};
use purr_core::view::{JobFilter, Query};
use purr_net::{ClientMsg, Conn, Hello, Role, ServerMsg, paths};

#[test]
fn a_deeply_nested_request_does_not_bring_the_controller_down() {
    let cluster = Cluster::start();
    let mut spec = batch("deep");
    let has = Constraint::Has("XYZZY".into());
    spec.res.constraint = Some(Constraint::Not(Box::new(has)));
    let mut plain = Vec::new();
    purr_net::encode(
        &ClientMsg::Submit {
            spec: Box::new(spec),
            script: Some(Vec::new()),
            env: Vec::new(),
            test: false,
            strict: false,
        },
        &mut plain,
    );
    // Repeat the one byte that says "not" a few million times.
    let not = plain
        .windows(7)
        .position(|w| w == [3, 0, 5, b'X', b'Y', b'Z', b'Z'])
        .unwrap();
    let mut body = plain[4..not].to_vec();
    body.resize(body.len() + 4_000_000, 3);
    body.extend_from_slice(&plain[not + 1..]);

    let mut stream = UnixStream::connect(paths::controller(&cluster.run_dir())).unwrap();
    stream.set_read_timeout(Some(PATIENCE)).unwrap();
    let mut bytes = Vec::new();
    purr_net::encode(
        &Hello {
            protocol: PROTOCOL,
            role: Role::Client,
        },
        &mut bytes,
    );
    bytes.extend_from_slice(&u32::try_from(body.len()).unwrap().to_le_bytes());
    bytes.extend_from_slice(&body);
    // The controller may hang up before it has all of it.
    let _ = stream.write_all(&bytes);
    let _ = purr_net::Conn::new(stream).recv::<ServerMsg>();
    cluster.client().ping();
}

#[test]
fn who_does_not_say_what_they_want_is_sent_away() {
    let cluster = Cluster::start();
    let mut client = cluster.client();
    client.ping();
    let open = |bytes: &[u8]| {
        let mut stream = UnixStream::connect(paths::controller(&cluster.run_dir())).unwrap();
        stream.write_all(bytes).unwrap();
        stream.set_read_timeout(Some(2 * PATIENCE)).unwrap();
        stream
    };
    let mut hello = Vec::new();
    let role = Role::Node;
    purr_net::encode(
        &Hello {
            protocol: PROTOCOL,
            role,
        },
        &mut hello,
    );
    // One says nothing, one stops in the middle of a word, and one does not say its name.
    let mut vague = [open(&[]), open(&hello[..3]), open(&hello)];
    let since = Instant::now();
    for stream in &mut vague {
        assert_eq!(stream.read(&mut [0]).unwrap(), 0, "closed");
    }
    let took = since.elapsed();
    assert!(took > PATIENCE / 2 && took < 2 * PATIENCE, "{took:?}");
    // Who has said it may take their time.
    client.ping();
}

/// What the controller says to a submission with this environment.
fn submit(client: &mut Client, spec: JobSpec, env: &[u8]) -> Reply {
    let script = (spec.kind == JobKind::Batch).then(|| b"#!/bin/sh\n".to_vec());
    client.send(&ClientMsg::Submit {
        spec: Box::new(spec),
        script,
        env: env.to_vec(),
        test: false,
        strict: false,
    });
    client.reply()
}

#[track_caller]
fn refused(reply: Reply, code: ErrorCode) {
    match reply {
        Reply::Refused(e) if e.code == code => {}
        other => panic!("not refused with {code:?}: {other:?}"),
    }
}

/// `tasks` array tasks, held so that nothing runs.
fn array(name: &str, tasks: u32) -> JobSpec {
    let mut spec = batch(name);
    spec.hold = true;
    spec.array = Some(ArraySpec {
        ranges: vec![TaskRange {
            first: 0,
            last: tasks - 1,
            step: 1,
        }],
        max_running: None,
    });
    spec
}

#[test]
fn names_of_reservations_and_their_members_are_bounded() {
    let cluster = Cluster::start();
    let mut client = cluster.client();
    let long = "r".repeat(65);
    let mut spec = batch("reserved");
    spec.res.reservation = Some(long.clone());
    refused(submit(&mut client, spec, b""), ErrorCode::Invalid);
    let change = |name| Request::Update {
        jobs: JobSel::job(JobId(1)),
        changes: vec![JobChange::Reservation(Some(name))],
    };
    let make = |spec| Request::Reserve(Box::new(spec));
    let too_many: Option<Vec<u32>> = Some((0..5000).collect());
    for request in [
        change(long.clone()),
        Request::Unreserve(long.clone()),
        make(ReserveSpec {
            name: Some(long),
            ..ReserveSpec::default()
        }),
        make(ReserveSpec {
            uids: too_many.clone(),
            ..ReserveSpec::default()
        }),
        make(ReserveSpec {
            gids: too_many,
            ..ReserveSpec::default()
        }),
    ] {
        let what = format!("{request:.60?}");
        refused_as(client.request(request), ErrorCode::Invalid, &what);
    }
}

#[track_caller]
fn refused_as(reply: Reply, code: ErrorCode, what: &str) {
    match reply {
        Reply::Refused(e) if e.code == code => {}
        other => panic!("{what}: not refused with {code:?}: {other:?}"),
    }
}

/// A node that cannot start a job is drained, so one that no node could start must not get as
/// far as that: it would be requeued, and drain the next.
#[test]
fn what_no_node_could_start_is_refused() {
    let cluster = Cluster::start();
    let mut node = cluster.node();
    let mut client = cluster.client();
    let bad: [fn(&mut JobSpec); 9] = [
        |s| s.cwd = "/tmp\0".into(),
        |s| s.argv = vec!["a\0b".into()],
        |s| s.argv = vec!["x".repeat(128 << 10)],
        |s| s.stdio.stdout = Some("out\0".into()),
        |s| s.name = "n\0".into(),
        |s| s.comment = Some("c".repeat(128 << 10)),
        |s| s.account = Some("a\0".into()),
        |s| s.kind = JobKind::Run,
        |s| {
            (s.kind, s.argv) = (JobKind::Run, vec![String::new()]);
        },
    ];
    for spoil in bad {
        let mut spec = batch("bad");
        spoil(&mut spec);
        refused(submit(&mut client, spec, b"A=1\0"), ErrorCode::Invalid);
    }
    let mut env = b"BIG=".to_vec();
    env.resize(200 << 10, b'x');
    env.push(0);
    refused(submit(&mut client, batch("env"), &env), ErrorCode::Invalid);
    // Nothing of the kind reached the node, which is still in service.
    let id = client.queue_job(batch("good"));
    assert_eq!(node.launch().info.run.job, id);
}

#[test]
fn what_would_keep_the_controller_busy_without_end_is_refused() {
    let cluster = Cluster::start();
    let mut client = cluster.client();
    let id = client.queue_job(array("many", 1000));
    let hold = |jobs| Request::Hold {
        jobs,
        as_user: false,
    };

    // A thousand tasks, each compared with a thousand ranges, two hundred times over.
    let range = TaskRange {
        first: 0,
        last: 0,
        step: 1,
    };
    let wide = JobSel {
        job: id,
        tasks: Some(vec![range; 1000]),
    };
    refused(
        client.request(hold(vec![wide.clone(); 200])),
        ErrorCode::Invalid,
    );
    assert!(matches!(client.request(hold(vec![wide])), Reply::Failed(f) if f.is_empty()));
    let many = Request::Cancel {
        jobs: vec![JobSel::job(JobId(1)); (1 << 17) + 1],
        signal: None,
        scope: SignalScope::default(),
    };
    refused(client.request(many), ErrorCode::Invalid);
    // An update is kept in every task it names.
    for changes in [
        vec![JobChange::Name("x".repeat(1 << 20))],
        vec![JobChange::Requeue(true); 40],
    ] {
        let jobs = JobSel::job(id);
        refused(
            client.request(Request::Update { jobs, changes }),
            ErrorCode::Invalid,
        );
    }
    assert_eq!(client.job(JobId(id.0 + 1)).spec.name, "many");

    // Conditions said twice are looked at once; so are partitions.
    let mut spec = batch("twice");
    spec.partitions = vec!["main".into(); 60];
    spec.dependency = Some(Dependency {
        all: true,
        terms: vec![DepTerm::Singleton; 5000],
    });
    let twice = client.queue_job(spec);
    let spec = client.job(twice).spec.clone();
    assert_eq!(spec.partitions.len(), 1);
    assert_eq!(spec.dependency.as_ref().map(|d| d.terms.len()), Some(1));

    // Two hundred conditions are fine for one job and not for a thousand.
    let after = |task| {
        DepTerm::AfterAny(DepJob {
            job: id,
            task: Some(task),
        })
    };
    let waits = Dependency {
        all: true,
        terms: (0..200).map(after).collect(),
    };
    let mut one = batch("one");
    one.dependency = Some(waits.clone());
    client.queue_job(one);
    let mut thousand = array("thousand", 1000);
    thousand.dependency = Some(waits);
    refused(submit(&mut client, thousand, b""), ErrorCode::Invalid);

    for query in [
        Query::Jobs(JobFilter {
            uids: vec![0; 10_001],
            ..JobFilter::default()
        }),
        Query::News(NewsFilter {
            jobs: vec![JobSel::job(id); 1025],
            ..NewsFilter::default()
        }),
    ] {
        client.send(&ClientMsg::Query(query));
        refused(client.reply(), ErrorCode::Invalid);
    }
}

/// The tasks of an array repeat what it was submitted with in every listing.
#[test]
fn an_answer_that_no_frame_holds_is_refused_and_not_built() {
    let cluster = Cluster::start();
    let mut client = cluster.client();
    let mut spec = array("wide", 1000);
    spec.argv = vec!["x".repeat(100 << 10); 8];
    let id = client.queue_job(spec);
    let filter = JobFilter {
        jobs: vec![JobSel::job(id)],
        ..JobFilter::default()
    };
    client.send(&ClientMsg::Query(Query::Jobs(filter)));
    refused(client.reply(), ErrorCode::Internal);
    client.ping();
}

#[test]
fn what_one_user_keeps_in_the_queue_is_bounded() {
    let cluster = Cluster::start();
    let own = rustix::process::geteuid().as_raw();
    // A guest matched with the controller's own user is served as that user, but is no operator.
    let mut guest = Client {
        conn: Conn::new(vouched(&cluster, Role::Client, own, true)),
    };
    let wide = |tasks| {
        let mut spec = array("wide", tasks);
        spec.argv = vec!["x".repeat(100 << 10); 2];
        spec
    };
    refused(submit(&mut guest, wide(1000), b""), ErrorCode::TooManyJobs);
    let id = guest.queue_job(wide(500));
    // By now what the user has is counted afresh, from the jobs that are there.
    std::thread::sleep(Duration::from_millis(1100));
    refused(submit(&mut guest, wide(500), b""), ErrorCode::TooManyJobs);
    // What changes add counts too, in every task.
    let grow = Request::Update {
        jobs: JobSel::job(id),
        changes: vec![JobChange::Comment(Some("c".repeat(64 << 10)))],
    };
    refused(guest.request(grow), ErrorCode::TooManyJobs);
    // Who runs the cluster is not bounded.
    cluster.client().queue_job(wide(1000));
}

/// True if the other side has not closed the connection.
fn still_open(stream: &mut UnixStream) -> bool {
    let short = Some(Duration::from_millis(200));
    stream.set_read_timeout(short).unwrap();
    match stream.read(&mut [0]) {
        Ok(n) => n > 0,
        Err(e) => matches!(
            e.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        ),
    }
}

#[test]
fn one_user_cannot_make_the_controller_hold_without_end() {
    let cluster = Cluster::start();
    let other = rustix::process::geteuid().as_raw() + 1;
    // The beginning of a long message, and never the rest.
    let mut start = ((16_u32 << 20) - 1).to_le_bytes().to_vec();
    start.resize(4 + (15 << 20), 0);
    let mut connections: Vec<(UnixStream, bool)> = (0..20)
        .map(|_| {
            let mut stream = vouched(&cluster, Role::Client, other, false);
            stream.set_write_timeout(Some(PATIENCE)).unwrap();
            let sent = stream.write_all(&start).is_ok();
            (stream, sent)
        })
        .collect();
    let open = connections
        .iter_mut()
        .filter_map(|(s, sent)| (*sent && still_open(s)).then_some(()))
        .count();
    // 256 MiB hold seventeen of them.
    assert!((16..=18).contains(&open), "{open} of 20 are open");
    cluster.client().ping();
}

/// A controller takes only so much from one connection in a turn, but all of it in the end.
#[test]
fn what_a_client_sends_before_it_leaves_is_all_taken() {
    let cluster = Cluster::start();
    let mut client = cluster.client();
    let id = client.queue_job(batch("left"));
    let mut bytes = Vec::new();
    let role = Role::Client;
    purr_net::encode(
        &Hello {
            protocol: PROTOCOL,
            role,
        },
        &mut bytes,
    );
    // Requests that change nothing are answered at once, before the rest is taken.
    let nothing = vec![JobSel::job(JobId(999))];
    let nothing = ClientMsg::Request(Request::Release(nothing));
    for _ in 0..3000 {
        purr_net::encode(&nothing, &mut bytes);
    }
    let changes = vec![JobChange::Name("last".into())];
    let jobs = JobSel::job(id);
    purr_net::encode(
        &ClientMsg::Request(Request::Update { jobs, changes }),
        &mut bytes,
    );
    // One that says it will send no more, and one that is gone altogether.
    for leave in [true, false] {
        let mut stream = UnixStream::connect(paths::controller(&cluster.run_dir())).unwrap();
        stream.write_all(&bytes).unwrap();
        if leave {
            stream.shutdown(Shutdown::Write).unwrap();
            until("the last is done", || {
                (client.job(id).spec.name == "last").then_some(())
            });
            let jobs = JobSel::job(id);
            let changes = vec![JobChange::Name("left".into())];
            client.request(Request::Update { jobs, changes });
        } else {
            drop(stream);
            until("the last is done", || {
                (client.job(id).spec.name == "last").then_some(())
            });
        }
    }
}

/// `scancel` with a filter names every task it means by itself, and a queue can be full of
/// them.
#[test]
fn naming_every_task_of_a_full_queue_is_not_too_much() {
    let cluster = Cluster::start();
    let mut client = cluster.client();
    let arrays: Vec<JobId> = (0..10)
        .map(|_| client.queue_job(array("full", 1000)))
        .collect();
    let task = |job, task| JobSel {
        job,
        tasks: Some(vec![TaskRange {
            first: task,
            last: task,
            step: 1,
        }]),
    };
    let jobs = arrays
        .iter()
        .flat_map(|&job| (0..1000).map(move |i| task(job, i)))
        .collect();
    let cancel = Request::Cancel {
        jobs,
        signal: None,
        scope: SignalScope::default(),
    };
    assert!(matches!(client.request(cancel), Reply::Failed(f) if f.is_empty()));
}
