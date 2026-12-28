//! Admission, alarms, backfill and recovery of jobs with absolute deadlines.

use super::*;

const MISSED: (JobState, Reason) = (JobState::Deadline, Reason::Deadline);

fn due(seconds: i64) -> JobSpec {
    JobSpec {
        deadline: Some(Time::from_secs(seconds)),
        ..batch(32)
    }
}

fn update(id: JobId, changes: Vec<JobChange>) -> Request {
    Request::Update {
        jobs: JobSel::job(id),
        changes,
    }
}

#[test]
fn admission_checks_the_effective_limit_and_the_earliest_begin_time() {
    let mut w = World::new();
    let invalid = ErrorCode::InvalidDeadline;
    for request in [
        due(599),
        JobSpec {
            begin: Some(Time::from_secs(10)),
            ..due(609)
        },
        JobSpec {
            limit: Some(Span::UNLIMITED),
            ..due(700)
        },
        JobSpec {
            limit: None,
            ..due(700)
        },
        JobSpec {
            deadline: Some(Time::FAR),
            ..batch(1)
        },
    ] {
        assert_eq!(w.refuse(request.clone()), invalid);
        let test = w.ask(USER, Request::TestSubmit(Box::new(request)));
        assert!(matches!(test, Reply::Refused(e) if e.code == invalid));
    }
    let exact = JobSpec {
        begin: Some(Time::from_secs(10)),
        ..due(610)
    };
    let quote = w.ask(USER, Request::TestSubmit(Box::new(exact.clone())));
    assert!(
        matches!(
            quote,
            Reply::Estimate {
                start: Time(10_000),
                ..
            }
        ),
        "{quote:?}"
    );
    let id = w.submit(exact);
    assert_eq!(id, JobId(1));
    w.wait(10);
    assert_eq!(w.job(id).start, Some(Time::from_secs(10)));
    w.wait(1);
    assert_eq!(w.state(id).0, JobState::Running);
    assert!(
        !w.core
            .timers
            .iter()
            .any(|(_, alarm)| *alarm == Timer::Deadline(id))
    );
}

#[test]
fn a_reservation_start_is_a_hard_bound_for_the_deadline() {
    let mut w = World::new();
    let reservation = crate::msg::ReserveSpec {
        name: Some("course".into()),
        start: Some(Time::from_secs(60)),
        duration: Some(Span::from_mins(30)),
        nodes: Some(vec!["n0".into()]),
        uids: Some(vec![USER]),
        ..crate::msg::ReserveSpec::default()
    };
    assert!(matches!(
        w.ask(ROOT, Request::Reserve(Box::new(reservation))),
        Reply::Reserved(_)
    ));
    let mut spec = due(659);
    spec.res.reservation = Some("course".into());
    assert_eq!(w.refuse(spec.clone()), ErrorCode::InvalidDeadline);
    spec.deadline = Some(Time::from_secs(660));
    let id = w.submit(spec);
    w.wait(60);
    assert_eq!(w.state(id).0, JobState::Running);
}

#[test]
fn default_limits_that_do_not_fit_leave_other_partitions_available() {
    let mut cfg = config(1);
    let mut short = cfg.partitions[0].clone();
    short.name = "short".into();
    short.max_time = Span::from_secs(90);
    cfg.partitions[0].default_time = Some(Span::from_secs(120));
    cfg.partitions.push(short);
    let mut w = World::with(cfg);
    let request = JobSpec {
        limit: None,
        partitions: vec!["main".into(), "short".into()],
        ..due(90)
    };
    let id = w.submit(request);
    assert_eq!(w.job(id).limit, Span::from_secs(90));
    assert_eq!(w.job(id).parts, [PartIdx(1)]);
}

#[test]
fn held_jobs_expire_once_on_the_first_millisecond_that_misses() {
    let mut w = World::new();
    let id = w.submit(JobSpec {
        hold: true,
        ..due(610)
    });
    w.ask_on(8, USER, Request::Watch(id));
    w.said();
    w.wait(10);
    assert_eq!(w.state(id), (JobState::Pending, Reason::JobHeldUser));
    assert_eq!(w.core.next_deadline(), Some(Time(10_001)));
    w.now += 1;
    w.flush();
    assert_eq!(w.state(id), MISSED);
    let job = w.job(id);
    assert!(job.alloc.is_none());
    assert_eq!(job.end, Some(Time(10_001)));
    assert_eq!(job.reason.name(), "DeadLine");
    assert_ne!(job.exit.code, 0);
    let out = w.said();
    assert!(matches!(&out[0], Effect::History(j) if j.id == id && j.state == JobState::Deadline));
    assert!(
        matches!(&out[1], Effect::Reply(ConnId(8), Reply::Event(JobEvent::Finished(j))) if j.id == id)
    );
    w.wait(1);
    assert_eq!(w.said(), []);
    assert_eq!(
        failed(&w.ask(USER, Request::Release(sel(id)))),
        Some(ErrorCode::AlreadyDone)
    );
}

#[test]
fn restarts_rebuild_held_dependency_and_array_deadlines_even_after_downtime() {
    for overdue in [false, true] {
        let mut w = World::new();
        let blocker = w.submit(batch(32));
        let first = w.submit(JobSpec {
            hold: true,
            ..due(610)
        });
        let waits = w.submit(JobSpec {
            deadline: due(610).deadline,
            ..after(vec![DepTerm::AfterAny(blocker.into())])
        });
        let array = w.submit(JobSpec {
            deadline: due(610).deadline,
            ..array(3, Some(1))
        });
        w.now = if overdue { 11_000 } else { 2_000 };
        w.restart();
        if !overdue {
            assert_eq!(w.state(waits).1, Reason::Dependency);
            w.wait(9);
        }
        for id in [first, waits, array, JobId(array.0 + 1), JobId(array.0 + 2)] {
            assert_eq!(w.state(id), MISSED);
            assert!(!w.core.scheduler().is_queued(id));
        }
        w.done(blocker);
        assert_eq!(w.launches(), []);
    }
}

