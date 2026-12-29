//! Retry decisions belong to the batch script, after every node lets go.

use super::*;
use crate::job::Hold;

fn policy(nodes: u32) -> ClusterConfig {
    let mut cfg = config(nodes);
    cfg.params.requeue_exit = vec![42, 43];
    cfg.params.requeue_exit_hold = vec![43, 44];
    cfg.params.max_requeue = 2;
    cfg
}

fn wide() -> JobSpec {
    let mut spec = batch(1);
    spec.res.min_nodes = 2;
    spec.res.max_nodes = Some(2);
    spec.res.ntasks = Some(2);
    spec
}

#[test]
fn an_unstarted_retry_cannot_charge_its_predecessors_energy_or_publish_its_output() {
    use crate::job::{Energy, Measurements, Tail, Usage};
    let mut w = World::with(policy(1));
    let id = w.submit(JobSpec {
        tail: 128,
        ..batch(1)
    });
    let first = w.job(id).run();
    let report = Report {
        run: first,
        exit: Exit {
            code: 43,
            signal: 0,
        },
        note: Some("first attempt".into()),
        tail: Some(Tail {
            text: b"first".to_vec(),
            bytes: 5,
        }),
        usage: Usage {
            user_us: 123,
            measurements: Some(Measurements {
                energy: Some(Energy {
                    mj: 91,
                    observed_us: 100,
                }),
                ..Measurements::default()
            }),
            ..Usage::default()
        },
        ..Report::default()
    };
    w.input(Input::Node {
        node: NodeIdx(0),
        conn: ConnId(100),
        msg: NodeMsg::Report(Box::new(report)),
    });
    assert!(w.said().iter().any(|e|matches!(e,Effect::History(j) if j.run()==first && j.usage.user_us==123 && j.tail.is_some())));
    let held = w.job(id);
    assert_eq!(held.exit.code, 43);
    assert_eq!(held.usage, Usage::default());
    assert_eq!(held.tail, None);
    assert_eq!(held.note, None);
    assert_eq!(held.machines.len(), 0);
    w.restart();
    assert_eq!(w.ask(USER, cancel(id)), OK);
    let last = w.job(id);
    assert_eq!(last.attempt, 1);
    assert_eq!(last.usage, Usage::default());
    assert_eq!(last.state, JobState::Cancelled);
    assert_eq!(last.tail, None);
    assert_eq!(last.steps.len(), 0);
    assert_eq!(last.machines.len(), 0);
}

#[test]
fn the_release_clock_survives_journal_only_recovery_before_dispatch() {
    let mut w = World::with(config(1));
    let blocker = w.submit(batch(32));
    let other = w.submit(JobSpec {
        hold: true,
        ..batch(1)
    });
    w.wait(51);
    assert_eq!(w.ask(USER, Request::Release(sel(other))), OK);
    w.wait(7);
    let mut replay = w.initial.clone();
    for e in &w.log {
        replay.apply(e).unwrap();
    }
    assert_eq!(
        replay.jobs.get(other).unwrap().eligible,
        Time::from_secs(51)
    );
    w.core.st = replay;
    w.restart();
    w.done(blocker);
    assert_eq!(w.job(other).state, JobState::Running);
    assert_eq!(w.job(other).eligible, Time::from_secs(51));
}

#[test]
fn a_recovered_clock_cannot_backdate_a_release_or_dependency() {
    let mut w = World::with(config(1));
    w.wait(20);
    let blocker = w.submit(batch(32));
    let other = w.submit(JobSpec {
        hold: true,
        ..batch(1)
    });
    let dependent = w.submit(after(vec![DepTerm::AfterAny(blocker.into())]));
    w.now = 1000;
    w.restart();
    assert_eq!(w.ask(USER, Request::Release(sel(other))), OK);
    w.done(blocker);
    for id in [other, dependent] {
        assert_eq!(w.job(id).eligible, Time::from_secs(20));
    }
}

