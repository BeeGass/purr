//! Backfill with an explicit minimum. Every decision is also replayed by World.

use super::*;

fn flexible(cpus: u32, minimum: Span, maximum: Span) -> JobSpec {
    let mut spec = batch(cpus);
    spec.res.set_extras(|e| e.time_min = Some(minimum));
    spec.limit = Some(maximum);
    spec
}

fn short(cpus: u32) -> JobSpec {
    flexible(cpus, Span::from_secs(120), Span::from_secs(900))
}

#[test]
fn the_longest_grant_keeps_the_earlier_jobs_exact_start_with_and_without_grace() {
    for grace in [Span(0), Span::from_secs(20)] {
        for delay in [0, 123_456, 480_000, 480_001] {
            let mut cfg = config(1);
            cfg.params.over_time = grace;
            let mut w = World::with(cfg);
            let blocker = w.submit(batch(16));
            let first = w.submit(batch(32));
            let promised = Time::from_secs(600) + grace;
            assert_eq!(w.core.scheduler().planned(), [(first, promised)]);
            w.now = delay;
            w.said();
            let backfill = w.submit(short(16));
            let expected = Span(600_000 - delay);
            let fits = expected >= Span::from_secs(120);
            if fits {
                let job = w.job(backfill);
                assert_eq!(job.start, Some(Time(delay)));
                assert_eq!(job.limit, expected);
                assert_eq!(job.uncut, Some(Span::from_secs(900)));
                assert_eq!(Time(delay) + job.limit + grace, promised);
                assert!(w.said().iter().any(|e| matches!(e, Effect::Launch { info, .. } if info.run.job == backfill && info.limit == expected)));
                w.restart();
                assert_eq!(w.job(backfill).limit, expected);
            } else {
                assert_eq!(w.state(backfill).0, JobState::Pending);
            }
            assert_eq!(
                w.core.scheduler().planned().first(),
                Some(&(first, promised))
            );
            w.now = promised.0;
            if fits {
                w.report(0, backfill, NodeEnd::TimeLimit, 0, 0);
            }
            w.done(blocker);
            assert_eq!(w.job(first).start, Some(promised));
        }
    }
}

#[test]
fn a_guest_on_another_node_does_not_shorten_a_licensed_grant() {
    let mut cfg = config(3);
    cfg.params.licenses = vec![("solver".into(), 1)];
    let mut spare = PartitionConfig::simple("spare", vec!["n2".into()]);
    spare.default = false;
    spare.sharing.spare = true;
    spare.sharing.grace = Span::from_secs(30);
    cfg.partitions.push(spare);
    let mut w = World::with(cfg);
    let guest = w.submit(JobSpec {
        partitions: vec!["spare".into()],
        ..batch(2)
    });
    let mut holder = batch(32);
    holder.res.nodelist = vec!["n0".into()];
    w.submit(holder.clone());
    holder
        .res
        .set_extras(|e| e.licenses = Some("solver".into()));
    let first = w.submit(holder);
    let mut spare_time = short(2);
    spare_time.res.nodelist = vec!["n1".into()];
    spare_time
        .res
        .set_extras(|e| e.licenses = Some("solver".into()));
    let next = w.submit(spare_time);
    assert_eq!(w.job(next).limit, Span::from_secs(600));
    assert_eq!(w.state(guest).0, JobState::Running);
    assert_eq!(
        w.core.scheduler().planned().first(),
        Some(&(first, Time::from_secs(600)))
    );
}

#[test]
fn the_window_has_to_fit_the_licence_even_on_an_idle_second_node() {
    let mut cfg = config(2);
    cfg.params.licenses = vec![("solver".into(), 1)];
    let mut w = World::with(cfg);
    let mut blocker = batch(32);
    blocker.res.nodelist = vec!["n0".into()];
    let blocker = w.submit(blocker);
    let mut needs = |mut spec: JobSpec, node: &str| {
        spec.res.nodelist = vec![node.into()];
        spec.res.set_extras(|e| e.licenses = Some("solver".into()));
        w.submit(spec)
    };
    let first = needs(batch(32), "n0");
    let backfill = needs(short(1), "n1");
    assert_eq!(w.job(backfill).limit, Span::from_secs(600));
    assert_eq!(
        w.job(backfill).alloc.as_ref().unwrap().nodes[0].node,
        NodeIdx(1)
    );
    assert_eq!(
        w.core.scheduler().planned(),
        [(first, Time::from_secs(600))]
    );
    w.now = 600_000;
    w.report(1, backfill, NodeEnd::TimeLimit, 0, 0);
    w.done(blocker);
    assert_eq!(w.job(first).start, Some(Time::from_secs(600)));
}

