//! What is accepted and what is refused, and who may hold, release or change a job.

use super::*;

#[test]
fn holds_belong_to_whoever_placed_them() {
    let mut w = World::new();
    let id = w.submit(JobSpec {
        hold: true,
        ..batch(1)
    });
    assert_eq!(w.state(id).1, Reason::JobHeldUser);
    assert_eq!(w.ask(USER, Request::Release(sel(id))), OK);
    assert_eq!(w.state(id).0, JobState::Running);

    w.submit(batch(31));
    let id = w.submit(batch(32));
    let hold = |as_user| Request::Hold {
        jobs: sel(id),
        as_user,
    };
    w.ask(ROOT, hold(false));
    assert_eq!(w.state(id).1, Reason::JobHeldAdmin);
    let refused = w.ask(USER, Request::Release(sel(id)));
    assert_eq!(failed(&refused), Some(ErrorCode::AccessDenied));
    w.ask(ROOT, Request::Release(sel(id)));
    w.ask(ROOT, hold(true));
    assert_eq!(w.state(id).1, Reason::JobHeldUser);
}

#[test]
fn an_ordinary_user_cannot_queue_jump_with_a_negative_nice() {
    let mut w = World::new();
    // A plain job takes the default priority.
    let plain = w.submit(batch(1));
    let base = w.job(plain).priority;
    // An ordinary user asking for a very negative nice is clamped to zero, same priority.
    let jumped = w.submit_as(
        USER,
        JobSpec {
            nice: -1_000_000,
            ..batch(1)
        },
    );
    assert_eq!(
        w.job(jumped).priority,
        base,
        "a negative nice bought nothing"
    );
    // Root, an operator, keeps the priority boost a negative nice is meant to give.
    let privileged = w.submit_as(
        ROOT,
        JobSpec {
            nice: -1_000_000,
            ..batch(1)
        },
    );
    assert!(
        w.job(privileged).priority > base,
        "an operator may still queue-jump"
    );
    // A positive nice (lower priority) is never clamped: it only hurts the submitter.
    let polite = w.submit_as(
        USER,
        JobSpec {
            nice: 1000,
            ..batch(1)
        },
    );
    assert!(w.job(polite).priority < base);
}

#[test]
fn limits_can_be_shortened_by_the_owner_and_extended_by_an_operator() {
    let mut w = World::new();
    let id = w.submit(batch(1));
    let limit = |s| Request::Update {
        jobs: JobSel::job(id),
        changes: vec![JobChange::Limit(Span::from_secs(s))],
    };
    let refused = w.ask(USER, limit(900));
    assert_eq!(failed(&refused), Some(ErrorCode::AccessDenied));
    assert_eq!(w.ask(USER, limit(300)), OK);
    assert_eq!(w.ask(ROOT, limit(900)), OK);
    assert_eq!(w.job(id).limit, Span::from_secs(900));
    let told = |e: &Effect| matches!(e, Effect::ToNode(_, CtlMsg::Limit { .. }));
    assert_eq!(w.said().iter().filter(|e| told(e)).count(), 2);
    assert_eq!(w.ask(USER, limit(-5)), OK);
    assert_eq!(w.job(id).limit, Span::from_secs(1), "no limit is shorter");
}

#[test]
fn a_guest_with_the_name_of_an_operator_is_an_ordinary_user() {
    let mut cfg = config(1);
    cfg.params.operators = vec![USER];
    let mut w = World::with(cfg);
    let (own, foreign) = (w.submit(batch(1)), w.submit_as(OTHER, batch(1)));
    let caller = |guest| Caller {
        guest,
        ..cred(USER).into()
    };
    let mut cancel = |id, guest| w.ask_as(1, caller(guest), cancel(id));
    let refused = cancel(foreign, true);
    assert_eq!(failed(&refused), Some(ErrorCode::AccessDenied));
    assert_eq!(cancel(own, true), OK);
    assert_eq!(cancel(foreign, false), OK);
    // Neither does it help to be called root.
    let root = Caller {
        guest: true,
        ..cred(ROOT).into()
    };
    let drain = Request::UpdateNode {
        nodes: vec!["n0".into()],
        state: Some(NodeTarget::Drain),
        reason: Some("no".into()),
    };
    let denied = Reply::Refused(ErrorCode::AccessDenied.into());
    assert_eq!(w.ask_as(1, root, drain), denied);
}

#[test]
fn hopeless_requests_are_refused_at_once() {
    let mut w = World::new();
    assert_eq!(w.refuse(batch(64)), ErrorCode::NodeConfig);
    let much = Resources {
        mem: Some(MemReq::PerNode(200_000)),
        ..batch(1).res
    };
    assert_eq!(
        w.refuse(JobSpec {
            res: much,
            ..batch(1)
        }),
        ErrorCode::Memory
    );
    let nowhere = JobSpec {
        partitions: vec!["nope".into()],
        ..batch(1)
    };
    assert_eq!(w.refuse(nowhere), ErrorCode::InvalidPartition);
    let id = w.submit(batch(1));
    assert_eq!(id, JobId(1), "refused jobs use up no ids");
}

