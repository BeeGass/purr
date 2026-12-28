use super::*;
use crate::job::Hold;
use crate::work::Update;

fn cooperative() -> JobSpec {
    JobSpec {
        save_and_yield: true,
        requeue: Some(true),
        ..batch(2)
    }
}

fn update(run: Run, update: Update) -> Request {
    Request::Work { run, update }
}

#[test]
fn a_checkpoint_belongs_to_one_attempt_and_survives_recovery() {
    let mut w = World::new();
    let id = w.submit(cooperative());
    let run = w.job(id).run();
    let save = || update(run, Update::Checkpoint("step-40".into()));
    assert_eq!(failed(&w.ask(USER, save())), Some(ErrorCode::JobState));
    assert_eq!(w.ask(USER, update(run, Update::Yield)), OK);
    assert_eq!(failed(&w.ask(OTHER, save())), Some(ErrorCode::AccessDenied));
    assert_eq!(w.ask(USER, save()), OK);
    assert_eq!(w.ask(USER, save()), OK);
    assert_eq!(
        failed(&w.ask(USER, update(run, Update::Checkpoint("other".into())))),
        Some(ErrorCode::Invalid)
    );
    w.restart();
    assert!(w.job(id).holds_resources());
    w.report(0, id, NodeEnd::Yielded, 0, 0);
    let new = w.job(id).run();
    assert_eq!(new.attempt, 1);
    assert!(
        w.said()
            .iter()
            .any(|e| matches!(e, Effect::Launch { info,.. }
        if info.run == new && info.resume_from.as_deref() == Some("step-40")))
    );
    assert_eq!(w.ask(USER, update(new, Update::Yield)), OK);
    assert_eq!(failed(&w.ask(USER, save())), Some(ErrorCode::JobState));
    w.report(0, id, NodeEnd::Yielded, 0, 9);
    assert_eq!(w.state(id), (JobState::Pending, Reason::JobHeldUser));
}

#[test]
fn checkpoint_and_reclamation_holds_cannot_downgrade_an_admin_hold() {
    for reclaimed in [false, true] {
        let mut w = World::new();
        let id = w.submit(cooperative());
        let run = w.job(id).run();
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
        if reclaimed {
            let work = crate::work::Work {
                reclaimed: Some(run.attempt),
                ..crate::work::Work::default()
            };
            w.core
                .record_work(run, Box::new(work), crate::work::Notice::Reclaimed);
        }
        assert_eq!(w.ask(USER, update(run, Update::Yield)), OK);
        if reclaimed {
            assert_eq!(
                w.ask(USER, update(run, Update::Checkpoint("ready".into()))),
                OK
            );
        }
        w.report(0, id, NodeEnd::Yielded, 0, 0);
        w.restart();
        assert_eq!(w.state(id), (JobState::Pending, Reason::JobHeldAdmin));
        assert_eq!(w.job(id).hold, Some(Hold::Admin));
        assert_eq!(
            failed(&w.ask(USER, Request::Release(sel(id)))),
            Some(ErrorCode::AccessDenied)
        );
        assert_eq!(w.ask(ROOT, Request::Release(sel(id))), OK);
        assert_eq!(w.state(id).0, JobState::Running);
    }
}

#[test]
fn a_lost_secondary_counts_once_in_either_report_order_during_a_save() {
    for script_first in [false, true] {
        for end in [NodeEnd::Yielded, NodeEnd::Ended] {
            let mut cfg = config(2);
            cfg.params.max_requeue = 0;
            let mut w = World::with(cfg);
            let mut spec = cooperative();
            (spec.res.min_nodes, spec.res.max_nodes, spec.res.ntasks) = (2, Some(2), Some(2));
            let id = w.submit(spec);
            let run = w.job(id).run();
            assert_eq!(w.ask(USER, update(run, Update::Yield)), OK);
            assert_eq!(
                w.ask(USER, update(run, Update::Checkpoint("saved".into()))),
                OK
            );
            if script_first {
                w.report(0, id, end, 0, 0);
            }
            w.lose(1);
            w.hello_as(1, &[], Vec::new(), [2; 16], 200);
            if !script_first {
                w.report(0, id, end, 0, 0);
            }
            w.restart();
            if end == NodeEnd::Ended {
                assert_eq!(w.state(id).0, JobState::Completed, "natural exit");
                assert_eq!(w.job(id).attempt, 0);
            } else {
                assert_eq!(w.job(id).attempt, 1);
                assert_eq!(w.job(id).launch_failures, 1);
                assert_eq!(w.state(id), (JobState::Pending, Reason::JobRequeuedHeld));
                assert_eq!(w.job(id).hold, Some(Hold::Admin));
            }
        }
    }
}

