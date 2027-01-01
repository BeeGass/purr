//! Who waits for the disk in each `CommitMode`, with a disk that is held back: the writer is
//! paused where it has one commit on disk and nothing of the next.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

use purr_core::ids::ConnId;
use purr_core::job::JobState;
use purr_core::msg::Request;
use purr_net::{ClientMsg, Conn};

use super::tests::{RaceHarness, send, setup_server, submit_race_candidate, sync, try_submit};
use super::*;

/// What has arrived, if anything has.
fn hear<T: serde::de::DeserializeOwned>(conn: &mut Conn) -> Option<T> {
    conn.stream().set_nonblocking(true).unwrap();
    let got = conn.recv();
    conn.stream().set_nonblocking(false).unwrap();
    match got {
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => None,
        got => got.unwrap(),
    }
}

#[test]
fn only_what_the_mode_allows_overtakes_the_disk() {
    for (mode, answer, launch) in [
        (CommitMode::Disk, false, false),
        (CommitMode::Crash, true, false),
        (CommitMode::Fast, true, true),
    ] {
        let pause = Arc::new(AtomicBool::new(false));
        let gate = Arc::clone(&pause);
        let (blocked, paused) = mpsc::channel();
        let (resume, unblocked) = mpsc::channel();
        let harness = setup_server(1, mode, move || {
            if gate.swap(false, Ordering::AcqRel) {
                blocked.send(()).unwrap();
                unblocked.recv_timeout(Duration::from_secs(5)).unwrap();
            }
        });
        let RaceHarness {
            _dir,
            mut server,
            mut node,
            owner_id,
            mut owner,
            ..
        } = harness;
        let limit = Instant::now() + Duration::from_secs(5);
        while mode != CommitMode::Disk && !server.floor.as_ref().is_some_and(|f| f.covers(2)) {
            assert!(Instant::now() < limit, "no floor");
            server.turn(&[]);
            std::thread::sleep(Duration::from_millis(1));
        }

        pause.store(true, Ordering::Release);
        {
            let open = Request::OpenScope {
                path: "before".into(),
                limits: Box::default(),
            };
            owner.send(&ClientMsg::Request(open)).unwrap();
            send(&mut server, owner_id);
            paused.recv_timeout(Duration::from_secs(5)).unwrap();
            server.turn(&[]);
            assert!(hear::<ServerMsg>(&mut owner).is_some());
            assert!(hear::<ServerMsg>(&mut owner).is_none());
            try_submit(&mut server, owner_id, &mut owner, "job");
        }
        let until = Instant::now() + Duration::from_millis(50);
        while Instant::now() < until {
            server.turn(&[]);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(server.store.durable() < server.committed, "{mode:?}");
        let said: Option<ServerMsg> = hear(&mut owner);
        let ordered: Option<CtlMsg> = hear(&mut node);
        assert_eq!(said.is_some(), answer, "{mode:?}: the answer");
        assert_eq!(ordered.is_some(), launch, "{mode:?}: the launch");

        resume.send(()).unwrap();
        sync(&mut server);
        let said = said.or_else(|| hear(&mut owner));
        let Some(ServerMsg::Reply(Reply::Submitted { job, .. })) = said else {
            panic!("submission")
        };
        let state = server.core.state().jobs.get(job).unwrap().state;
        assert_eq!(state, JobState::Running);
        let ordered = ordered.or_else(|| hear(&mut node));
        assert!(
            matches!(ordered, Some(CtlMsg::Launch(l)) if l.info.run.job == job),
            "{mode:?}"
        );
        let (said, ordered): (Option<ServerMsg>, Option<CtlMsg>) =
            (hear(&mut owner), hear(&mut node));
        assert!(
            said.is_none() && ordered.is_none(),
            "{mode:?}: once is enough"
        );
    }
}

/// The fences of `CommitModes.tla`: `early-orders`, `early-attempts` and `early-confirm` there are
/// what would happen without them.
#[test]
fn what_another_machine_acts_on_stays_behind() {
    let mut harness = setup_server(2, CommitMode::Fast, || {});
    let CtlMsg::Launch(launch) = submit_race_candidate(&mut harness, "job") else {
        panic!("launch")
    };
    let RaceHarness {
        _dir,
        mut server,
        owner_id,
        ..
    } = harness;
    let limit = Instant::now() + Duration::from_secs(5);
    while server.floor.as_ref().is_none_or(|f| !f.covers(2)) {
        assert!(Instant::now() < limit, "no floor");
        server.turn(&[]);
    }
    let info = |attempt| {
        let mut info = (*launch.info).clone();
        info.run.attempt = attempt;
        Arc::new(info)
    };
    let started = |who, attempt| {
        let event = JobEvent::Started(info(attempt));
        Effect::Reply(ConnId(who), Reply::Event(event))
    };
    let launch = |attempt| Effect::Launch {
        node: NodeIdx(0),
        rank: 0,
        info: info(attempt),
    };
    let told = |who| Effect::Reply(ConnId(who), Reply::Failed(Vec::new()));
    let confirm = || Effect::ToNode(NodeIdx(0), CtlMsg::Confirm(info(0).run));
    let other = owner_id + 100;
    // What is decided, whether a launch may overtake it, and what of it has to wait.
    let cases = [
        (vec![launch(0), started(owner_id, 0)], false, vec![]),
        (vec![confirm(), launch(0)], false, vec![confirm()]),
        (vec![launch(1)], false, vec![launch(1)]),
        (
            vec![started(owner_id, 1), told(owner_id), told(other)],
            false,
            vec![started(owner_id, 1), told(owner_id)],
        ),
        (vec![launch(0), told(other)], true, vec![launch(0)]),
    ];
    for mode in [CommitMode::Fast, CommitMode::Crash] {
        server.commit_mode = mode;
        for (effects, bars, mut left) in cases.clone() {
            if mode == CommitMode::Crash {
                let early = |e: &Effect| match e {
                    Effect::Reply(_, Reply::Failed(_)) => !left.contains(e),
                    _ => false, // exhaustive-ok: a launch and who hears of it wait
                };
                left = effects.iter().filter(|e| !early(e)).cloned().collect();
            }
            // The second one is behind the first in every respect.
            for (effects, bars) in [(effects.clone(), bars), (vec![launch(0)], false)] {
                server.batches.push_back(Batch {
                    ticket: server.committed,
                    news: Vec::new(),
                    position: server.core.state().applied,
                    effects,
                    answers: Vec::new(),
                    ended: Vec::new(),
                    race: None,
                    next_job: 1,
                    early: false,
                    bars,
                });
            }
            for _ in 0..2 {
                server.release_early();
                assert_eq!(server.batches[0].effects, left, "{mode:?} {effects:?}");
                let waits = bars || mode == CommitMode::Crash;
                assert_eq!(server.batches[1].effects.len(), usize::from(waits));
            }
            server.batches.clear();
        }
    }
}
