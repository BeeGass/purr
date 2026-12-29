//! Taking cancellations back.

use super::*;
use crate::msg::{Back, Restored};

fn undo(jobs: &[JobId]) -> Request {
    Request::Undo(jobs.iter().map(|&j| JobSel::job(j)).collect())
}

/// What `Undo` brought back, and the codes of what it could not.
fn undone(reply: Reply) -> (Vec<Restored>, Vec<ErrorCode>) {
    match reply {
        Reply::Undone { back, failed } => (back, failed.iter().map(|(_, e)| e.code).collect()),
        other => panic!("{other:?}"),
    }
}

fn how(back: &[Restored]) -> Vec<(u32, Back, Option<u32>)> {
    back.iter()
        .map(|r| (r.job.0, r.how, r.after.map(|a| a.0)))
        .collect()
}

fn code(reply: Reply) -> Vec<ErrorCode> {
    undone(reply).1
}

fn window(secs: i64) -> World {
    let mut cfg = config(1);
    cfg.params.undo_window = Some(Span::from_secs(secs));
    World::with(cfg)
}

#[test]
fn a_hard_window_expires_at_the_exact_cutoff_even_when_still_retained() {
    let mut w = window(30);
    let first = w.submit(batch(32));
    let before = w.submit(batch(32));
    let at = w.submit(batch(32));
    let later = w.submit(batch(32));
    let priority = w.job(before).priority;
    w.wait(5);
    w.ask(USER, cancel(before));
    w.ask(USER, cancel(at));
    w.restart();
    w.now += 29_999;
    assert_eq!(
        how(&undone(w.ask(USER, undo(&[before]))).0),
        [(before.0, Back::Waiting, None)]
    );
    assert_eq!(
        (w.job(before).eligible, w.job(before).priority),
        (Time(0), priority)
    );
    w.now += 1;
    for uid in [USER, ROOT] {
        assert_eq!(code(w.ask(uid, undo(&[at]))), [ErrorCode::JobState]);
    }
    assert_eq!(w.state(at).0, JobState::Cancelled);
    w.done(first);
    assert_eq!(w.state(before).0, JobState::Running);
    assert_eq!(w.state(later).0, JobState::Pending);
}

#[test]
fn zero_disables_even_immediate_undo_and_an_admin_hold_survives_restore() {
    let mut w = window(0);
    let blocker = w.submit(batch(32));
    let held = w.submit(batch(1));
    w.ask(
        ROOT,
        Request::Hold {
            jobs: sel(held),
            as_user: false,
        },
    );
    w.ask(USER, cancel(held));
    assert_eq!(code(w.ask(USER, undo(&[]))), [ErrorCode::JobState]);
    assert_eq!(code(w.ask(ROOT, undo(&[held]))), [ErrorCode::JobState]);
    let mut cfg = w.core.config().clone();
    cfg.params.undo_window = Some(Span::from_secs(15));
    let mut w = w.reconfigure(cfg, false);
    w.wait(14);
    w.restart();
    assert_eq!(
        how(&undone(w.ask(USER, undo(&[held]))).0),
        [(held.0, Back::Waiting, None)]
    );
    w.done(blocker);
    assert_eq!(w.state(held), (JobState::Pending, Reason::JobHeldAdmin));
    assert_eq!(
        failed(&w.ask(USER, Request::Release(sel(held)))),
        Some(ErrorCode::AccessDenied)
    );
    assert_eq!(w.ask(ROOT, Request::Release(sel(held))), OK);
    assert_eq!(w.state(held).0, JobState::Running);
}

