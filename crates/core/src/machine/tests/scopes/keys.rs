//! Keys under which a job is found again, tied jobs that somebody has to wait for, and what
//! the record of a job keeps.

use super::*;

#[test]
fn the_same_key_is_the_same_job() {
    let mut w = World::new();
    let keyed = |spec: JobSpec| JobSpec {
        key: Some("k".into()),
        argv: vec!["test".into()],
        ..spec
    };
    let ask = |w: &mut World, uid, spec| match w.ask(uid, Request::Submit(Box::new(spec))) {
        Reply::Submitted { job, tasks, known } => (job, tasks, known),
        other => panic!("{other:?}"),
    };
    let (first, ..) = ask(&mut w, USER, keyed(array(3, None)));
    assert_eq!(ask(&mut w, USER, keyed(array(3, None))), (first, 3, true));
    let (other, _, known) = ask(&mut w, OTHER, keyed(batch(1)));
    assert!(other != first && !known);
    let changed = JobSpec {
        argv: vec!["else".into()],
        ..keyed(array(3, None))
    };
    assert_eq!(w.refuse(changed), ErrorCode::KeyReused);
    let interactive = JobSpec {
        kind: JobKind::Run,
        ..keyed(batch(1))
    };
    assert_eq!(w.refuse(interactive), ErrorCode::BatchOnly);
    // Also when it is over and only its record is left.
    for id in [first.0, first.0 + 1, first.0 + 2] {
        w.done(JobId(id));
    }
    w.wait(HOUR);
    assert!(w.core.state().jobs.get(first).is_none());
    assert_eq!(ask(&mut w, USER, keyed(array(3, None))), (first, 3, true));
}

/// The answer to a timeout is to try again, and that must not give back what the timeout has
/// cancelled.
#[test]
fn a_key_is_free_again_if_the_job_had_no_result() {
    let keyed = |spec: JobSpec| JobSpec {
        key: Some("k".into()),
        requeue: Some(false),
        ..spec
    };
    let ask = |w: &mut World, spec| match w.ask(USER, Request::Submit(Box::new(spec))) {
        Reply::Submitted { job, known, .. } => (job, known),
        other => panic!("{other:?}"),
    };
    for (end, again) in [
        (NodeEnd::Ended, true),
        (NodeEnd::TimeLimit, true),
        (NodeEnd::Lost, false),
    ] {
        let mut w = World::new();
        let (first, _) = ask(&mut w, keyed(batch(1)));
        w.report(0, first, end, 1, 0);
        assert_eq!(ask(&mut w, keyed(batch(1))).1, again, "{end:?}");
    }
    let mut w = World::new();
    let (first, _) = ask(&mut w, keyed(array(2, None)));
    let second = JobId(first.0 + 1);
    assert_eq!(w.ask(USER, cancel(second)), OK);
    w.report(0, second, NodeEnd::Ended, 0, 15);
    assert_eq!(
        ask(&mut w, keyed(array(2, None))),
        (first, true),
        "half is left"
    );
    assert_eq!(w.ask(USER, cancel(first)), OK);
    // Even before the old one is gone, and that does not take the key along.
    let (other, known) = ask(&mut w, keyed(array(2, None)));
    assert!(other > second && !known);
    w.report(0, first, NodeEnd::Ended, 0, 15);
    assert_eq!(ask(&mut w, keyed(array(2, None))), (other, true));
}

/// A job may turn out to have succeeded after its client gave it up and asked for another.
#[test]
fn a_key_that_another_job_took_over_does_not_come_back() {
    for restarts in [false, true] {
        let mut w = World::new();
        let ask = |w: &mut World| {
            let spec = JobSpec {
                key: Some("k".into()),
                tied: true,
                ..batch(1)
            };
            match w.ask_on(5, USER, Request::Submit(Box::new(spec))) {
                Reply::Submitted { job, known, .. } => (job, known),
                other => panic!("{other:?}"),
            }
        };
        let (first, _) = ask(&mut w);
        let run = w.job(first).run();
        w.lose(0);
        w.input(Input::Closed(ConnId(5)));
        let (second, known) = ask(&mut w);
        assert!(!known);
        let over = Report {
            run,
            ..Report::default()
        };
        w.hello(0, &[], vec![over]);
        assert_eq!(w.state(first), (JobState::Completed, Reason::None));
        assert_eq!(ask(&mut w), (second, true));
        w.report(0, second, NodeEnd::Lost, 0, 0);
        assert_eq!(w.ask(USER, cancel(second)), OK);
        if restarts {
            w.restart();
        }
        assert!(!ask(&mut w).1, "restarts: {restarts}");
    }
}

