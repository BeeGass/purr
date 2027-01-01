//! Nodes that fall silent, come back, reboot, are drained or are taken down.

use super::*;

/// A daemon that is killed just after it has connected may have said what it had in its spool,
/// and its successor another one.
#[test]
fn a_greeting_that_was_overtaken_says_nothing() {
    let mut w = World::new();
    w.hello_as(0, &[], Vec::new(), [2; 16], 201);
    let id = w.submit(batch(1));
    let run = w.job(id).run();
    for lost in [false, true] {
        if lost {
            w.input(Input::NodeLost {
                conn: ConnId(201),
                node: NodeIdx(0),
            });
        }
        w.said();
        w.hello_as(0, &[], Vec::new(), [1; 16], 200);
        assert!(matches!(&w.said()[..], [Effect::Refuse(ConnId(200), _)]));
        assert_eq!(w.state(id).0, JobState::Running);
    }
    w.hello_as(0, &[run], Vec::new(), [2; 16], 202);
    assert_eq!(w.core.link(NodeIdx(0)).unwrap().conn, Some(ConnId(202)));
    assert_eq!(w.state(id).0, JobState::Running);
}

#[test]
fn a_node_that_reconnects_keeps_its_jobs() {
    let mut w = World::new();
    let (a, b) = (w.submit(batch(1)), w.submit(batch(1)));
    let (ra, rb) = (w.job(a).run(), w.job(b).run());
    w.said();
    w.lose(0);
    let c = w.submit(batch(1));
    assert_eq!(w.state(c).0, JobState::Pending, "nobody to launch it");
    w.wait(100);
    // `a` is still running, `b` ended while nobody listened.
    let b_report = Report {
        run: rb,
        exit: Exit { code: 2, signal: 0 },
        ..Report::default()
    };
    w.hello(0, &[ra], vec![b_report]);
    assert_eq!(w.state(a).0, JobState::Running);
    assert_eq!(w.state(b).0, JobState::Failed);
    assert_eq!(w.state(c).0, JobState::Running);
    let run_c = w.job(c).run();
    assert_eq!(w.launches(), [(0, run_c)]);
}

#[test]
fn an_order_that_never_arrived_is_sent_again() {
    let mut w = World::new();
    let id = w.submit(batch(1));
    let run = w.job(id).run();
    w.said();
    w.lose(0);
    w.hello(0, &[], Vec::new());
    assert_eq!(w.launches(), [(0, run)], "same attempt: it never began");
}

#[test]
fn a_node_without_its_records_cannot_vouch_for_anything() {
    let mut w = World::new();
    let id = w.submit(batch(1));
    let strict = w.submit(JobSpec {
        requeue: Some(false),
        ..batch(1)
    });
    w.said();
    w.lose(0);
    w.hello_as(0, &[], Vec::new(), [2; 16], 100);
    assert_eq!(w.job(id).attempt, 1, "started over");
    assert_eq!(w.state(strict), (JobState::NodeFail, Reason::NodeDown));
}

#[test]
fn a_silent_node_goes_down_and_its_jobs_are_requeued() {
    let mut w = World::with(config(2));
    let id = w.submit(batch(32));
    let node = w.job(id).alloc.as_ref().unwrap().nodes[0].node.0;
    let old = w.job(id).run();
    w.said();
    w.lose(node);
    w.wait(299);
    assert_eq!(w.job(id).attempt, 0);
    w.wait(2);
    let status = &w.core.state().nodes[node as usize].status;
    assert_eq!(status.admin, NodeAdmin::Down);
    assert!(status.reason.as_ref().unwrap().silent);
    let new = Run { attempt: 1, ..old };
    assert_eq!(
        w.launches(),
        [(1 - node, new)],
        "restarted on the other node"
    );
    // The node was only cut off. Its old attempt is told to stop.
    w.hello(node, &[old], Vec::new());
    let end = CtlMsg::End {
        run: old,
        cause: EndCause::Cancelled(0),
    };
    assert!(w.said().contains(&Effect::ToNode(NodeIdx(node), end)));
}