#[test]
fn a_slow_cleanup_does_not_grant_another_window_after_recovery() {
    let mut w = window(30);
    let slow = w.submit(batch(1));
    let finished = w.submit(batch(1));
    let earlier = w.submit(batch(1));
    w.wait(5);
    for id in [slow, finished, earlier] {
        w.ask(USER, cancel(id));
    }
    w.wait(20);
    w.restart();
    // A repeated cancel while the same run stops does not renew its window.
    w.ask(USER, cancel(slow));
    w.done(finished);
    w.done(earlier);
    // Exercise both replay and a serialized snapshot of the completed cancellations.
    let bytes = postcard::to_stdvec(w.core.state()).unwrap();
    w.core.st = postcard::from_bytes(&bytes).unwrap();
    w.restart();
    w.wait(9);
    assert_eq!(
        how(&undone(w.ask(USER, undo(&[earlier]))).0),
        [(earlier.0, Back::Restarted, None)]
    );
    assert!(!w.core.state().cancelled_at.contains_key(&earlier));
    w.wait(1);
    assert!(w.job(slow).is_completing());
    assert_eq!(
        code(w.ask(USER, undo(&[slow, finished]))),
        [ErrorCode::JobState; 2]
    );
    w.done(slow);
    assert_eq!(code(w.ask(USER, undo(&[slow]))), [ErrorCode::JobState]);
    assert_eq!(w.core.state().cancelled_at[&slow], Time::from_secs(5));
    w.wait(310);
    assert!(w.core.state().cancelled_at.is_empty());
}

#[test]
fn a_missing_legacy_cancellation_time_cannot_extend_a_hard_window() {
    let mut w = window(30);
    let id = w.submit(batch(1));
    w.ask(USER, cancel(id));
    w.done(id);
    w.core.st.cancelled_at.clear();
    w.restart();
    assert_eq!(code(w.ask(USER, undo(&[id]))), [ErrorCode::JobState]);
    let mut cfg = w.core.config().clone();
    cfg.params.undo_window = None;
    let mut w = w.reconfigure(cfg, false);
    assert_eq!(
        how(&undone(w.ask(USER, undo(&[id]))).0),
        [(id.0, Back::Restarted, None)]
    );
}

#[test]
fn a_long_window_retains_cancelled_jobs_and_dependents_past_min_job_age() {
    let mut cfg = config(1);
    cfg.params.min_job_age = Span::from_secs(2);
    cfg.params.undo_window = Some(Span::from_secs(90));
    let mut w = World::with(cfg);
    let first = w.submit(batch(32));
    let child = w.submit(killed(after(vec![DepTerm::AfterOk(first.into())])));
    w.ask(USER, cancel(first));
    w.done(first);
    w.wait(89);
    w.restart();
    assert_eq!(
        how(&undone(w.ask(USER, undo(&[first]))).0),
        [
            (first.0, Back::Restarted, None),
            (child.0, Back::Waiting, Some(first.0)),
        ]
    );
    assert_eq!(w.state(child), (JobState::Pending, Reason::Dependency));
}

#[test]
fn restoring_a_parent_cannot_revive_an_expired_dependent() {
    let mut w = window(30);
    let first = w.submit(batch(32));
    let child = w.submit(killed(after(vec![DepTerm::AfterOk(first.into())])));
    w.ask(USER, cancel(first));
    w.done(first);
    assert_eq!(w.state(child).0, JobState::Cancelled);
    w.wait(25);
    assert_eq!(
        w.ask(
            USER,
            Request::Requeue {
                jobs: sel(first),
                hold: false,
                incomplete: false
            }
        ),
        OK
    );
    assert!(!w.core.state().cancelled_at.contains_key(&first));
    w.ask(USER, cancel(first));
    w.done(first);
    w.wait(5);
    w.restart();
    assert_eq!(
        how(&undone(w.ask(USER, undo(&[first]))).0),
        [(first.0, Back::Restarted, None)]
    );
    assert_eq!(code(w.ask(USER, undo(&[child]))), [ErrorCode::JobState]);
    assert_eq!(w.state(child).0, JobState::Cancelled);
}

#[test]
fn a_dependent_cannot_reclaim_a_reused_key_or_an_interactive_client() {
    let mut w = window(30);
    let first = w.submit(batch(32));
    let dependent = || killed(after(vec![DepTerm::AfterOk(first.into())]));
    let keyed = w.submit(JobSpec {
        key: Some("analysis".into()),
        ..dependent()
    });
    let interactive = w.submit(JobSpec {
        kind: JobKind::Run,
        ..dependent()
    });
    w.ask(USER, cancel(first));
    w.done(first);
    let replacement = w.submit(JobSpec {
        key: Some("analysis".into()),
        hold: true,
        ..batch(1)
    });
    assert_ne!(replacement, keyed);
    assert_eq!(
        how(&undone(w.ask(USER, undo(&[first]))).0),
        [(first.0, Back::Restarted, None)]
    );
    for id in [keyed, interactive] {
        assert_eq!(w.state(id).0, JobState::Cancelled);
    }
    assert_eq!(
        code(w.ask(USER, undo(&[keyed, interactive]))),
        [ErrorCode::KeyReused, ErrorCode::BatchOnly]
    );
}

