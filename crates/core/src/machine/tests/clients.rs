//! Interactive and tied jobs: what becomes of them when their client goes, or when a new
//! controller waits for it.

use super::*;

#[test]
fn accounting_contract_client_reports() -> std::io::Result<()> {
    let mut cases = Vec::new();
    for (ordered, timeout_first) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut w = World::with(config(2));
        let mut spec = srun(1);
        spec.res.min_nodes = 2;
        spec.res.max_nodes = Some(2);
        spec.res.ntasks = Some(2);
        let id = JobId(1);
        w.ask_on(5, USER, Request::Submit(Box::new(spec)));
        if ordered {
            w.input(Input::Closed(ConnId(5)));
        }
        let mut reports = [(0, NodeEnd::ClientGone), (1, NodeEnd::TimeLimit)];
        if timeout_first {
            reports.reverse();
        }
        w.report(reports[0].0, id, reports[0].1, 0, 15);
        let cause = w.job(id).ending.as_ref().unwrap().cause;
        w.report(reports[1].0, id, reports[1].1, 0, 15);
        assert_eq!(
            cause,
            if ordered {
                EndCause::ClientGone
            } else {
                EndCause::Done
            }
        );
        let expected = if ordered || timeout_first {
            (JobState::Timeout, Reason::TimeLimit)
        } else {
            (JobState::Cancelled, Reason::ClientGone)
        };
        assert_eq!(w.state(id), expected);
        if !timeout_first {
            cases.push((
                format!("client-reports {}", u8::from(ordered)),
                w.state(id).0.name().into(),
            ));
        }
    }
    lean::compare(&cases)
}

/// The machine of the controller may have been suspended, so that all of it is due at once.
#[test]
fn what_is_overdue_is_dealt_with_in_its_order() {
    let mut w = World::new();
    let id = w.submit(JobSpec {
        kind: JobKind::Alloc,
        ..batch(1)
    });
    // After a restart the client has a minute to come back, and the node five.
    let state = w.core.state().clone();
    w.core = Core::new(config(1), state.clone(), Time(w.now));
    (w.initial, w.log) = (state, Vec::new());
    w.now += 600_000;
    w.flush();
    assert_eq!(w.state(id), (JobState::Cancelled, Reason::ClientGone));
}

#[test]
fn an_interactive_job_ends_with_its_client() {
    let mut w = World::new();
    let first = w.ask_on(5, USER, Request::Submit(Box::new(srun(32))));
    assert_eq!(
        first,
        Reply::Submitted {
            job: JobId(1),
            tasks: 0,
            known: false,
        }
    );
    let said = w.said();
    let started = |e: &Effect| {
        matches!(
            e,
            Effect::Reply(ConnId(5), Reply::Event(JobEvent::Started(_)))
        )
    };
    assert!(said.iter().any(started));
    w.ask_on(6, USER, Request::Submit(Box::new(srun(32))));
    let waiting = Effect::Reply(
        ConnId(6),
        Reply::Event(JobEvent::Waiting(Reason::Resources)),
    );
    assert!(w.said().contains(&waiting));

    w.input(Input::Closed(ConnId(6)));
    assert_eq!(w.state(JobId(2)), (JobState::Cancelled, Reason::ClientGone));
    w.input(Input::Closed(ConnId(5)));
    assert!(w.job(JobId(1)).is_completing());
    w.report(0, JobId(1), NodeEnd::ClientGone, 0, 15);
    assert_eq!(w.state(JobId(1)), (JobState::Cancelled, Reason::ClientGone));
}