#[test]
fn a_node_that_was_there_a_moment_ago_is_waited_for_like_a_busy_one() {
    let mut cfg = config(2);
    cfg.params.return_to_service = 1;
    let mut w = World::with(cfg);
    let wide = JobSpec {
        res: Resources {
            min_nodes: 2,
            max_nodes: Some(2),
            ..batch(2).res
        },
        ..batch(2)
    };
    w.lose(0);
    let id = w.submit(wide);
    assert_eq!(w.state(id), (JobState::Pending, Reason::Resources));
    w.wait(9);
    assert_eq!(w.state(id), (JobState::Pending, Reason::Resources));
    assert_eq!(w.core.scheduler().out_of_service(), []);
    w.wait(1);
    let away = (JobState::Pending, Reason::ReqNodeNotAvail);
    assert_eq!(w.state(id), away);
    assert_eq!(w.core.scheduler().out_of_service(), [NodeIdx(0)]);
    // Long after that it is down, which changes nothing for the job.
    w.wait(300);
    assert_eq!(w.state(id), away);
    w.hello(0, &[], Vec::new());
    assert_eq!(w.state(id).0, JobState::Running);
    assert_eq!(w.core.scheduler().out_of_service(), []);

    // A controller that has just started has not heard from any node yet.
    let state = w.core.state().clone();
    let mut core = Core::new(config(2), state, Time(w.now));
    assert_eq!(core.scheduler().out_of_service(), []);
    core.settle(Time(w.now + 10_000));
    assert_eq!(core.scheduler().out_of_service(), [NodeIdx(0), NodeIdx(1)]);
}

#[test]
fn whoever_waits_for_a_drained_node_hears_that() {
    let mut cfg = config(1);
    let mut spare = PartitionConfig::simple("spare", cfg.partitions[0].nodes.clone());
    spare.sharing.spare = true;
    cfg.partitions.push(spare);
    let mut w = World::with(cfg);
    let set = |state, reason: Option<&str>| Request::UpdateNode {
        nodes: vec!["n0".into()],
        state: Some(state),
        reason: reason.map(Into::into),
    };
    let busy = w.submit(batch(32));
    let waits = w.submit(batch(32));
    assert_eq!(w.state(waits), (JobState::Pending, Reason::Resources));
    w.ask(ROOT, set(NodeTarget::Drain, Some("broken fan")));
    let away = (JobState::Pending, Reason::ReqNodeNotAvail);
    assert_eq!(w.state(waits), away);
    let guest = w.submit(JobSpec {
        partitions: vec!["spare".into()],
        ..batch(1)
    });
    assert_eq!(w.state(guest), away);
    // An interactive job is told at once.
    let run = match w.ask_on(7, USER, Request::Submit(Box::new(srun(1)))) {
        Reply::Submitted { job, .. } => job,
        other => panic!("{other:?}"),
    };
    let told = Effect::Reply(
        ConnId(7),
        Reply::Event(JobEvent::Waiting(Reason::ReqNodeNotAvail)),
    );
    assert!(w.said().contains(&told));
    assert_eq!(w.state(run), away);
    w.ask(ROOT, set(NodeTarget::Resume, None));
    assert_eq!(w.state(waits), (JobState::Pending, Reason::Resources));
    assert_eq!(w.state(run), (JobState::Pending, Reason::Priority));
    assert_eq!(w.state(guest), (JobState::Pending, Reason::Resources));
    w.done(busy);
    assert_eq!(w.state(waits).0, JobState::Running);
}

#[test]
fn taking_a_live_node_down_ends_its_jobs_properly() {
    let mut w = World::with(config(2));
    let id = w.submit(batch(32));
    let node = w.job(id).alloc.as_ref().unwrap().nodes[0].node.0;
    w.said();
    let set = |state, reason: Option<&str>| Request::UpdateNode {
        nodes: vec![format!("n{node}")],
        state: Some(state),
        reason: reason.map(Into::into),
    };
    let down = set(NodeTarget::Down, Some("broken fan"));
    assert_eq!(
        failed(&w.ask(USER, down.clone())),
        Some(ErrorCode::AccessDenied)
    );
    assert_eq!(w.ask(ROOT, down), OK);
    assert!(
        w.launches().is_empty(),
        "the old attempt may still be alive"
    );
    w.report(node, id, NodeEnd::Ended, 0, 15);
    let run = w.job(id).run();
    assert_eq!(run.attempt, 1);
    assert_eq!(w.launches(), [(1 - node, run)]);
    assert_eq!(w.ask(ROOT, set(NodeTarget::Resume, None)), OK);
    let again = w.ask(ROOT, set(NodeTarget::Resume, None));
    assert_eq!(failed(&again), Some(ErrorCode::NodeTransition));
}