#[test]
fn whoever_asks_is_told_that_a_job_could_never_start() {
    let mut cfg = config(1);
    cfg.partitions[0].max_time = Span::from_mins(90);
    let long = PartitionConfig::simple("long", vec!["n0".into()]);
    cfg.partitions.push(PartitionConfig {
        default: false,
        ..long
    });
    let mut w = World::with(cfg);
    let hours = |hours: i64, partitions: &[&str]| JobSpec {
        limit: Some(Span::from_mins(60 * hours)),
        partitions: partitions.iter().map(|&p| p.into()).collect(),
        ..batch(1)
    };
    // As in Slurm it is queued, since the limit may be raised.
    let id = w.submit(hours(48, &[]));
    assert_eq!(w.state(id).1, Reason::PartitionTimeLimit);
    let mut never = |spec| w.core.never_starts(&cred(USER).into(), spec);
    let why = never(hours(48, &[])).unwrap();
    assert_eq!(why.code, ErrorCode::TimeLimit);
    let detail = "2 days requested, partition main allows 90 minutes";
    assert_eq!(why.detail.as_deref(), Some(detail));
    assert_eq!(never(hours(1, &[])), None);
    assert_eq!(never(hours(48, &["main", "long"])), None, "one will do");
    assert_eq!(never(batch(33)).unwrap().code, ErrorCode::NodeConfig);
}

#[test]
fn a_down_partition_takes_jobs_but_does_not_start_them() {
    let mut w = World::new();
    let set = |state| Request::UpdatePartition {
        name: "main".into(),
        state,
    };
    w.ask(ROOT, set(PartitionState::Down));
    let id = w.submit(batch(1));
    assert_eq!(w.state(id), (JobState::Pending, Reason::PartitionDown));
    w.ask(ROOT, set(PartitionState::Up));
    assert_eq!(w.state(id).0, JobState::Running);
    w.ask(ROOT, set(PartitionState::Drain));
    assert_eq!(w.refuse(batch(1)), ErrorCode::PartitionUnavailable);
}

#[test]
fn live_partition_config_updates_apply_and_survive_restart() {
    let mut cfg = config(3);
    cfg.partitions.push(PartitionConfig {
        default: false,
        ..PartitionConfig::simple("alt", vec!["n0".into()])
    });
    let mut w = World::with(cfg);
    let patch = crate::cluster::PartitionOverride {
        max_time: Some(Span::from_mins(30)),
        priority_factor: Some(500),
        max_nodes: Some(Some(1)),
        default: Some(true),
        ..crate::cluster::PartitionOverride::default()
    };
    let req = Request::UpdatePartitionConfig {
        name: "alt".into(),
        config: Box::new(patch),
    };
    assert_eq!(
        failed(&w.ask(USER, req.clone())),
        Some(ErrorCode::AccessDenied)
    );
    assert_eq!(failed(&w.ask(ROOT, req)), None);

    let alt = w.core.part_config(PartIdx(1)).unwrap();
    assert_eq!(alt.max_time, Span::from_mins(30));
    assert_eq!(alt.priority_factor, 500);
    assert_eq!(alt.max_nodes, Some(1));
    assert!(alt.default);
    assert!(!w.core.part_config(PartIdx(0)).unwrap().default);

    // Invalid updates are rejected cleanly.
    let bad = crate::cluster::PartitionOverride {
        priority_factor: Some(65_534),
        ..crate::cluster::PartitionOverride::default()
    };
    assert_eq!(
        failed(&w.ask(
            ROOT,
            Request::UpdatePartitionConfig {
                name: "alt".into(),
                config: Box::new(bad),
            }
        )),
        Some(ErrorCode::Invalid)
    );

    // Survives controller restart from State::part_overrides.
    w.restart();
    let alt_after = w.core.part_config(PartIdx(1)).unwrap();
    assert_eq!(alt_after.max_time, Span::from_mins(30));
    assert_eq!(alt_after.priority_factor, 500);
    assert_eq!(alt_after.max_nodes, Some(1));
    assert!(alt_after.default);
    assert!(!w.core.part_config(PartIdx(0)).unwrap().default);
}

#[test]
fn a_partition_that_is_named_twice_counts_once() {
    let mut w = World::new();
    let mut spec = batch(1);
    spec.partitions = vec!["main".into(); 3];
    spec.hold = true;
    let id = w.submit(spec);
    assert_eq!(w.job(id).parts, [PartIdx(0)]);
    let mut greedy = batch(1);
    let lic = |n: usize| GresReq {
        kind: format!("lic{n}"),
        model: None,
        count: 1,
        per: Per::Node,
    };
    greedy.res.gres = (0..65).map(lic).collect();
    assert_eq!(w.refuse(greedy), ErrorCode::Gres);
}

#[test]
fn a_job_that_was_held_is_held_again_when_its_cancellation_is_taken_back() {
    let mut w = World::new();
    let mut spec = batch(1);
    spec.hold = true;
    let id = w.submit(spec);
    let cancel = Request::Cancel {
        jobs: sel(id),
        signal: None,
        scope: SignalScope::default(),
    };
    assert_eq!(w.ask(USER, cancel), OK);
    assert_eq!(w.state(id).0, JobState::Cancelled);
    let again = Request::Requeue {
        jobs: sel(id),
        hold: false,
        incomplete: false,
    };
    assert_eq!(w.ask(USER, again.clone()), OK);
    assert_eq!(w.state(id), (JobState::Pending, Reason::JobHeldUser));
    // That is no way around the hold of an operator either.
    let hold = Request::Hold {
        jobs: sel(id),
        as_user: false,
    };
    assert_eq!(w.ask(ROOT, hold), OK);
    let cancel = Request::Cancel {
        jobs: sel(id),
        signal: None,
        scope: SignalScope::default(),
    };
    assert_eq!(w.ask(USER, cancel), OK);
    assert_eq!(w.ask(USER, again), OK);
    assert_eq!(w.state(id), (JobState::Pending, Reason::JobHeldAdmin));
    let release = || Request::Release(sel(id));
    assert_eq!(
        failed(&w.ask(USER, release())),
        Some(ErrorCode::AccessDenied)
    );
    assert_eq!(w.ask(ROOT, release()), OK);
    assert_eq!(w.state(id).0, JobState::Running);
}