#[test]
fn a_waiting_job_comes_back_where_it_was() {
    let mut w = World::new();
    let first = w.submit(batch(32));
    w.wait(5);
    let second = w.submit(batch(32));
    w.wait(5);
    let third = w.submit(batch(32));
    let before = w.job(second).clone();
    w.ask(USER, cancel(second));
    assert_eq!(w.state(second).0, JobState::Cancelled);
    w.wait(20);

    let (back, failed) = undone(w.ask(USER, undo(&[second])));
    assert_eq!(
        (how(&back), failed),
        (vec![(second.0, Back::Waiting, None)], Vec::new())
    );
    let job = w.job(second).clone();
    assert_eq!(
        (
            job.state,
            job.attempt,
            job.priority,
            job.submit,
            job.eligible
        ),
        (
            JobState::Pending,
            0,
            before.priority,
            before.submit,
            before.eligible
        )
    );
    assert_eq!((job.start, job.end, job.cancelled_by), (None, None, None));
    assert!(w.core.state().outcome(second).is_none());
    // It is ahead of the job that came after it, as it was.
    w.done(first);
    assert_eq!(w.state(second).0, JobState::Running);
    assert_eq!(w.state(third).0, JobState::Pending);
}

#[test]
fn a_job_that_ran_starts_again_from_the_beginning() {
    let mut w = World::new();
    let id = w.submit(batch(32));
    w.ask(USER, cancel(id));
    w.done(id);
    assert_eq!(w.state(id).0, JobState::Cancelled);
    let waiting = w.submit(batch(32));
    assert_eq!(w.state(waiting).0, JobState::Running);
    w.launches();

    let (back, _) = undone(w.ask(USER, undo(&[id])));
    assert_eq!(how(&back), [(id.0, Back::Restarted, None)]);
    let job = w.job(id);
    assert_eq!((job.state, job.attempt), (JobState::Pending, 1));
    w.done(waiting);
    assert_eq!(w.state(id).0, JobState::Running);
    let again = Run {
        job: id,
        attempt: 1,
    };
    assert_eq!(w.launches(), [(0, again)]);
    // The attempt that was cancelled has a record of its own.
    w.done(id);
    assert_eq!(w.state(id).0, JobState::Completed);
}

#[test]
fn a_job_that_is_still_ending_is_queued_again_once_it_is_gone() {
    let mut w = World::new();
    let id = w.submit(batch(32));
    w.ask(USER, cancel(id));
    assert_eq!(w.state(id).0, JobState::Cancelled);
    assert!(w.job(id).is_completing());

    let (back, _) = undone(w.ask(USER, undo(&[])));
    assert_eq!(how(&back), [(id.0, Back::Stopping, None)]);
    let job = w.job(id);
    assert_eq!((job.state, job.cancelled_by), (JobState::Running, None));
    assert!(job.is_completing());
    w.said();
    w.done(id);
    assert_eq!((w.state(id).0, w.job(id).attempt), (JobState::Running, 1));
    assert_eq!(
        w.launches(),
        [(
            0,
            Run {
                job: id,
                attempt: 1
            }
        )]
    );
}