#[test]
fn a_job_with_a_key_can_be_waited_for_from_any_scope() {
    let mut w = World::new();
    w.open("a", Limits::default());
    w.open("b", Limits::default());
    let spec = JobSpec {
        key: Some("k".into()),
        ..batch(1)
    };
    let id = w.submit_to("a", spec.clone());
    let again = Request::Submit(Box::new(spec));
    let reply = w.ask_as(3, confined("b"), again);
    let known = true;
    assert_eq!(
        reply,
        Reply::Submitted {
            job: id,
            tasks: 0,
            known
        }
    );
    let watch = w.ask_as(3, confined("b"), Request::Watch(id));
    assert!(matches!(watch, Reply::Event(JobEvent::Started(_))));
    let reply = w.ask_as(3, confined("b"), cancel(id));
    assert_eq!(failed(&reply), Some(ErrorCode::AccessDenied));
    // The keys of other users mean nothing.
    let other = Caller {
        cred: cred(OTHER),
        ..confined("b")
    };
    let watch = w.ask_as(3, other, Request::Watch(id));
    assert_eq!(failed(&watch), Some(ErrorCode::InvalidJobId));
}

#[test]
fn a_tied_job_lasts_as_long_as_somebody_waits_for_it() {
    let tied = |spec: JobSpec| JobSpec { tied: true, ..spec };
    let mut w = World::new();
    let submit = Request::Submit(Box::new(tied(batch(32))));
    let Reply::Submitted { job: runs, .. } = w.ask_on(5, USER, submit) else {
        panic!("refused");
    };
    let submit = Request::Submit(Box::new(tied(batch(32))));
    let Reply::Submitted { job: waits, .. } = w.ask_on(5, USER, submit) else {
        panic!("refused");
    };
    let told = Reply::Event(JobEvent::Waiting(Reason::Resources));
    assert!(w.said().contains(&Effect::Reply(ConnId(5), told)));
    w.ask_on(6, USER, Request::Watch(runs));
    w.input(Input::Closed(ConnId(5)));
    assert_eq!(w.state(runs).0, JobState::Running, "6 still waits for it");
    assert_eq!(w.state(waits), (JobState::Cancelled, Reason::ClientGone));
    w.input(Input::Closed(ConnId(6)));
    assert_eq!(w.state(runs).0, JobState::Cancelled);
    w.report(0, runs, NodeEnd::ClientGone, 0, 15);
    assert_eq!(w.state(runs), (JobState::Cancelled, Reason::ClientGone));
}

#[test]
fn a_tied_job_waits_for_its_clients_when_the_controller_is_back() {
    for returns in [true, false] {
        let mut w = World::new();
        let spec = JobSpec {
            tied: true,
            ..batch(1)
        };
        let id = w.submit(spec);
        let state = w.core.state().clone();
        let cfg = w.core.config().clone();
        w.core = Core::new(cfg, state.clone(), Time(w.now));
        (w.initial, w.log) = (state, Vec::new());
        let run = w.job(id).run();
        w.hello(0, &[run], Vec::new());
        w.wait(30);
        if returns {
            w.ask_on(9, USER, Request::Watch(id));
        }
        w.wait(60);
        let alive = w.job(id).ending.is_none();
        assert_eq!(alive, returns);
    }
}

#[test]
fn a_record_keeps_the_end_of_the_output_and_what_the_node_was() {
    let mut w = World::new();
    w.hardware.cpu = "Some CPU".into();
    w.hardware.gpu_driver = "1.2".into();
    w.hardware.gpus = ["X", "Y", "X"]
        .map(|model| FoundGpu {
            model: model.into(),
            ..FoundGpu::default()
        })
        .to_vec();
    w.hello(0, &[], Vec::new());
    let id = w.submit(batch(1));
    let run = w.job(id).run();
    let tail = crate::job::Tail {
        text: b"done\n".to_vec(),
        bytes: 1000,
    };
    w.input(Input::Node {
        conn: ConnId(100),
        node: NodeIdx(0),
        msg: NodeMsg::Report(Box::new(Report {
            run,
            tail: Some(tail.clone()),
            ..Report::default()
        })),
    });
    let job = w.job(id);
    assert_eq!(job.tail.as_deref(), Some(&tail));
    let [machine] = &job.machines[..] else {
        panic!("{:?}", job.machines);
    };
    assert_eq!((&*machine.cpu, &*machine.driver), ("Some CPU", "1.2"));
    assert_eq!(machine.gpus, ["X", "Y"]);
    let again = Request::Requeue {
        jobs: sel(id),
        hold: false,
        incomplete: false,
    };
    assert_eq!(w.ask(USER, again), OK);
    assert_eq!((w.state(id).0, &w.job(id).tail), (JobState::Running, &None));
}

/// The first caller leaves just before the second one asks what has become of the job.
#[test]
fn a_shared_job_does_not_end_between_two_who_wait_for_it() {
    let mut w = World::new();
    let spec = JobSpec {
        key: Some("k".into()),
        tied: true,
        ..batch(1)
    };
    let submit =
        |w: &mut World, conn| w.ask_on(conn, USER, Request::Submit(Box::new(spec.clone())));
    let Reply::Submitted { job, .. } = submit(&mut w, 5) else {
        panic!("refused");
    };
    let known = Reply::Submitted {
        job,
        tasks: 0,
        known: true,
    };
    assert_eq!(submit(&mut w, 6), known);
    w.input(Input::Closed(ConnId(5)));
    assert!(w.job(job).ending.is_none());
    let watch = w.ask_on(6, USER, Request::Watch(job));
    assert!(matches!(watch, Reply::Event(JobEvent::Started(_))));
    w.input(Input::Closed(ConnId(6)));
    assert!(w.job(job).ending.is_some());
    // Nobody can be tied to more than one job at once, or to one with a client of its own.
    for odd in [array(2, None), srun(1)] {
        let odd = JobSpec { tied: true, ..odd };
        assert_eq!(w.refuse(odd), ErrorCode::BatchOnly);
    }
}