#[test]
fn a_job_that_was_over_before_its_client_left_keeps_its_result() {
    let mut w = World::new();
    for conn in [5, 6] {
        w.ask_on(conn, USER, Request::Submit(Box::new(srun(1))));
        w.input(Input::Closed(ConnId(conn)));
    }
    // The node could not say so earlier, for instance because it speaks an older version.
    w.report(0, JobId(1), NodeEnd::Ended, 5, 0);
    assert_eq!(w.state(JobId(1)).0, JobState::Failed);
    assert_eq!(w.job(JobId(1)).exit, Exit { code: 5, signal: 0 });
    // A node that is lost will never say.
    w.lose(0);
    let down = Request::UpdateNode {
        nodes: vec!["n0".into()],
        state: Some(NodeTarget::Down),
        reason: Some("broken fan".into()),
    };
    assert_eq!(w.ask(ROOT, down), OK);
    assert_eq!(w.state(JobId(2)), (JobState::Cancelled, Reason::ClientGone));
}

#[test]
fn a_client_lost_while_its_job_is_ending_changes_nothing() {
    let mut w = World::new();
    w.ask_on(5, USER, Request::Submit(Box::new(srun(1))));
    let down = Request::UpdateNode {
        nodes: vec!["n0".into()],
        state: Some(NodeTarget::Down),
        reason: Some("broken fan".into()),
    };
    assert_eq!(w.ask(ROOT, down), OK);
    w.report(0, JobId(1), NodeEnd::ClientGone, 0, 15);
    assert_eq!(w.state(JobId(1)), (JobState::NodeFail, Reason::NodeDown));
}

#[test]
fn a_client_job_that_never_reached_its_node_has_no_result_to_keep() {
    let mut w = World::new();
    w.ask_on(5, USER, Request::Submit(Box::new(srun(1))));
    // The order to launch is lost with the connection, and then srun goes.
    w.input(Input::Closed(ConnId(5)));
    assert!(w.job(JobId(1)).is_completing());
    w.hello_as(0, &[], Vec::new(), [1; 16], 200);
    assert_eq!(w.state(JobId(1)), (JobState::Cancelled, Reason::ClientGone));
}

#[test]
fn a_tied_script_that_was_over_keeps_its_result_in_whatever_order_its_nodes_report() {
    for script_first in [true, false] {
        let mut w = World::with(config(2));
        let mut spec = JobSpec {
            tied: true,
            ..batch(1)
        };
        spec.res.min_nodes = 2;
        spec.res.max_nodes = Some(2);
        spec.res.ntasks = Some(2);
        w.ask_on(5, USER, Request::Submit(Box::new(spec)));
        w.input(Input::Closed(ConnId(5)));
        assert!(w.job(JobId(1)).is_completing());
        // The script was over before the order arrived; the other node had to be told.
        let mut reports = [(0, NodeEnd::Ended), (1, NodeEnd::ClientGone)];
        if !script_first {
            reports.reverse();
        }
        for (node, end) in reports {
            w.report(node, JobId(1), end, 0, 0);
        }
        assert_eq!(w.state(JobId(1)).0, JobState::Completed, "{script_first}");
    }
}

#[test]
fn an_interactive_job_whose_client_never_returns_is_given_up() {
    let mut w = World::new();
    let salloc = JobSpec {
        kind: JobKind::Alloc,
        ..batch(4)
    };
    for spec in [salloc, srun(4), srun(32)] {
        w.ask_on(9, USER, Request::Submit(Box::new(spec)));
    }
    let [alloc, running, waiting] = [1, 2, 3].map(JobId);
    let mut w = w.reconfigure(config(1), true);
    w.wait(59);
    assert!(!w.job(alloc).is_completing());
    assert_eq!(w.state(waiting).0, JobState::Pending);
    w.wait(2);
    assert!(w.job(alloc).is_completing());
    assert_eq!(w.state(waiting).0, JobState::Cancelled);
    // The node knows whether the client of a running step is there.
    assert_eq!(w.state(running).0, JobState::Running);
    assert!(!w.job(running).is_completing());
}

