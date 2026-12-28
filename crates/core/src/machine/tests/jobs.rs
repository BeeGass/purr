//! A job from submission to its end: what its nodes report, cancelling it, queueing it
//! again and the hooks around it.

use super::*;

#[test]
fn a_batch_job_runs_and_is_recorded_before_anyone_hears_of_it() {
    let mut w = World::new();
    let id = w.submit(batch(4));
    assert_eq!(w.state(id), (JobState::Running, Reason::None));
    let run = w.job(id).run();
    assert_eq!(w.launches(), [(0, run)]);
    w.ask_on(7, USER, Request::Watch(id));
    w.said();
    w.done(id);
    assert_eq!(w.state(id), (JobState::Completed, Reason::None));
    let said = w.said();
    assert!(matches!(&said[0], Effect::History(j) if j.state == JobState::Completed));
    assert!(matches!(
        &said[1],
        Effect::Reply(ConnId(7), Reply::Event(JobEvent::Finished(_)))
    ));
    assert!(matches!(&said[2], Effect::ToNode(_, CtlMsg::Confirm(r)) if *r == run));
}

#[test]
fn final_states_follow_from_what_the_node_reports() {
    let cases = [
        (
            NodeEnd::Ended,
            3,
            0,
            JobState::Failed,
            (3, 0),
            Reason::NonZeroExitCode,
        ),
        (
            NodeEnd::Ended,
            0,
            9,
            JobState::Failed,
            (0, 9),
            Reason::RaisedSignal,
        ),
        (
            NodeEnd::TimeLimit,
            0,
            15,
            JobState::Timeout,
            (0, 0),
            Reason::TimeLimit,
        ),
        (
            NodeEnd::OutOfMemory,
            0,
            0,
            JobState::OutOfMemory,
            (0, 125),
            Reason::OutOfMemory,
        ),
        (
            NodeEnd::BadJob,
            1,
            0,
            JobState::Failed,
            (1, 0),
            Reason::NonZeroExitCode,
        ),
    ];
    for (end, code, signal, state, exit, reason) in cases {
        let mut w = World::new();
        let id = w.submit(batch(1));
        w.report(0, id, end, code, signal);
        assert_eq!(w.state(id), (state, reason), "{end:?}");
        assert_eq!((w.job(id).exit.code, w.job(id).exit.signal), exit);
    }
}

#[test]
fn cancelling_waits_for_the_node_before_reusing_its_cores() {
    let mut w = World::new();
    let a = w.submit(batch(32));
    let b = w.submit(batch(32));
    w.said();
    assert_eq!(w.ask(USER, cancel(a)), OK);
    assert_eq!(w.job(a).state, JobState::Cancelled);
    assert!(w.job(a).is_completing());
    assert_eq!(
        w.state(b).0,
        JobState::Pending,
        "the cores are still in use"
    );
    let run = w.job(a).run();
    let end = CtlMsg::End {
        run,
        cause: EndCause::Cancelled(USER),
    };
    assert!(w.said().contains(&Effect::ToNode(NodeIdx(0), end)));
    // The script trapped SIGTERM and exited 5; the job is cancelled all the same.
    w.report(0, a, NodeEnd::Ended, 5, 0);
    assert_eq!(w.state(a).0, JobState::Cancelled);
    assert_eq!(w.job(a).exit, Exit::default());
    assert_eq!(w.state(b).0, JobState::Running);
    assert_eq!(
        failed(&w.ask(USER, cancel(a))),
        Some(ErrorCode::AlreadyDone)
    );
    assert_eq!(
        failed(&w.ask(USER, cancel(JobId(99)))),
        Some(ErrorCode::InvalidJobId)
    );
    assert_eq!(
        failed(&w.ask(OTHER, cancel(b))),
        Some(ErrorCode::AccessDenied)
    );
}

#[test]
fn a_cancelled_pending_job_never_runs() {
    let mut w = World::new();
    w.submit(batch(32));
    let b = w.submit(batch(32));
    w.said();
    w.now = 5000;
    w.ask(USER, cancel(b));
    let job = w.job(b);
    assert_eq!(
        (job.state, job.start, job.end),
        (JobState::Cancelled, Some(Time(5000)), Some(Time(5000)))
    );
    assert_eq!(job.cancelled_by, Some(USER));
    assert_eq!(w.launches(), []);
}