#[test]
fn draining_lets_running_jobs_finish() {
    let mut w = World::new();
    let id = w.submit(batch(1));
    let drain = Request::UpdateNode {
        nodes: vec!["n0".into()],
        state: Some(NodeTarget::Drain),
        reason: Some("maintenance".into()),
    };
    assert_eq!(w.ask(ROOT, drain), OK);
    let next = w.submit(batch(1));
    assert_eq!(w.state(id).0, JobState::Running);
    assert_eq!(w.state(next).0, JobState::Pending);
    w.done(id);
    assert_eq!(w.state(next).0, JobState::Pending);
    let resume = Request::UpdateNode {
        nodes: vec!["n0".into()],
        state: Some(NodeTarget::Resume),
        reason: None,
    };
    assert_eq!(w.ask(ROOT, resume), OK);
    assert_eq!(w.state(next).0, JobState::Running);
}

#[test]
fn a_launch_that_fails_because_of_the_node_drains_it() {
    let mut w = World::with(config(2));
    let id = w.submit(batch(32));
    let node = w.job(id).alloc.as_ref().unwrap().nodes[0].node.0;
    w.said();
    w.report(node, id, NodeEnd::BadNode, 0, 0);
    let status = &w.core.state().nodes[node as usize].status;
    assert_eq!(status.admin, NodeAdmin::Drain);
    let run = w.job(id).run();
    assert_eq!(w.launches(), [(1 - node, run)]);
    assert_eq!(w.job(id).launch_failures, 1);
}

#[test]
fn a_job_that_is_lost_again_and_again_is_held() {
    let mut cfg = config(1);
    cfg.params.max_requeue = 2;
    let mut w = World::with(cfg);
    let id = w.submit(batch(1));
    for _ in 0..2 {
        w.report(0, id, NodeEnd::Lost, 0, 0);
        w.wait(10);
        assert_eq!(w.state(id).0, JobState::Running, "once more");
    }
    w.report(0, id, NodeEnd::Lost, 0, 0);
    w.wait(10);
    assert_eq!(w.state(id), (JobState::Pending, Reason::JobRequeuedHeld));
    // Somebody who has seen to it gives it all its chances back.
    assert_eq!(w.ask(ROOT, Request::Release(sel(id))), OK);
    assert_eq!(w.state(id).0, JobState::Running);
}

/// A machine that is shut down ends its jobs first, and its daemon a moment later.
#[test]
fn a_node_that_loses_a_run_gets_nothing_new_for_a_moment() {
    let mut w = World::with(config(2));
    let id = w.submit(batch(1));
    let [(node, run)] = w.launches()[..] else {
        panic!("it runs")
    };
    w.report(node, id, NodeEnd::Lost, 0, 15);
    let next = Run { attempt: 1, ..run };
    assert_eq!(w.launches(), [(1 - node, next)], "elsewhere at once");

    let mut w = World::with(config(1));
    let id = w.submit(batch(1));
    w.launches();
    w.report(0, id, NodeEnd::Lost, 0, 15);
    assert_eq!(w.state(id), (JobState::Pending, Reason::Resources));
    assert_eq!(w.core.scheduler().out_of_service(), []);
    w.wait(9);
    assert_eq!(w.launches(), []);
    // The machine stayed after all.
    w.wait(1);
    assert_eq!(w.launches(), [(0, next)]);
    // It went, and is back.
    w.report(0, id, NodeEnd::Lost, 0, 15);
    w.lose(0);
    assert_eq!(w.launches(), []);
    w.hello(0, &[], Vec::new());
    assert_eq!(w.launches(), [(0, Run { attempt: 2, ..run })]);
}

#[test]
fn jobs_on_a_node_with_another_version_are_not_given_up() {
    let mut w = World::new();
    let id = w.submit(batch(4));
    w.lose(0);
    // Its daemon is restarted, and from then on it is turned away again and again.
    for _ in 0..10 {
        w.wait(200);
        w.input(Input::Outdated("n0".into()));
    }
    w.input(Input::Outdated("elsewhere".into()));
    assert_eq!(w.state(id).0, JobState::Running);
    let waiting = w.submit(batch(4));
    assert_eq!(w.state(waiting).0, JobState::Pending, "it gets no new work");
    w.wait(299);
    assert_eq!(w.admin(), NodeAdmin::Up);
    w.wait(2);
    assert_eq!(w.admin(), NodeAdmin::Down);
}