#[test]
fn what_waited_for_it_comes_back_with_it() {
    let mut w = World::new();
    let first = w.submit(batch(32));
    let second = w.submit(killed(after(vec![DepTerm::AfterOk(first.into())])));
    let third = w.submit(killed(after(vec![DepTerm::AfterOk(second.into())])));
    // One that would have run had the first failed has run already, and stays.
    let other = w.submit(killed(after(vec![DepTerm::AfterNotOk(first.into())])));
    w.ask(USER, cancel(first));
    assert_eq!(
        w.state(second).0,
        JobState::Pending,
        "not before the first is over"
    );
    w.done(first);
    for id in [second, third] {
        assert_eq!(
            w.state(id),
            (JobState::Cancelled, Reason::DependencyNeverSatisfied)
        );
    }
    assert_eq!(w.state(other).0, JobState::Running);

    let (back, failed) = undone(w.ask(USER, undo(&[first])));
    assert_eq!(
        how(&back),
        [
            (first.0, Back::Restarted, None),
            (second.0, Back::Waiting, Some(first.0)),
            (third.0, Back::Waiting, Some(second.0)),
        ]
    );
    assert_eq!(failed, Vec::new());
    for id in [second, third] {
        assert_eq!(w.state(id), (JobState::Pending, Reason::Dependency));
    }
    assert_eq!(w.state(other).0, JobState::Running);
    w.done(other);
    w.done(first);
    assert_eq!(w.state(second).0, JobState::Running);
}

#[test]
fn a_job_that_waits_for_another_failed_one_stays_cancelled() {
    let mut w = World::new();
    let first = w.submit(batch(32));
    let failed_before = w.submit(batch(32));
    let both = w.submit(killed(after(vec![
        DepTerm::AfterOk(first.into()),
        DepTerm::AfterOk(failed_before.into()),
    ])));
    w.ask(USER, cancel(failed_before));
    assert_eq!(w.state(both).0, JobState::Cancelled);
    w.ask(USER, cancel(first));
    w.done(first);
    let (back, _) = undone(w.ask(USER, undo(&[first])));
    assert_eq!(how(&back), [(first.0, Back::Restarted, None)]);
    assert_eq!(w.state(both).0, JobState::Cancelled);
    // Asked for by name it says what stands in the way.
    assert_eq!(code(w.ask(USER, undo(&[both]))), [ErrorCode::Dependency]);
    // With the one it waits for it comes back.
    let (back, _) = undone(w.ask(USER, undo(&[both, failed_before])));
    assert_eq!(
        how(&back),
        [
            (failed_before.0, Back::Waiting, None),
            (both.0, Back::Waiting, None)
        ]
    );
    assert_eq!(w.state(both), (JobState::Pending, Reason::Dependency));
}

#[test]
fn without_ids_it_is_what_the_caller_cancelled_last() {
    let mut w = World::new();
    let nothing = w.ask(USER, undo(&[]));
    assert_eq!(failed(&nothing), Some(ErrorCode::InvalidJobId));
    w.submit(batch(32));
    let waiting: Vec<JobId> = (0..3).map(|_| w.submit(batch(1))).collect();
    let theirs = w.submit_as(OTHER, batch(1));
    w.ask(USER, cancel(waiting[0]));
    w.ask(
        USER,
        Request::Cancel {
            jobs: waiting[1..].iter().map(|&j| JobSel::job(j)).collect(),
            signal: None,
            scope: SignalScope::Steps,
        },
    );
    w.ask(OTHER, cancel(theirs));
    let (back, _) = undone(w.ask(USER, undo(&[])));
    let ids: Vec<JobId> = back.iter().map(|r| r.job).collect();
    assert_eq!(ids, waiting[1..]);
    assert_eq!(w.state(waiting[0]).0, JobState::Cancelled);
    assert_eq!(w.state(theirs).0, JobState::Cancelled);
    // A second time there is nothing left to bring back.
    assert_eq!(code(w.ask(USER, undo(&[]))), [ErrorCode::JobState; 2]);
}