/// A node may send a guest away by itself. It may be heard before the script's node, whose
/// script had finished: that one must not run again, whoever speaks first.
#[test]
fn a_script_that_was_over_is_not_run_again_for_a_node_that_sent_it_away() {
    for script_first in [true, false] {
        let mut w = World::with(config(2));
        let mut spec = batch(1);
        spec.res.min_nodes = 2;
        spec.res.max_nodes = Some(2);
        spec.res.ntasks = Some(2);
        let id = w.submit(spec);
        let mut reports = [(0, NodeEnd::Ended, 0), (1, NodeEnd::Yielded, 15)];
        if !script_first {
            reports.reverse();
        }
        for (node, end, signal) in reports {
            w.report(node, id, end, 0, signal);
        }
        let job = w.job(id);
        assert_eq!(
            (job.state, job.attempt),
            (JobState::Completed, 0),
            "script first: {script_first}"
        );
    }
}

/// A launch that fails queues a job again even if it may not be requeued, and it may still
/// fail while a guest is on its way out. A cancel accepted by then has to stick.
#[test]
fn a_cancel_sticks_when_a_guest_on_its_way_out_then_fails_to_launch() {
    let mut cfg = config(2);
    let mut spare = PartitionConfig::simple("spare", cfg.partitions[0].nodes.clone());
    spare.sharing.spare = true;
    cfg.partitions.push(spare);
    let mut w = World::with(cfg);
    let mut spec = JobSpec {
        partitions: vec!["spare".into()],
        requeue: Some(false),
        ..batch(20)
    };
    (spec.res.min_nodes, spec.res.max_nodes) = (2, Some(2));
    spec.res.ntasks = Some(2);
    let guest = w.submit(spec);
    let mut owner = batch(20);
    owner.partitions = vec!["main".into()];
    w.submit(owner);
    assert_eq!(w.state(guest).0, JobState::Preempted);
    assert_eq!(w.ask(USER, cancel(guest)), OK);
    w.report(1, guest, NodeEnd::BadNode, 0, 0);
    w.report(0, guest, NodeEnd::Yielded, 0, 15);
    let job = w.job(guest);
    assert_eq!((job.state, job.attempt), (JobState::Cancelled, 0));
}

#[test]
fn a_failed_prolog_targets_only_its_own_array_task_and_attempt() {
    let mut w = World::new();
    let id = w.submit(array(2, None));
    let sibling = JobId(id.0 + 1);
    let run = w.job(id).run();
    w.input(Input::PrologFailed(run));
    assert_eq!(
        w.job(id).ending.as_ref().unwrap().cause,
        EndCause::Requeue { hold: true }
    );
    assert_eq!(w.job(sibling).ending, None);
    w.report(0, id, NodeEnd::Ended, 0, 0);
    assert_eq!(w.state(id).1, Reason::JobHeldUser);
    assert_eq!(w.ask(USER, Request::Release(sel(id))), OK);
    w.input(Input::PrologFailed(run));
    assert_eq!(w.job(id).attempt, 1);
    assert_eq!(w.job(id).ending, None);
    assert_eq!(w.job(sibling).ending, None);
}

#[test]
fn begin_time_is_kept_to_the_moment() {
    let mut w = World::new();
    let id = w.submit(JobSpec {
        begin: Some(Time::from_secs(90)),
        ..batch(1)
    });
    assert_eq!(w.state(id).1, Reason::BeginTime);
    w.wait(200);
    assert_eq!(w.job(id).start, Some(Time::from_secs(90)));
}

#[test]
fn requeueing_starts_a_new_attempt_after_the_old_one_is_gone() {
    let mut w = World::new();
    let id = w.submit(batch(1));
    let old = w.job(id).run();
    w.said();
    let requeue = |hold| Request::Requeue {
        jobs: sel(id),
        hold,
        incomplete: false,
    };
    assert_eq!(w.ask(USER, requeue(false)), OK);
    assert!(w.job(id).is_completing());
    assert_eq!(w.launches(), [], "the old attempt is still there");
    w.report(0, id, NodeEnd::Ended, 0, 15);
    let new = Run { attempt: 1, ..old };
    assert_eq!(w.launches(), [(0, new)]);
    // A late repeat of the old report changes nothing.
    w.report_run(0, old, NodeEnd::Ended, 1, 0);
    assert_eq!(w.state(id).0, JobState::Running);

    w.ask(USER, requeue(true));
    w.report(0, id, NodeEnd::Ended, 0, 15);
    assert_eq!(w.state(id), (JobState::Pending, Reason::JobHeldUser));
    let interactive = w.ask_on(3, USER, Request::Submit(Box::new(srun(1))));
    let Reply::Submitted { job, .. } = interactive else {
        panic!("{interactive:?}")
    };
    let refused = Request::Requeue {
        jobs: sel(job),
        hold: true,
        incomplete: true,
    };
    assert_eq!(failed(&w.ask(USER, refused)), Some(ErrorCode::BatchOnly));
}