#[test]
fn only_the_last_attempt_satisfies_dependents_and_watchers() {
    let mut w = World::with(policy(1));
    let id = w.submit(batch(1));
    let ok = w.submit(after(vec![DepTerm::AfterOk(id.into())]));
    let any = w.submit(after(vec![DepTerm::AfterAny(id.into())]));
    w.ask_on(4, USER, Request::Watch(id));
    w.said();
    let first = w.job(id).run();
    w.report(0, id, NodeEnd::Ended, 42, 0);
    assert_eq!(w.job(id).attempt, 1);
    assert_eq!(w.state(id).0, JobState::Running);
    assert_eq!(w.state(ok).1, Reason::Dependency);
    assert_eq!(w.state(any).1, Reason::Dependency);
    let effects = w.said();
    assert!(effects.iter().any(|e| matches!(e, Effect::History(job)
        if job.exit.code == 42 && job.state == JobState::Failed
        && job.reason == Reason::NonZeroExitCode && job.run() == first
        && job.ending.is_none() && job.end.is_some())));
    assert!(effects.contains(&Effect::Reply(ConnId(4), Reply::Event(JobEvent::Requeued))));
    assert!(
        !effects
            .iter()
            .any(|e| matches!(e, Effect::Reply(_, Reply::Event(JobEvent::Finished(_)))))
    );
    w.report_run(0, first, NodeEnd::Ended, 42, 0);
    assert_eq!(
        w.job(id).attempt,
        1,
        "a stale report cannot start a third attempt"
    );
    w.done(id);
    assert_eq!(w.state(id).0, JobState::Completed);
    assert_eq!(w.state(ok).0, JobState::Running);
    assert_eq!(w.state(any).0, JobState::Running);
}

#[test]
fn the_counter_survives_restart_and_is_reset_only_by_release() {
    let mut w = World::with(policy(1));
    let id = w.submit(batch(1));
    w.report(0, id, NodeEnd::Ended, 42, 0);
    w.restart();
    w.report(0, id, NodeEnd::Lost, 0, 0);
    w.wait(10);
    assert_eq!(w.job(id).attempt, 2);
    assert_eq!(w.state(id).0, JobState::Running);
    w.report(0, id, NodeEnd::Ended, 42, 0);
    assert_eq!(w.state(id), (JobState::Pending, Reason::JobRequeuedHeld));
    assert_eq!(w.job(id).hold, Some(Hold::Admin));
    w.restart();
    assert_eq!(w.job(id).launch_failures, 3);
    assert_eq!(
        failed(&w.ask(USER, Request::Release(sel(id)))),
        Some(ErrorCode::AccessDenied)
    );
    assert_eq!(w.ask(ROOT, Request::Release(sel(id))), OK);
    assert_eq!(w.state(id).0, JobState::Running);
    assert_eq!(w.job(id).launch_failures, 0);
    w.report(0, id, NodeEnd::Ended, 42, 0);
    assert_eq!(w.state(id).0, JobState::Running);
    assert_eq!(w.job(id).launch_failures, 1);
}

#[test]
fn a_special_exit_waits_for_the_owner_even_when_both_lists_match() {
    let mut w = World::with(policy(1));
    let id = w.submit(batch(1));
    w.report(0, id, NodeEnd::Ended, 43, 0);
    w.restart();
    assert_eq!(w.job(id).hold, Some(Hold::SpecialExit));
    assert_eq!(w.job(id).exit.code, 43);
    assert_eq!(w.state(id), (JobState::Pending, Reason::JobHeldUser));
    assert_eq!(
        failed(&w.ask(OTHER, Request::Release(sel(id)))),
        Some(ErrorCode::AccessDenied)
    );
    assert_eq!(w.ask(USER, Request::Release(sel(id))), OK);
    assert_eq!(w.job(id).exit, Exit::default());
    assert_eq!(w.state(id).0, JobState::Running);
    assert_eq!(
        w.ask(
            ROOT,
            Request::Hold {
                jobs: sel(id),
                as_user: false
            }
        ),
        OK
    );
    w.report(0, id, NodeEnd::Ended, 44, 0);
    assert_eq!(w.job(id).hold, Some(Hold::Admin));
    assert_eq!(
        failed(&w.ask(USER, Request::Release(sel(id)))),
        Some(ErrorCode::AccessDenied)
    );
}