#[test]
fn a_strange_node_is_turned_away() {
    let mut w = World::new();
    w.hello(7, &[], Vec::new());
    assert!(matches!(&w.said()[..], [Effect::Refuse(ConnId(107), _)]));
}

#[test]
fn a_returning_node_gets_no_work_until_its_old_runs_are_gone() {
    let mut w = World::new();
    let id = w.submit(batch(32));
    let old = w.job(id).run();
    w.lose(0);
    w.wait(301);
    assert_eq!(w.job(id).attempt, 1, "given up and requeued");
    w.hello(0, &[old], Vec::new());
    let resume = Request::UpdateNode {
        nodes: vec!["n0".into()],
        state: Some(NodeTarget::Resume),
        reason: None,
    };
    w.said();
    assert_eq!(w.ask(ROOT, resume), OK);
    assert!(
        w.launches().is_empty(),
        "the old attempt still holds its cores"
    );
    w.report_run(0, old, NodeEnd::Ended, 0, 15);
    let new = Run { attempt: 1, ..old };
    assert_eq!(w.launches(), [(0, new)]);
}

#[test]
fn a_reconnecting_node_is_told_again_how_its_runs_should_be() {
    let mut w = World::new();
    let id = w.submit(batch(1));
    let run = w.job(id).run();
    w.lose(0);
    // Neither order can be delivered.
    let suspend = |on| Request::Suspend { jobs: sel(id), on };
    let limit = Request::Update {
        jobs: JobSel::job(id),
        changes: vec![JobChange::Limit(Span::from_secs(300))],
    };
    assert_eq!(w.ask(ROOT, suspend(true)), OK);
    assert_eq!(w.ask(ROOT, limit), OK);
    w.said();
    w.hello(0, &[run], Vec::new());
    let said = w.said();
    let told = |msg| said.contains(&Effect::ToNode(NodeIdx(0), msg));
    let limit = Span::from_secs(300);
    assert!(told(CtlMsg::Freeze { run, on: true }));
    assert!(told(CtlMsg::Limit { run, limit }));

    // A lost resume would leave the job stopped for ever.
    w.lose(0);
    assert_eq!(w.ask(ROOT, suspend(false)), OK);
    w.said();
    w.hello(0, &[run], Vec::new());
    let said = w.said();
    assert!(said.contains(&Effect::ToNode(
        NodeIdx(0),
        CtlMsg::Freeze { run, on: false }
    )));
}

#[test]
fn a_signal_for_a_node_that_is_away_reaches_it_when_it_is_back() {
    let mut w = World::new();
    let id = w.submit(batch(1));
    let run = w.job(id).run();
    w.lose(0);
    let usr1 = || Request::Cancel {
        jobs: sel(id),
        signal: Some(10),
        scope: SignalScope::Batch,
    };
    let told = Effect::ToNode(
        NodeIdx(0),
        CtlMsg::Signal {
            run,
            signal: 10,
            scope: SignalScope::Batch,
        },
    );
    assert_eq!(w.ask(USER, usr1()), OK);
    assert!(!w.said().contains(&told), "there is nobody to tell");
    w.hello(0, &[run], Vec::new());
    assert!(w.said().contains(&told));
    // Once is enough.
    w.lose(0);
    w.hello(0, &[run], Vec::new());
    assert!(!w.said().contains(&told));
    // Nothing is left of a signal for a run that is over when the node is back.
    w.lose(0);
    assert_eq!(w.ask(USER, usr1()), OK);
    w.said();
    let report = Report {
        run,
        ..Report::default()
    };
    w.hello(0, &[], vec![report]);
    assert!(!w.said().contains(&told));
}

#[test]
fn a_node_lost_after_the_script_finished_does_not_run_it_again() {
    let mut w = World::with(config(2));
    let mut wide = batch(1);
    wide.res.min_nodes = 2;
    wide.res.max_nodes = Some(2);
    let id = w.submit(wide);
    w.said();
    // The script succeeded on the first node; the second is still cleaning up.
    w.report(0, id, NodeEnd::Ended, 0, 0);
    w.lose(1);
    w.wait(301);
    assert_eq!(w.state(id).0, JobState::Completed);
    assert_eq!(w.job(id).attempt, 0);
}