#[test]
fn a_deadline_uses_the_minimum_but_the_grant_cannot_overrun_it() {
    let mut w = World::new();
    let job = |deadline| JobSpec {
        deadline: Some(Time::from_secs(deadline)),
        hold: true,
        ..short(8)
    };
    assert_eq!(w.refuse(job(119)), ErrorCode::InvalidDeadline);
    let id = w.submit(job(300));
    let missed = w.submit(job(300));
    w.wait(180);
    assert_eq!(w.ask(USER, Request::Release(sel(id))), OK);
    assert_eq!(w.job(id).limit, Span::from_secs(120));
    w.now += 1;
    w.flush();
    assert_eq!(w.state(missed), (JobState::Deadline, Reason::Deadline));
    assert_eq!(w.state(id).0, JobState::Running);
    let due = w.submit(JobSpec {
        deadline: Some(Time::from_secs(600)),
        ..short(8)
    });
    assert_eq!(w.job(due).limit, Span(419_999));
}

#[test]
fn a_requeue_restores_the_requested_maximum_and_a_clear_node_gives_it_all() {
    let mut w = World::new();
    let blocker = w.submit(batch(16));
    let first = w.submit(batch(32));
    let id = w.submit(short(16));
    assert_eq!(w.job(id).limit, Span::from_secs(600));
    let request = Request::Requeue {
        jobs: sel(id),
        hold: true,
        incomplete: false,
    };
    assert_eq!(w.ask(USER, request), OK);
    w.report(0, id, NodeEnd::Ended, 0, 15);
    assert_eq!(w.job(id).limit, Span::from_secs(900));
    w.done(blocker);
    w.done(first);
    w.restart();
    assert_eq!(w.ask(USER, Request::Release(sel(id))), OK);
    assert_eq!(w.job(id).limit, Span::from_secs(900));
    assert_eq!(w.job(id).uncut, None);
}

#[test]
fn a_minimum_is_not_a_way_around_a_hard_partition_limit_or_a_reservation_end() {
    let mut cfg = config(1);
    cfg.partitions[0].max_time = Span::from_secs(600);
    cfg.params.enforce = crate::cluster::EnforceLimits::All;
    let mut w = World::with(cfg);
    assert_eq!(w.refuse(short(1)), ErrorCode::TimeLimit);
    let reservation = crate::msg::ReserveSpec {
        name: Some("class".into()),
        start: Some(Time(0)),
        duration: Some(Span::from_secs(90)),
        nodes: Some(vec!["n0".into()]),
        uids: Some(vec![USER]),
        ..crate::msg::ReserveSpec::default()
    };
    assert!(matches!(
        w.ask(ROOT, Request::Reserve(Box::new(reservation))),
        Reply::Reserved(_)
    ));
    let mut too_long = flexible(1, Span::from_secs(120), Span::from_secs(300));
    too_long.res.reservation = Some("class".into());
    let held = w.submit(too_long.clone());
    assert_eq!(w.state(held).0, JobState::Pending);
    too_long
        .res
        .set_extras(|e| e.time_min = Some(Span::from_secs(60)));
    let fits = w.submit(too_long);
    assert_eq!(w.job(fits).limit, Span::from_secs(90));
}

#[test]
fn a_time_minimum_must_be_finite_positive_and_no_larger_than_the_limit() {
    let mut w = World::new();
    for min in [Span(0), Span::UNLIMITED, Span(-1), Span::from_secs(61)] {
        assert_eq!(
            w.refuse(flexible(1, min, Span::from_secs(60))),
            ErrorCode::TimeLimit
        );
    }
    let id = w.submit(short(1));
    let cut = Request::Update {
        jobs: JobSel::job(id),
        changes: vec![JobChange::Limit(Span::from_secs(119))],
    };
    assert_eq!(failed(&w.ask(ROOT, cut)), Some(ErrorCode::TimeLimit));
    assert_eq!(w.job(id).limit, Span::from_secs(900));
}

#[test]
fn an_owner_waiting_for_a_guest_rechecks_the_absolute_deadline_at_launch() {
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
    let owner = w.submit(JobSpec {
        deadline: Some(Time::from_secs(150)),
        ..short(32)
    });
    assert!(w.core.scheduler().is_arriving(owner));
    w.wait(10);
    w.report(0, guest, NodeEnd::Yielded, 0, 15);
    assert_eq!(w.state(owner).0, JobState::Running);
    assert_eq!(w.job(owner).limit, Span::from_secs(140));
}