#[test]
fn a_late_forecast_does_not_reserve_resources_or_rule_out_an_early_finish() {
    let mut w = World::new();
    let first = w.submit(batch(16));
    let late = w.ask(USER, Request::TestSubmit(Box::new(due(630))));
    assert!(matches!(late, Reply::Refused(e) if e.code == ErrorCode::InvalidDeadline));
    let urgent = w.submit(due(630));
    assert_eq!(w.state(urgent).0, JobState::Pending);
    assert_eq!(w.core.scheduler().planned(), []);
    assert!(
        w.core
            .explain(urgent, Time(w.now))
            .iter()
            .all(|p| p.start.is_none())
    );
    // This job could not backfill beside a plan at t=600.
    let other = w.submit(JobSpec {
        limit: Some(Span::from_secs(900)),
        ..batch(16)
    });
    assert_eq!(w.state(other).0, JobState::Running);
    w.wait(30);
    w.done(other);
    w.done(first);
    assert_eq!(w.state(urgent).0, JobState::Running);
    assert_eq!(w.job(urgent).start, Some(Time::from_secs(30)));
    w.now += 1;
    w.flush();
    assert_eq!(w.state(urgent).0, JobState::Running);
}

#[test]
fn a_late_release_of_resources_cannot_start_the_job_even_in_the_same_batch() {
    let mut w = World::new();
    let blocker = w.submit(batch(32));
    let id = w.submit(due(603));
    w.said();
    w.now = 3_001;
    w.done(blocker);
    assert_eq!(w.state(id), MISSED);
    assert_eq!(w.launches(), []);
}

#[test]
fn updates_are_atomic_and_rearm_or_remove_the_correct_alarm() {
    let mut w = World::new();
    let id = w.submit(JobSpec {
        hold: true,
        ..due(610)
    });
    let late = vec![
        JobChange::Name("never".into()),
        JobChange::Begin(Time::from_secs(11)),
    ];
    assert_eq!(
        failed(&w.ask(USER, update(id, late))),
        Some(ErrorCode::InvalidDeadline)
    );
    assert_eq!(w.job(id).spec.name, "job");
    let later = vec![
        JobChange::Deadline(due(620).deadline),
        JobChange::Begin(Time::from_secs(12)),
    ];
    assert_eq!(w.ask(USER, update(id, later)), OK);
    w.wait(11);
    assert_eq!(w.state(id).0, JobState::Pending);
    let shorter = vec![JobChange::Limit(Span::from_secs(300))];
    assert_eq!(w.ask(USER, update(id, shorter)), OK);
    w.wait(10);
    assert_eq!(w.state(id).0, JobState::Pending);
    assert_eq!(w.ask(USER, update(id, vec![JobChange::Deadline(None)])), OK);
    w.wait(302);
    assert_eq!(w.state(id).0, JobState::Pending);
    assert_eq!(w.ask(USER, Request::Release(sel(id))), OK);
    assert_eq!(w.state(id).0, JobState::Running);
    let on_running = vec![JobChange::Deadline(due(700).deadline)];
    assert_eq!(
        failed(&w.ask(ROOT, update(id, on_running))),
        Some(ErrorCode::JobState)
    );
}

#[test]
fn a_requeued_attempt_keeps_the_absolute_deadline() {
    let mut w = World::new();
    let id = w.submit(due(605));
    w.said();
    w.wait(10);
    assert_eq!(w.state(id).0, JobState::Running);
    let request = Request::Requeue {
        jobs: sel(id),
        hold: true,
        incomplete: false,
    };
    assert_eq!(w.ask(USER, request), OK);
    let old = w.job(id).run();
    w.input(Input::Node {
        conn: ConnId(100),
        node: NodeIdx(0),
        msg: NodeMsg::Report(Box::new(Report {
            run: old,
            note: Some("old attempt".into()),
            usage: crate::job::Usage {
                mem_peak_kb: 512,
                ..crate::job::Usage::default()
            },
            ..Report::default()
        })),
    });
    let missed = w.job(id);
    assert_eq!(missed.note, None);
    assert_eq!(missed.usage.mem_peak_kb, 0);
    assert!(missed.machines.is_empty(), "the last attempt never ran");
    assert_eq!(w.state(id), MISSED);
    assert_eq!(w.job(id).attempt, 1);
    assert_eq!(w.launches(), []);
}

#[test]
fn a_tentative_owner_does_not_hold_a_place_after_its_deadline() {
    let mut cfg = config(1);
    let mut spare = PartitionConfig::simple("spare", cfg.partitions[0].nodes.clone());
    spare.sharing.spare = true;
    spare.sharing.grace = Span::from_secs(20);
    cfg.partitions.push(spare);
    let mut w = World::with(cfg);
    let guest = w.submit(JobSpec {
        partitions: vec!["spare".into()],
        ..batch(32)
    });
    let owner = w.submit(due(602));
    assert!(w.core.scheduler().is_arriving(owner));
    w.wait(3);
    assert_eq!(w.state(owner), MISSED);
    assert!(!w.core.scheduler().is_arriving(owner));
    w.report(0, guest, NodeEnd::Yielded, 0, 15);
    assert_eq!(w.state(owner), MISSED);
    let next = w.submit(batch(32));
    assert!(w.core.scheduler().is_arriving(next) || w.state(next).0 == JobState::Running);
}