/// The record of a job that was launched just before a power failure may not have reached the
/// disk of the node. It has run all the same.
#[test]
fn a_job_that_a_rebooted_node_does_not_know_is_lost() {
    let mut cfg = config(1);
    cfg.params.return_to_service = 2;
    let mut w = World::with(cfg);
    let once = w.submit(JobSpec {
        requeue: Some(false),
        ..batch(1)
    });
    let again = w.submit(batch(1));
    w.hardware.booted = Time(77_000);
    w.said();
    w.hello(0, &[], Vec::new());
    assert_eq!(w.state(once), (JobState::NodeFail, Reason::NodeDown));
    assert_eq!(
        (w.state(again).0, w.job(again).attempt),
        (JobState::Running, 1)
    );
    let launched = |e: &Effect| matches!(e, Effect::Launch { info, .. } if info.run.job == once);
    assert!(!w.said().iter().any(launched));
}

#[test]
fn nothing_is_launched_on_a_node_that_rebooted_unexpectedly() {
    let mut w = World::new();
    let id = w.submit(batch(1));
    w.said();
    w.lose(0);
    // It comes back rebooted and never got the order to launch.
    let hardware = Hardware {
        sockets: 1,
        cores_per_socket: 16,
        threads_per_core: 2,
        mem_mb: 64_000,
        booted: Time(5),
        ..Hardware::default()
    };
    let hello = NodeHello {
        name: "n0".into(),
        version: String::new(),
        epoch: [1; 16],
        hardware,
        running: Vec::new(),
        finished: Vec::new(),
    };
    w.input(Input::Hello {
        conn: ConnId(100),
        hello: Box::new(hello),
    });
    assert_eq!(w.core.state().nodes[0].status.admin, NodeAdmin::Down);
    assert!(w.launches().is_empty(), "the node is down");
    assert_eq!(w.job(id).attempt, 1, "queued again");
}

/// Launches could overtake the log, and the log lost its end: nothing starts until every node has
/// said what it runs and has ended what nobody knows of, and no attempt is used twice.
#[test]
fn after_a_cut_nothing_starts_before_every_node_is_heard() {
    let mut w = World::with(config(3));
    let held = w.submit(JobSpec {
        hold: true,
        ..JobSpec::default()
    });
    // What the log still says of a job that runs on the second node.
    let before = w.core.state().clone();
    let id = w.submit(JobSpec::default());
    let lost = w.job(id).run();
    let mut known = before.clone();
    for event in &w.log {
        if let Event::Submitted { first, .. } = event
            && *first == id
        {
            known.apply(event).unwrap();
        }
    }
    let submitted = known.jobs.get(id).unwrap().submit;

    w.now += 1000;
    w.core = Core::new(config(3), known.clone(), Time(w.now));
    (w.initial, w.log) = (known, Vec::new());
    w.core.doubt();
    w.flush();
    w.effects.clear();
    assert!(w.core.is_in_doubt());
    for job in [held, id] {
        assert_eq!(w.job(job).attempt, 1);
    }
    assert_eq!(w.job(id).submit, submitted, "it keeps its place");
    assert_eq!(w.state(held), (JobState::Pending, Reason::JobHeldUser));

    w.hello(0, &[], Vec::new());
    w.hello(1, &[lost], Vec::new());
    let said = w.said();
    assert!(
        (said.iter()).any(
            |e| matches!(e, Effect::ToNode(NodeIdx(1), CtlMsg::End { run, .. }) if *run == lost)
        )
    );
    assert_eq!(w.launches().len(), 0);
    // A partition can outlast the ordinary node timeout. Even DOWN is not a fence.
    w.report_run(1, lost, NodeEnd::Ended, 0, 15);
    assert_eq!(w.launches().len(), 0);
    assert!(w.core.is_in_doubt());
    let timeout = w.core.config().params.node_timeout.0 / 1000;
    w.wait(timeout + 1);
    assert!(w.core.is_in_doubt());
    assert_eq!(w.launches().len(), 0);
    w.hello(2, &[], Vec::new());
    assert!(!w.core.is_in_doubt());
    let launched = w.launches();
    assert_eq!(launched.len(), 1, "{launched:?}");
    assert_eq!((launched[0].1.job, launched[0].1.attempt), (id, 1));

    // The next controller has no doubt about attempts that waited for the log.
    let state = w.core.state().clone();
    let mut next = Core::new(config(3), state, Time(w.now));
    next.doubt();
    let out = next.take();
    assert!(!(out.events.iter()).any(|e| matches!(e, Event::Requeued { .. })));
}