#[test]
fn all_nodes_of_a_job_end_with_its_script() {
    let mut w = World::with(config(2));
    let id = w.submit(JobSpec {
        res: Resources {
            min_nodes: 2,
            max_nodes: Some(2),
            ..batch(1).res
        },
        ..batch(1)
    });
    w.said();
    w.report(0, id, NodeEnd::Ended, 4, 0);
    assert!(w.job(id).is_completing());
    let run = w.job(id).run();
    let cause = EndCause::Done;
    assert!(
        w.said()
            .contains(&Effect::ToNode(NodeIdx(1), CtlMsg::End { run, cause }))
    );
    w.report(1, id, NodeEnd::Ended, 0, 15);
    assert_eq!(w.state(id).0, JobState::Failed);
    assert_eq!(w.job(id).exit, Exit { code: 4, signal: 0 });
}

#[test]
fn suspended_time_does_not_count() {
    let mut w = World::new();
    let id = w.submit(batch(1));
    let suspend = |on| Request::Suspend { jobs: sel(id), on };
    w.wait(10);
    assert_eq!(w.ask(ROOT, suspend(true)), OK);
    assert_eq!(w.state(id).0, JobState::Suspended);
    w.wait(100);
    assert_eq!(w.ask(ROOT, suspend(false)), OK);
    w.wait(5);
    assert_eq!(w.job(id).elapsed(Time(w.now)), Span::from_secs(15));
    assert_eq!(w.ask(ROOT, suspend(true)), OK);
    w.wait(100);
    w.ask(USER, cancel(id));
    w.report(0, id, NodeEnd::Ended, 0, 9);
    assert_eq!(w.state(id).0, JobState::Cancelled);
    assert_eq!(w.job(id).elapsed(Time(w.now)), Span::from_secs(15));
}

#[test]
fn cancelling_a_job_on_its_way_back_to_the_queue_ends_it() {
    let mut w = World::new();
    let id = w.submit(batch(1));
    let requeue = Request::Requeue {
        jobs: sel(id),
        hold: false,
        incomplete: false,
    };
    assert_eq!(w.ask(USER, requeue), OK);
    w.said();
    // The node has not confirmed yet, and the owner changes their mind.
    assert_eq!(w.ask(USER, cancel(id)), OK);
    w.report(0, id, NodeEnd::Ended, 0, 15);
    assert_eq!(w.state(id).0, JobState::Cancelled);
    assert_eq!(w.job(id).attempt, 0);
    assert_eq!(w.launches(), []);

    // The same when the job would go back because its node is taken down.
    let mut w = World::with(config(2));
    let id = w.submit(batch(32));
    let node = w.job(id).alloc.as_ref().unwrap().nodes[0].node.0;
    let down = Request::UpdateNode {
        nodes: vec![format!("n{node}")],
        state: Some(NodeTarget::Down),
        reason: Some("broken fan".into()),
    };
    assert_eq!(w.ask(ROOT, down), OK);
    w.said();
    assert_eq!(w.ask(USER, cancel(id)), OK);
    w.report(node, id, NodeEnd::Ended, 0, 15);
    assert_eq!(w.state(id).0, JobState::Cancelled);
    assert_eq!(w.launches(), []);
}

#[test]
fn a_missing_leader_cannot_be_treated_as_a_peer_that_never_started() {
    for peer_first in [true, false] {
        let mut w = World::with(config(3));
        let mut spec = batch(2);
        spec.res.min_nodes = 2;
        spec.res.ntasks = Some(2);
        spec.requeue = Some(false);
        let id = w.submit(spec);
        if peer_first {
            w.report(1, id, NodeEnd::BadNode, 1, 0);
            w.restart();
            w.report(0, id, NodeEnd::Lost, 1, 0);
        } else {
            w.report(0, id, NodeEnd::Lost, 1, 0);
            w.report(1, id, NodeEnd::BadNode, 1, 0);
        }
        assert_eq!(w.job(id).attempt, 0);
        assert_eq!(w.job(id).node_end, NodeEnd::Lost);
        assert_eq!(w.state(id).0, JobState::NodeFail);
    }
}