#[test]
fn only_what_can_and_may_come_back_does() {
    let mut w = World::new();
    w.submit(batch(32));
    let waiting = w.submit(batch(1));
    // Somebody else cannot, an operator can.
    w.ask(ROOT, cancel(waiting));
    assert_eq!(
        code(w.ask(USER, undo(&[waiting]))),
        [ErrorCode::AccessDenied]
    );
    assert_eq!(
        code(w.ask(OTHER, undo(&[waiting]))),
        [ErrorCode::AccessDenied]
    );
    assert_eq!(how(&undone(w.ask(ROOT, undo(&[waiting]))).0).len(), 1);
    // What was not cancelled.
    assert_eq!(code(w.ask(USER, undo(&[waiting]))), [ErrorCode::JobState]);
    assert_eq!(
        code(w.ask(USER, undo(&[JobId(999)]))),
        [ErrorCode::InvalidJobId]
    );
    // What ran may only run again if it can bear it.
    let once = w.submit(JobSpec {
        requeue: Some(false),
        hold: false,
        ..batch(1)
    });
    w.wait(1);
    assert_eq!(w.state(once).0, JobState::Pending);
    w.ask(USER, cancel(once));
    assert_eq!(
        how(&undone(w.ask(USER, undo(&[once]))).0).len(),
        1,
        "it never ran"
    );
    let mut w = World::new();
    let once = w.submit(JobSpec {
        requeue: Some(false),
        ..batch(1)
    });
    w.ask(USER, cancel(once));
    assert_eq!(
        code(w.ask(USER, undo(&[once]))),
        [ErrorCode::NotRequeueable]
    );
    // The command of an srun is gone.
    w.done(once);
    let interactive = w.submit(srun(1));
    w.ask(USER, cancel(interactive));
    assert_eq!(
        code(w.ask(USER, undo(&[interactive]))),
        [ErrorCode::BatchOnly]
    );
}

#[test]
fn an_array_comes_back_as_far_as_it_was_cancelled() {
    let mut w = World::new();
    w.submit(batch(32));
    let base = w.submit(array(3, None));
    w.ask(USER, cancel(base));
    let tasks = |w: &World| {
        (base.0..base.0 + 3)
            .map(|i| w.state(JobId(i)).0)
            .collect::<Vec<_>>()
    };
    assert_eq!(tasks(&w), [JobState::Cancelled; 3]);
    let (back, _) = undone(w.ask(USER, undo(&[base])));
    assert_eq!(back.len(), 3);
    assert_eq!(tasks(&w), [JobState::Pending; 3]);
    let one = back[1].array.expect("a task");
    assert_eq!((one.base, one.task), (base, 1));
}

#[test]
fn a_hold_stays_and_a_key_comes_back() {
    let mut w = World::new();
    let spec = JobSpec {
        hold: true,
        key: Some("k".into()),
        ..batch(1)
    };
    let id = w.submit(spec.clone());
    w.ask(USER, cancel(id));
    let (back, _) = undone(w.ask(USER, undo(&[id])));
    assert_eq!(how(&back), [(id.0, Back::Waiting, None)]);
    assert_eq!(w.state(id), (JobState::Pending, Reason::JobHeldUser));
    // The key names this job again.
    let again = w.ask(USER, Request::Submit(Box::new(spec.clone())));
    assert!(matches!(again, Reply::Submitted { job, known: true, .. } if job == id));
    // Once another job has the key, the old one cannot come back.
    w.ask(USER, cancel(id));
    let other = w.submit(spec);
    assert_ne!(other, id);
    assert_eq!(code(w.ask(USER, undo(&[id]))), [ErrorCode::KeyReused]);
}

#[test]
fn a_cancelled_job_stays_long_enough_to_come_back() {
    let mut cfg = config(1);
    cfg.params.min_job_age = Span::from_secs(2);
    let mut w = World::with(cfg);
    let first = w.submit(batch(1));
    let done = w.submit(batch(32));
    let waiting = w.submit(batch(32));
    w.done(first);
    w.ask(USER, cancel(waiting));
    w.ask(USER, cancel(done));
    w.done(done);
    w.wait(30);
    // Those that were cancelled stay although others are forgotten.
    assert!(w.core.state().jobs.get(first).is_none());
    assert!(w.core.state().jobs.get(waiting).is_some());
    let (back, _) = undone(w.ask(USER, undo(&[])));
    assert_eq!(back.len(), 1, "the last one");
    w.done(done);
    w.wait(120);
    assert!(w.core.state().jobs.get(waiting).is_none());
    assert_eq!(
        code(w.ask(USER, undo(&[waiting]))),
        [ErrorCode::InvalidJobId]
    );
}