#[test]
fn a_repeated_launch_keeps_the_grace_announced_before_reconfiguration() {
    for original in [0, 31] {
        let mut cfg = config(1);
        cfg.params.kill_wait = Span::from_secs(original);
        cfg.partitions[0].sharing.grace = Span(0);
        let mut w = World::with(cfg.clone());
        let id = w.submit(cooperative());
        let first = w.job(id).run();
        let launch = |w: &mut World| {
            w.said().into_iter().find_map(|e| match e {
                Effect::Launch { info, .. } if info.run == first => Some(info.sharing.grace),
                _ => None,
            })
        };
        assert_eq!(launch(&mut w), Some(Span::from_secs(original)));
        w.lose(0);
        cfg.params.kill_wait = Span::from_secs(1);
        w.input(Input::Configured(Box::new(cfg)));
        w.hello(0, &[], Vec::new());
        assert_eq!(launch(&mut w), Some(Span::from_secs(original)));
    }
}

#[test]
fn a_new_checkpoint_interval_requires_an_advancing_count() {
    let mut w = World::new();
    let id = w.submit(cooperative());
    let run = w.job(id).run();
    let n = std::num::NonZeroU64::new(10).unwrap();
    assert_eq!(w.ask(USER, update(run, Update::Progress(2))), OK);
    let duplicate = w.ask(USER, update(run, Update::Interval(2, n)));
    assert_eq!(failed(&duplicate), Some(ErrorCode::Invalid));
    assert_eq!(w.ask(USER, update(run, Update::Interval(3, n))), OK);
    assert_eq!(w.ask(USER, update(run, Update::Interval(3, n))), OK);
    assert_eq!(
        w.job(id).work.as_ref().unwrap().sample(0).unwrap().every,
        Some(n)
    );
}

#[test]
fn a_cancel_after_confirmation_still_wins() {
    let mut w = World::new();
    let id = w.submit(cooperative());
    let run = w.job(id).run();
    assert_eq!(w.ask(USER, update(run, Update::Yield)), OK);
    assert_eq!(
        w.ask(USER, update(run, Update::Checkpoint("saved".into()))),
        OK
    );
    w.ask(USER, cancel(id));
    w.report(0, id, NodeEnd::Yielded, 0, 0);
    assert_eq!(w.state(id).0, JobState::Cancelled);
}

#[test]
fn a_stalled_job_gets_one_save_request_despite_repeated_reports_and_restart() {
    let mut w = World::new();
    let id = w.submit(JobSpec {
        stall_after: Some(Span::from_secs(10)),
        ..cooperative()
    });
    let run = w.job(id).run();
    w.wait(4);
    assert_eq!(w.ask(USER, update(run, Update::Progress(18))), OK);
    let report = w.job(id).work.as_ref().unwrap().sample(0).unwrap();
    assert_eq!(report.rate, Some(4500));
    w.wait(4);
    assert_eq!(w.ask(USER, update(run, Update::Progress(18))), OK);
    assert_eq!(
        failed(&w.ask(USER, update(run, Update::Progress(17)))),
        Some(ErrorCode::Invalid)
    );
    w.restart();
    w.wait(5);
    assert_eq!(w.state(id).0, JobState::Running);
    w.wait(1);
    assert_eq!(w.state(id).0, JobState::Preempted);
    assert_eq!(w.job(id).work.as_ref().unwrap().stalled, Some(run.attempt));
    w.wait(30);
    assert_eq!(
        w.said()
            .iter()
            .filter(|e| matches!(
                e,
                Effect::ToNode(
                    _,
                    CtlMsg::End {
                        cause: EndCause::Yield,
                        ..
                    }
                )
            ))
            .count(),
        1
    );
}

#[test]
fn stopped_time_does_not_count_as_a_stall() {
    let mut w = World::new();
    let id = w.submit(JobSpec {
        stall_after: Some(Span::from_secs(10)),
        ..cooperative()
    });
    w.wait(3);
    w.ask(
        ROOT,
        Request::Suspend {
            jobs: sel(id),
            on: true,
        },
    );
    w.wait(40);
    w.ask(
        ROOT,
        Request::Suspend {
            jobs: sel(id),
            on: false,
        },
    );
    w.wait(6);
    assert_eq!(w.state(id).0, JobState::Running);
    w.wait(1);
    assert_eq!(w.state(id).0, JobState::Preempted);
}
