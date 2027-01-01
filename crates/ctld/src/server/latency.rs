//! Real WAL and controller, with a writer paused at the notification of
//! the preceding durable commit. No storage or clock mocks are needed.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

use purr_core::job::{EndCause, JobState};
use purr_core::msg::{NodeMsg, Report, Request};
use purr_core::scope::{Limits, Race};
use purr_core::view::{JobFilter, Query};
use purr_net::{ClientMsg, Role};

use super::tests::{RaceHarness, connect, send, setup_race_server, submit_race_candidate, sync};
use super::*;

#[test]
fn a_blocked_writer_fences_the_winner_and_all_readers_without_delaying_recovery() {
    let pause = Arc::new(AtomicBool::new(false));
    let gate = Arc::clone(&pause);
    let (blocked, paused) = mpsc::channel();
    let (resume, unblocked) = mpsc::channel();
    let mut harness = setup_race_server(4, move || {
        if gate.swap(false, Ordering::AcqRel) {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort test barrier signal; peer may have dropped
            let _ = blocked.send(());
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort test barrier wait; test assertions verify outcome
            let _ = unblocked.recv_timeout(Duration::from_secs(5));
        }
    });
    let mut runs = Vec::new();
    for _ in 0..2 {
        let CtlMsg::Launch(launch) = submit_race_candidate(&mut harness, "candidate") else {
            panic!("launch")
        };
        runs.push(launch.info.run);
    }
    let RaceHarness {
        _dir,
        mut server,
        node_id,
        mut node,
        owner_id,
        mut owner,
    } = harness;
    let open = |name: &str| {
        ClientMsg::Request(Request::OpenScope {
            path: name.into(),
            limits: Box::new(Limits {
                race: Race::FirstSuccess,
                ..Limits::default()
            }),
        })
    };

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