#[test]
fn a_key_is_good_for_as_long_as_the_record_of_its_job() {
    let mut cfg = config(1);
    cfg.params.keep_history = Some(Span::from_secs(2 * HOUR));
    let mut w = World::with(cfg);
    let ask = |w: &mut World, spec: JobSpec| {
        let spec = JobSpec {
            key: Some("k".into()),
            ..spec
        };
        match w.ask(USER, Request::Submit(Box::new(spec))) {
            Reply::Submitted { job, known, .. } => (job, known),
            other => panic!("{other:?}"),
        }
    };
    let (first, _) = ask(&mut w, batch(1));
    w.done(first);
    w.wait(2 * HOUR - 1);
    assert!(w.core.state().jobs.get(first).is_none());
    assert_eq!(ask(&mut w, batch(1)), (first, true));
    w.wait(1);
    let (second, known) = ask(&mut w, batch(1));
    assert!(second > first && !known);
    // One that takes longer than that is known as long as it is there.
    w.wait(3 * HOUR);
    assert_eq!(ask(&mut w, batch(1)), (second, true));
}

#[test]
fn a_tied_job_that_nobody_waits_for_is_not_run_again() {
    // The node that runs the script had to end it, or it was over before the node heard of that.
    for (end, signal) in [(NodeEnd::ClientGone, 9), (NodeEnd::Ended, 0)] {
        let mut w = World::with(config(2));
        // Long after the controller started, so that no client can still be on its way back.
        w.wait(100);
        let mut spec = batch(1);
        (spec.res.min_nodes, spec.res.max_nodes, spec.res.ntasks) = (2, Some(2), Some(2));
        spec.tied = true;
        let id = match w.ask_on(7, USER, Request::Submit(Box::new(spec))) {
            Reply::Submitted { job, .. } => job,
            other => panic!("{other:?}"),
        };
        let nodes = &w.job(id).alloc.as_ref().unwrap().nodes;
        let nodes = [nodes[0].node.0, nodes[1].node.0];
        // A node cannot start its part, and the last client goes before the other has ended its own.
        w.report(nodes[1], id, NodeEnd::BadNode, 0, 0);
        w.input(Input::Closed(ConnId(7)));
        w.report(nodes[0], id, end, 0, signal);
        assert!(w.job(id).end.is_some(), "{end:?}: {:?}", w.job(id));
    }
}

#[test]
fn a_tied_job_that_is_run_again_later_needs_nobody_who_waits() {
    let mut w = World::new();
    let spec = JobSpec {
        tied: true,
        ..batch(1)
    };
    let Reply::Submitted { job: id, .. } = w.ask_on(5, USER, Request::Submit(Box::new(spec)))
    else {
        panic!("refused");
    };
    let again = || Request::Requeue {
        jobs: sel(id),
        hold: false,
        incomplete: false,
    };
    // While somebody waits for it, that changes nothing.
    assert_eq!(w.ask(USER, again()), OK);
    w.report(0, id, NodeEnd::Ended, 0, 15);
    assert!(w.job(id).spec.tied);
    w.done(id);
    w.input(Input::Closed(ConnId(5)));
    assert_eq!(w.ask(USER, again()), OK);
    let state = w.core.state().clone();
    w.core = Core::new(w.core.config().clone(), state.clone(), Time(w.now));
    (w.initial, w.log) = (state, Vec::new());
    let run = w.job(id).run();
    w.hello(0, &[run], Vec::new());
    w.wait(HOUR / 10);
    assert_eq!(w.state(id).0, JobState::Running);
}

#[test]
fn whoever_comes_back_in_time_keeps_a_tied_job_going() {
    let mut w = World::with(config(2));
    w.wait(100);
    let spec = JobSpec {
        tied: true,
        ..batch(1)
    };
    let Reply::Submitted { job: id, .. } = w.ask_on(7, USER, Request::Submit(Box::new(spec)))
    else {
        panic!("refused");
    };
    let node = w.job(id).alloc.as_ref().unwrap().nodes[0].node.0;
    let down = Request::UpdateNode {
        nodes: vec![format!("n{node}")],
        state: Some(NodeTarget::Down),
        reason: Some("broken".into()),
    };
    assert_eq!(w.ask(ROOT, down), OK);
    w.input(Input::Closed(ConnId(7)));
    w.ask_on(8, USER, Request::Watch(id));
    w.report(node, id, NodeEnd::Ended, 0, 15);
    assert_eq!((w.state(id).0, w.job(id).attempt), (JobState::Running, 1));
}