#[test]
fn a_controller_that_starts_knows_of_no_last_cancel_but_the_jobs() {
    let mut w = World::new();
    w.submit(batch(32));
    let id = w.submit(batch(1));
    w.ask(USER, cancel(id));
    w.restart();
    assert_eq!(
        failed(&w.ask(USER, undo(&[]))),
        Some(ErrorCode::InvalidJobId)
    );
    assert_eq!(how(&undone(w.ask(USER, undo(&[id]))).0).len(), 1);
    assert_eq!(w.state(id).0, JobState::Pending);
}

#[test]
fn a_key_given_up_by_a_later_job_comes_back_with_the_earlier_one() {
    let mut w = World::new();
    w.submit(batch(32));
    let spec = JobSpec {
        key: Some("k".into()),
        ..batch(1)
    };
    let first = w.submit(spec.clone());
    w.ask(USER, cancel(first));
    let later = w.submit(spec.clone());
    w.ask(USER, cancel(later));
    assert_eq!(how(&undone(w.ask(USER, undo(&[first]))).0).len(), 1);
    // The key names the job that is back, and the other cannot come back beside it.
    let again = w.ask(USER, Request::Submit(Box::new(spec)));
    assert!(matches!(again, Reply::Submitted { job, known: true, .. } if job == first));
    assert_eq!(code(w.ask(USER, undo(&[later]))), [ErrorCode::KeyReused]);
}

#[test]
fn undoing_a_still_stopping_job_reclaims_its_released_key() {
    let mut w = World::new();
    let spec = JobSpec {
        key: Some("k".into()),
        requeue: Some(true),
        ..batch(32)
    };
    let first = w.submit(spec.clone());
    assert_eq!(w.state(first).0, JobState::Running);
    assert_eq!(w.ask(USER, cancel(first)), OK);
    assert!(w.job(first).is_completing());

    // A retry is allowed while the first attempt is stopping. Cancel the
    // replacement before it starts so the original can recover the key.
    let later = w.submit(JobSpec {
        hold: true,
        ..spec.clone()
    });
    assert_ne!(first, later);
    assert_eq!(code(w.ask(USER, undo(&[first]))), [ErrorCode::KeyReused]);
    assert_eq!(w.ask(USER, cancel(later)), OK);
    assert!(w.job(later).end.is_some());
    assert_eq!(
        how(&undone(w.ask(USER, undo(&[first]))).0),
        [(first.0, Back::Stopping, None)]
    );
    let retry = |w: &mut World| {
        assert_eq!(
            w.ask(USER, Request::Submit(Box::new(spec.clone()))),
            Reply::Submitted {
                job: first,
                tasks: 0,
                known: true,
            }
        );
    };
    retry(&mut w);
    w.restart();
    retry(&mut w);
    w.report(0, first, NodeEnd::Ended, 0, 15);
    assert_eq!(w.job(first).attempt, 1);
    retry(&mut w);
}

#[test]
fn a_tied_job_that_comes_back_needs_nobody_who_waits() {
    let mut w = World::new();
    w.submit(batch(32));
    let spec = JobSpec {
        tied: true,
        ..batch(1)
    };
    let Reply::Submitted { job: id, .. } = w.ask_on(5, USER, Request::Submit(Box::new(spec)))
    else {
        panic!("refused");
    };
    w.ask(USER, cancel(id));
    w.input(Input::Closed(ConnId(5)));
    assert_eq!(how(&undone(w.ask(USER, undo(&[id]))).0).len(), 1);
    assert!(!w.job(id).spec.tied);
    // Also a controller that starts again does not wait for its client.
    w.restart();
    w.wait(360);
    assert_eq!(w.state(id).0, JobState::Pending);
}

#[test]
fn a_tied_job_whose_client_left_while_it_was_ending_stays_cancelled() {
    let mut w = World::new();
    let spec = JobSpec {
        tied: true,
        ..batch(1)
    };
    let Reply::Submitted { job: id, .. } = w.ask_on(5, USER, Request::Submit(Box::new(spec)))
    else {
        panic!("refused");
    };
    w.ask(USER, cancel(id));
    w.input(Input::Closed(ConnId(5)));
    assert!(w.job(id).is_completing());
    assert_eq!(code(w.ask(USER, undo(&[id]))), [ErrorCode::JobState]);
    w.done(id);
    assert_eq!(w.state(id).0, JobState::Cancelled);
}