#[test]
fn a_peer_launch_failure_cannot_replay_an_executed_no_requeue_script() {
    for first in [true, false] {
        let mut w = World::with(config(3));
        let mut spec = batch(2);
        spec.res.min_nodes = 2;
        spec.res.ntasks = Some(2);
        spec.requeue = Some(false);
        let id = w.submit(spec);
        if first {
            w.report(1, id, NodeEnd::BadNode, 1, 0);
        }
        w.input(Input::Node {
            conn: ConnId(100),
            node: NodeIdx(0),
            msg: NodeMsg::Report(Box::new(Report {
                run: w.job(id).run(),
                steps: vec![crate::job::Step {
                    id: crate::job::StepId::Batch,
                    name: "batch".into(),
                    start: Time(0),
                    end: Time(1),
                    exit: Exit::default(),
                    state: JobState::Completed,
                    tasks: 1,
                    cpus: 1,
                    nodes: 1,
                    usage: crate::job::Usage::default(),
                }],
                ..Report::default()
            })),
        });
        if !first {
            w.report(1, id, NodeEnd::BadNode, 1, 0);
        }
        w.restart();
        assert_eq!(w.job(id).attempt, 0);
        assert!(w.job(id).end.is_some());
        assert_eq!(w.job(id).steps.len(), 1);
    }
}

#[test]
fn a_launch_failure_after_a_cancel_does_not_run_the_job_again() {
    let mut w = World::new();
    let id = w.submit(JobSpec {
        requeue: Some(false),
        ..batch(1)
    });
    // Taking the node down ends the job; nothing about that would queue it again.
    let down = Request::UpdateNode {
        nodes: vec!["n0".into()],
        state: Some(NodeTarget::Down),
        reason: Some("broken fan".into()),
    };
    assert_eq!(w.ask(ROOT, down), OK);
    assert_eq!(w.ask(USER, cancel(id)), OK);
    w.report(0, id, NodeEnd::BadNode, 0, 0);
    assert_eq!(w.job(id).attempt, 0);
    assert!(w.job(id).end.is_some());
}

/// Which hooks and launches were ordered, as `P`, `E` and `L`.
fn hooks(w: &mut World) -> String {
    let said = w.said().into_iter();
    said.filter_map(|e| match e {
        Effect::Prolog(_) => Some('P'),
        Effect::Epilog(_) => Some('E'),
        Effect::Launch { .. } => Some('L'),
        _ => None,
    })
    .collect()
}

#[test]
fn no_job_is_launched_without_its_prolog_and_every_attempt_has_an_epilog() {
    let mut cfg = config(1);
    cfg.params.ctld_prolog = vec!["/prolog".into()];
    cfg.params.ctld_epilog = vec!["/epilog".into()];
    cfg.params.requeue = true;
    let mut w = World::with(cfg.clone());
    let id = w.submit(batch(1));
    assert_eq!(hooks(&mut w), "PL");
    // The link breaks: the order may be lost, but the prolog is on its way.
    w.lose(0);
    w.hello(0, &[], Vec::new());
    assert_eq!(hooks(&mut w), "L");

    // A new controller knows only that the job was to start, unless the node has it.
    let state = w.core.state().clone();
    let run = w.job(id).run();
    for (running, ordered) in [(vec![], "PL"), (vec![run], "")] {
        let mut again = World {
            core: Core::new(cfg.clone(), state.clone(), Time(w.now)),
            now: w.now,
            effects: Vec::new(),
            log: Vec::new(),
            initial: state.clone(),
            hardware: hardware(),
        };
        again.hello(0, &running, Vec::new());
        assert_eq!(hooks(&mut again), ordered);
        again.lose(0);
        again.hello(0, &[], Vec::new());
        assert_eq!(hooks(&mut again), "L");
        let requeue = Request::Requeue {
            jobs: sel(id),
            hold: false,
            incomplete: false,
        };
        assert_eq!(again.ask(USER, requeue), OK);
        again.report(0, id, NodeEnd::Ended, 0, 15);
        assert_eq!(hooks(&mut again), "EPL");
        again.done(id);
        assert_eq!(hooks(&mut again), "E");
    }
}