#[test]
fn a_reservation_made_by_salloc_is_given_back_with_its_exit_code() {
    let mut w = World::new();
    let spec = JobSpec {
        kind: JobKind::Alloc,
        ..batch(4)
    };
    w.ask_on(9, USER, Request::Submit(Box::new(spec)));
    let exit = Exit { code: 3, signal: 0 };
    let give_back = Request::Relinquish {
        job: JobId(1),
        exit,
    };
    assert_eq!(w.ask_on(9, USER, give_back), OK);
    w.input(Input::Closed(ConnId(9)));
    w.report(0, JobId(1), NodeEnd::Ended, 0, 0);
    assert_eq!(w.state(JobId(1)).0, JobState::Failed);
    assert_eq!(w.job(JobId(1)).exit, exit);
}

#[test]
fn killing_what_is_left_does_not_change_the_result() {
    // The command of an salloc succeeded while a step of it was still running.
    let mut w = World::new();
    let spec = JobSpec {
        kind: JobKind::Alloc,
        ..batch(4)
    };
    w.ask_on(9, USER, Request::Submit(Box::new(spec)));
    let give_back = Request::Relinquish {
        job: JobId(1),
        exit: Exit::default(),
    };
    assert_eq!(w.ask_on(9, USER, give_back), OK);
    w.report(0, JobId(1), NodeEnd::Ended, 0, 15);
    assert_eq!(w.state(JobId(1)).0, JobState::Completed);

    // A task of an srun failed, which ends the others with a signal.
    let mut w = World::with(config(2));
    let mut two = srun(1);
    two.res.min_nodes = 2;
    two.res.max_nodes = Some(2);
    two.tasks.kill_on_bad_exit = true;
    let id = w.submit(two);
    w.report(0, id, NodeEnd::Ended, 4, 0);
    w.report(1, id, NodeEnd::Ended, 0, 15);
    assert_eq!(w.state(id), (JobState::Failed, Reason::NonZeroExitCode));
    assert_eq!(w.job(id).exit, Exit { code: 4, signal: 0 });
}

#[test]
fn reattaching_to_a_batch_job_does_not_tie_it_to_the_caller() {
    let mut w = World::new();
    let id = w.submit(batch(1));
    w.ask_on(5, ROOT, Request::Reattach(id));
    w.input(Input::Closed(ConnId(5)));
    assert!(!w.job(id).is_completing(), "a batch job needs no client");
}

#[test]
fn a_tied_job_that_is_ending_when_its_client_goes_is_not_taken_for_failed() {
    let mut w = World::new();
    // Long after the controller started, so that no client can still be on its way back.
    w.wait(100);
    let mut spec = batch(1);
    spec.tied = true;
    let id = match w.ask_on(7, USER, Request::Submit(Box::new(spec))) {
        Reply::Submitted { job, .. } => job,
        other => panic!("{other:?}"),
    };
    let down = Request::UpdateNode {
        nodes: vec!["n0".into()],
        state: Some(NodeTarget::Down),
        reason: Some("broken".into()),
    };
    assert_eq!(w.ask(ROOT, down), OK);
    w.input(Input::Closed(ConnId(7)));
    // The node was told to end the job because it failed, and says nothing of clients.
    w.report(0, id, NodeEnd::Ended, 0, 15);
    assert_eq!(w.state(id), (JobState::Cancelled, Reason::ClientGone));
    assert_eq!(w.job(id).attempt, 0);
}

#[test]
fn a_job_queued_again_is_not_ended_for_a_client_that_it_no_longer_has() {
    let mut w = World::new();
    let mut spec = batch(1);
    spec.tied = true;
    let id = match w.ask_on(7, USER, Request::Submit(Box::new(spec))) {
        Reply::Submitted { job, .. } => job,
        other => panic!("{other:?}"),
    };
    // A new controller waits a while for the clients of tied jobs.
    let cfg = w.core.config().clone();
    let mut w = w.reconfigure(cfg, true);
    w.done(id);
    let again = Request::Requeue {
        jobs: sel(id),
        hold: false,
        incomplete: false,
    };
    assert_eq!(w.ask(USER, again), OK);
    w.wait(120);
    assert_eq!(w.state(id).0, JobState::Running, "{:?}", w.job(id));
}