#[test]
fn the_batch_script_decides_but_a_cancel_during_cleanup_still_wins() {
    let mut w = World::with(policy(2));
    let a = w.submit(wide());
    w.report(1, a, NodeEnd::Ended, 42, 0);
    w.done(a);
    assert_eq!(
        w.state(a).0,
        JobState::Completed,
        "a secondary node cannot request a retry"
    );
    let b = w.submit(wide());
    w.report(0, b, NodeEnd::Ended, 42, 0);
    assert!(w.job(b).is_completing());
    assert_eq!(w.job(b).attempt, 0);
    w.report(1, b, NodeEnd::Ended, 0, 0);
    assert_eq!(w.job(b).attempt, 1);
    let c = w.submit(wide());
    w.report(0, c, NodeEnd::Ended, 43, 0);
    assert_eq!(w.ask(USER, cancel(c)), OK);
    w.report(1, c, NodeEnd::Ended, 0, 0);
    assert_eq!(w.state(c).0, JobState::Cancelled);
    assert_eq!(w.job(c).attempt, 0);
    assert_eq!(w.job(c).hold, None);
}

#[test]
fn signals_timeouts_failed_launches_and_interactive_exits_do_not_match() {
    let mut cfg = policy(1);
    cfg.params.requeue_exit.push(0);
    let mut w = World::with(cfg);
    for (spec, end, code, signal, state) in [
        (batch(1), NodeEnd::Ended, 0, 9, JobState::Failed),
        (batch(1), NodeEnd::TimeLimit, 42, 0, JobState::Timeout),
        (batch(1), NodeEnd::BadJob, 42, 0, JobState::Failed),
        (batch(1), NodeEnd::OutOfMemory, 0, 0, JobState::OutOfMemory),
        (srun(1), NodeEnd::Ended, 42, 0, JobState::Failed),
    ] {
        let id = w.submit(spec);
        w.report(0, id, end, code, signal);
        assert_eq!(w.state(id).0, state);
        assert_eq!(w.job(id).attempt, 0);
    }
    let id = w.submit(batch(1));
    w.ask(USER, cancel(id));
    w.report(0, id, NodeEnd::Ended, 42, 0);
    assert_eq!(w.state(id).0, JobState::Cancelled);
    let id = w.submit(batch(1));
    w.done(id);
    assert_eq!(w.job(id).attempt, 1, "zero must be explicitly listed");
}

#[test]
fn the_current_policy_obeys_the_job_override_and_a_zero_retry_limit() {
    let mut w = World::with(policy(1));
    let strict = w.submit(JobSpec {
        requeue: Some(false),
        ..batch(1)
    });
    w.report(0, strict, NodeEnd::Ended, 43, 0);
    assert_eq!(w.state(strict).0, JobState::Failed);
    let ordinary = w.submit(batch(1));
    let mut cfg = policy(1);
    cfg.params.requeue = false;
    cfg.params.max_requeue = 0;
    w.input(Input::Configured(Box::new(cfg)));
    w.report(0, ordinary, NodeEnd::Ended, 42, 0);
    assert_eq!(w.state(ordinary).0, JobState::Failed);
    let yes = w.submit(JobSpec {
        requeue: Some(true),
        ..batch(1)
    });
    w.report(0, yes, NodeEnd::Ended, 42, 0);
    assert_eq!(w.state(yes), (JobState::Pending, Reason::JobRequeuedHeld));
    assert_eq!(w.job(yes).hold, Some(Hold::Admin));
}

#[test]
fn one_array_task_can_wait_for_release_while_its_sibling_finishes() {
    let mut w = World::with(policy(1));
    let first = w.submit(array(2, None));
    let second = JobId(first.0 + 1);
    let follow = w.submit(after(vec![DepTerm::AfterAny(first.into())]));
    w.report(0, first, NodeEnd::Ended, 43, 0);
    w.done(second);
    assert_eq!(w.job(first).hold, Some(Hold::SpecialExit));
    assert_eq!(w.state(second).0, JobState::Completed);
    assert_eq!(w.job(second).attempt, 0);
    assert_eq!(w.state(follow).1, Reason::Dependency);
    assert_eq!(w.ask(USER, Request::Release(sel(first))), OK);
    w.done(first);
    assert_eq!(w.job(first).attempt, 1);
    assert_eq!(w.state(follow).0, JobState::Running);
}

#[test]
fn a_check_with_no_waiter_is_not_run_again() {
    let mut w = World::with(policy(1));
    let id = w.submit(JobSpec {
        tied: true,
        ..batch(1)
    });
    w.input(Input::Closed(ConnId(1)));
    w.report(0, id, NodeEnd::Ended, 42, 0);
    assert_eq!(w.state(id), (JobState::Cancelled, Reason::ClientGone));
    assert_eq!(w.job(id).attempt, 0);
}
