//! Real WAL and controller, with a writer paused at the notification of
//! the preceding durable commit. No storage or clock mocks are needed.

use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

use purr_core::cluster::{NodeConfig, PartitionConfig};
use purr_core::job::{EndCause, JobState};
use purr_core::msg::{Hardware, NodeHello, NodeMsg, PROTOCOL, Report, Request};
use purr_core::scope::{Limits, Race};
use purr_core::spec::{JobSpec, MemReq, Resources};
use purr_core::view::{JobFilter, Query};
use purr_net::{ClientMsg, Conn, Hello, Role};

use super::*;

fn connect(server: &mut Server, role: Role) -> (u64, Conn) {
    let (local, remote) = UnixStream::pair().unwrap();
    let token = server.next_peer;
    server.take_in(Endpoint::new(local).unwrap());
    let mut client = Conn::new(remote);
    client
        .stream()
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    client.queue(&Hello {
        protocol: PROTOCOL,
        role,
    });
    (token, client)
}

fn send(server: &mut Server, token: u64) {
    server.turn(&[Ready {
        token,
        readable: true,
        writable: false,
    }]);
}

fn sync(server: &mut Server) {
    let end = Instant::now() + Duration::from_secs(5);
    while server.store.durable() < server.committed {
        assert!(Instant::now() < end, "writer stalled");
        std::thread::sleep(Duration::from_millis(1));
    }
    server.turn(&[]);
}

#[test]
fn a_blocked_writer_fences_the_winner_and_all_readers_without_delaying_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let options = Options {
        run_dir: dir.path().join("run"),
        commands: dir.path().join("commands"),
        state_dir: dir.path().join("store"),
        node: None,
        tunnel: None,
        port: None,
    };
    let mut settings = Settings::default();
    settings.cluster.name = "test".into();
    settings.cluster.nodes = vec![NodeConfig::simple("n", 4, 1, 4000)];
    settings.cluster.partitions = vec![PartitionConfig::simple("main", vec!["n".into()])];

    let pause = Arc::new(AtomicBool::new(false));
    let gate = Arc::clone(&pause);
    let (blocked, paused) = mpsc::channel();
    let (resume, unblocked) = mpsc::channel();
    let mut server = Server::with_notification(
        Box::new(move || Ok(settings.clone())),
        options,
        Waker::new().unwrap(),
        None,
        move || {
            if gate.swap(false, Ordering::AcqRel) {
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort test barrier signal; peer may have dropped
                let _ = blocked.send(());
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort test barrier wait; test assertions verify outcome
                let _ = unblocked.recv_timeout(Duration::from_secs(5));
            }
        },
    )
    .unwrap();
    let (node_id, mut node) = connect(&mut server, Role::Node);
    node.send(&NodeHello {
        name: "n".into(),
        version: "test".into(),
        epoch: [4; 16],
        hardware: Hardware {
            sockets: 1,
            cores_per_socket: 4,
            threads_per_core: 1,
            mem_mb: 4000,
            ..Hardware::default()
        },
        running: vec![],
        finished: vec![],
    })
    .unwrap();
    send(&mut server, node_id);
    sync(&mut server);
    assert!(matches!(node.recv(), Ok(Some(CtlMsg::Welcome { .. }))));
    let (owner_id, mut owner) = connect(&mut server, Role::Client);
    let open = |name: &str| {
        ClientMsg::Request(Request::OpenScope {
            path: name.into(),
            limits: Box::new(Limits {
                race: Race::FirstSuccess,
                ..Limits::default()
            }),
        })
    };
    owner.send(&open("race")).unwrap();
    send(&mut server, owner_id);
    sync(&mut server);
    assert!(
        matches!(owner.recv(), Ok(Some(ServerMsg::Reply(Reply::Failed(ref e)))) if e.is_empty())
    );
    let mut runs = Vec::new();
    for _ in 0..2 {
        let spec = JobSpec {
            cwd: "/tmp".into(),
            name: "candidate".into(),
            scope: Some("race".into()),
            res: Resources {
                mem: Some(MemReq::PerNode(10)),
                ..Resources::default()
            },
            ..JobSpec::default()
        };
        owner
            .send(&ClientMsg::Submit {
                spec: Box::new(spec),
                script: Some(b"#!/bin/sh\ntrue\n".to_vec()),
                env: Vec::new(),
                test: false,
                strict: true,
            })
            .unwrap();
        send(&mut server, owner_id);
        sync(&mut server);
        let Some(ServerMsg::Reply(Reply::Submitted { job, .. })) = owner.recv().unwrap() else {
            panic!("submission")
        };
        let placed = server.core.state().jobs.get(job).unwrap();
        assert_eq!(placed.state, JobState::Running, "{:?}", placed.reason);
        let Some(CtlMsg::Launch(launch)) = node.recv().unwrap() else {
            panic!("launch")
        };
        assert_eq!(job, launch.info.run.job);
        runs.push(launch.info.run);
    }

    pause.store(true, Ordering::Release);
    owner.send(&open("barrier")).unwrap();
    send(&mut server, owner_id);
    paused.recv_timeout(Duration::from_secs(2)).unwrap();
    let before = server.store.durable();
    let start = Instant::now();
    node.send(&NodeMsg::Report(Box::new(Report {
        run: runs[0],
        ..Report::default()
    })))
    .unwrap();
    send(&mut server, node_id);
    assert!(server.committed > before);
    assert_eq!(
        server.core.state().jobs.get(runs[1].job).unwrap().state,
        JobState::Cancelled
    );

    let mut readers = Vec::new();
    for _ in 0..48 {
        let (id, mut client) = connect(&mut server, Role::Client);
        client
            .send(&ClientMsg::Query(Query::Jobs(JobFilter::default())))
            .unwrap();
        send(&mut server, id);
        readers.push(client);
    }
    while start.elapsed() < Duration::from_millis(100) {
        server.turn(&[]);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(server.store.durable(), before);
    assert!(!server.read.is_empty() && server.read.len() <= 8);
    for client in std::iter::once(&node).chain(readers.iter()) {
        use std::io::Read as _;
        let mut socket = client.stream();
        socket.set_nonblocking(true).unwrap();
        assert_eq!(
            socket.read(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        socket.set_nonblocking(false).unwrap();
    }
    let released = Instant::now();
    resume.send(()).unwrap();
    sync(&mut server);
    assert!(
        matches!(node.recv(), Ok(Some(CtlMsg::End { run, cause: EndCause::ScopeEnded })) if run == runs[1])
    );
    println!(
        "held_writer_us={} resume_to_order_us={}",
        released.duration_since(start).as_micros(),
        released.elapsed().as_micros()
    );
    let limit = Instant::now() + Duration::from_secs(3);
    while server.peers.values().any(|p| p.held) {
        assert!(Instant::now() < limit, "lost a coalesced reader wakeup");
        server.turn(&[]);
        std::thread::sleep(Duration::from_millis(1));
    }
    for mut reader in readers {
        let Some(ServerMsg::Answer(Answer::Jobs(view))) = reader.recv().unwrap() else {
            panic!("jobs")
        };
        assert_eq!(view.jobs[0].state, JobState::Completed);
        assert_eq!(view.jobs[1].state, JobState::Cancelled);
    }
}
