//! Making, changing and deleting reservations, whom they are for, and what is refused.

use super::*;

#[test]
fn a_reservation_is_for_its_users_and_groups() {
    let mut w = World::new();
    w.reserve(keep(&["n0"], 0, 600)).unwrap();
    let ask = |w: &mut World, cred: Cred| {
        let submit = Request::Submit(Box::new(inside(whole(10))));
        failed(&w.ask_as(1, cred.into(), submit))
    };
    assert_eq!(ask(&mut w, cred(OTHER)), Some(ErrorCode::ReservationAccess));
    let change = ReserveSpec {
        name: Some("r".into()),
        update: true,
        gids: Some(vec![77]),
        ..ReserveSpec::default()
    };
    assert_eq!(w.reserve(change).as_deref(), Ok("r"));
    let member = Cred {
        groups: vec![77],
        ..cred(OTHER)
    };
    assert_eq!(ask(&mut w, member), None);
    assert_eq!(ask(&mut w, cred(USER)), None, "still");
    for request in [
        Request::Reserve(Box::new(keep(&["n0"], 700, 1))),
        Request::Unreserve("r".into()),
    ] {
        let reply = w.ask(USER, request);
        assert_eq!(failed(&reply), Some(ErrorCode::AccessDenied));
    }
}

#[test]
fn what_is_in_the_way_of_a_reservation_is_said() {
    let mut w = World::with(config(3));
    let busy = Err(ErrorCode::ReservationBusy);
    let long = w.submit(whole(120));
    let on = w.job(long).alloc.as_ref().unwrap().nodes[0].node.0;
    assert_eq!(on, 0);
    assert_eq!(w.reserve(keep(&["n0", "n1"], 60, 30)), busy);
    w.reserve(keep(&["n1"], 60, 30)).unwrap();
    let named = |name: &str, spec: ReserveSpec| ReserveSpec {
        name: Some(name.into()),
        ..spec
    };
    assert_eq!(
        w.reserve(keep(&["n2"], 0, 1)),
        Err(ErrorCode::Reservation),
        "twice"
    );
    assert_eq!(w.reserve(named("s", keep(&["n1"], 80, 60))), busy);
    assert_eq!(
        w.reserve(named("s", keep(&["n9"], 80, 60))),
        Err(ErrorCode::InvalidNodeName)
    );
    w.reserve(named("s", keep(&["n1"], 90, 60))).unwrap();
    w.reserve(named("t", keep(&["n0"], 120, 60))).unwrap();
    // Any two nodes from minute 100 on: only n2 is free then.
    let some = |count, from| ReserveSpec {
        nodes: None,
        count: Some(count),
        ..named("u", keep(&[], from, 10))
    };
    assert_eq!(w.reserve(some(2, 100)), busy);
    w.reserve(some(1, 100)).unwrap();
    assert_eq!(w.core.state().reservations["u"].nodes, ["n2"]);
    // Maintenance goes over all of that, and jobs are left alone if the administrator says so.
    let work = |ignore_jobs| ReserveSpec {
        maintenance: Some(true),
        ignore_jobs,
        ..named("m", keep(&["n0", "n1", "n2"], 70, 100))
    };
    assert_eq!(w.reserve(work(false)), busy);
    w.reserve(work(true)).unwrap();
    assert!(w.runs(long));
}

#[test]
fn a_reservation_that_makes_no_sense_is_refused() {
    let mut w = World::new();
    w.at(100);
    let good = || keep(&["n0"], 120, 60);
    for wrong in [
        ReserveSpec {
            uids: None,
            ..good()
        },
        ReserveSpec {
            nodes: None,
            ..good()
        },
        ReserveSpec {
            nodes: Some(Vec::new()),
            ..good()
        },
        ReserveSpec {
            duration: None,
            ..good()
        },
        ReserveSpec {
            duration: Some(Span(0)),
            ..good()
        },
        ReserveSpec {
            every: Some(Some(mins(60))),
            ..good()
        },
        ReserveSpec {
            name: Some("a,b".into()),
            ..good()
        },
        ReserveSpec {
            name: Some(String::new()),
            ..good()
        },
        ReserveSpec {
            update: true,
            ..good()
        },
        keep(&["n0"], 10, 20),
    ] {
        assert_eq!(
            w.reserve(wrong.clone()),
            Err(ErrorCode::Reservation),
            "{wrong:?}"
        );
    }
    let nameless = ReserveSpec {
        name: None,
        ..good()
    };
    assert_eq!(w.reserve(nameless).as_deref(), Ok("resv_1000_1"));
    // Starting now is the default, and moving it keeps its length.
    let now = ReserveSpec {
        start: None,
        ..keep(&["n0"], 0, 10)
    };
    w.reserve(now).unwrap();
    let period = |w: &World| {
        let p = w.core.state().reservations["r"].period;
        [p.from, p.until].map(|t| t.0 / 60_000)
    };
    assert_eq!(period(&w), [100, 110]);
    let moved = ReserveSpec {
        name: Some("r".into()),
        update: true,
        start: Some(Time(0) + mins(105)),
        ..ReserveSpec::default()
    };
    w.reserve(moved).unwrap();
    assert_eq!(period(&w), [105, 115]);
}

#[test]
fn a_reservation_with_running_jobs_cannot_be_deleted() {
    let mut w = World::with(config(2));
    w.reserve(keep(&["n0"], 0, 600)).unwrap();
    let id = w.submit(inside(whole(10)));
    let waits = w.submit(inside(whole(10)));
    let on = w.job(id).alloc.as_ref().unwrap().nodes[0].node;
    assert_eq!(
        (on, w.runs(waits)),
        (NodeIdx(0), false),
        "though n1 is free"
    );
    let delete = || Request::Unreserve("r".into());
    assert_eq!(
        failed(&w.ask(ROOT, delete())),
        Some(ErrorCode::ReservationBusy)
    );
    w.ask(USER, cancel(waits));
    w.done(id);
    let waits = w.submit(inside(JobSpec {
        begin: Some(Time(w.now) + mins(5)),
        ..whole(10)
    }));
    assert_eq!(w.ask(ROOT, delete()), OK);
    assert_eq!(
        w.state(waits),
        (JobState::Pending, Reason::ReservationDeleted)
    );
    w.reserve(keep(&["n1"], 0, 600)).unwrap();
    w.wait(300);
    assert!(w.runs(waits), "one of the same name will do");
}

#[test]
fn a_waiting_job_can_be_moved_into_a_reservation_and_out_of_it() {
    let mut cfg = config(2);
    let other = PartitionConfig::simple("other", vec!["n1".into()]);
    cfg.partitions[0].nodes = vec!["n0".into()];
    cfg.partitions.push(PartitionConfig {
        default: false,
        ..other
    });
    let mut w = World::with(cfg);
    w.reserve(keep(&["n0"], 0, 60)).unwrap();
    let id = w.submit(JobSpec {
        partitions: vec!["main".into(), "other".into()],
        hold: true,
        ..whole(90)
    });
    let into = |name: Option<&str>| JobChange::Reservation(name.map(str::to_owned));
    let change = |w: &mut World, changes| {
        let jobs = JobSel::job(id);
        failed(&w.ask(USER, Request::Update { jobs, changes }))
    };
    let only = |parts: &[&str]| JobChange::Partitions(parts.iter().map(|p| (*p).into()).collect());
    assert_eq!(
        change(&mut w, vec![into(Some("x"))]),
        Some(ErrorCode::Reservation)
    );
    // The nodes of the other partition do not belong to it.
    assert_eq!(change(&mut w, vec![into(Some("r"))]), None);
    assert_eq!(w.job(id).parts.len(), 1);
    assert_eq!(
        change(&mut w, vec![only(&["other"])]),
        Some(ErrorCode::NodeConfig)
    );
    assert_eq!(change(&mut w, vec![only(&["other"]), into(None)]), None);
    assert_eq!(w.ask(USER, Request::Release(sel(id))), OK);
    let alloc = w.job(id).alloc.clone().unwrap();
    assert_eq!(alloc.nodes[0].node, NodeIdx(1));
    assert_eq!(
        change(&mut w, vec![into(Some("r"))]),
        Some(ErrorCode::JobState)
    );
}

#[test]
fn a_partition_can_insist_on_reservations() {
    let mut cfg = config(1);
    cfg.partitions[0].require_reservation = true;
    let mut w = World::with(cfg);
    w.reserve(keep(&["n0"], 0, 60)).unwrap();
    assert_eq!(w.refuse(whole(1)), ErrorCode::AccessDenied);
    let id = w.submit(inside(whole(1)));
    assert!(w.runs(id));
}

#[test]
fn an_operator_who_is_confined_to_a_scope_has_no_way_into_other_reservations() {
    let mut w = World::new();
    w.reserve(keep(&["n0"], 0, 60)).unwrap();
    let open = Request::OpenScope {
        path: "a".into(),
        limits: Box::default(),
    };
    assert_eq!(w.ask(ROOT, open), OK);
    let confined = Caller {
        scope: Some("a".into()),
        ..cred(ROOT).into()
    };
    let spec = JobSpec {
        scope: Some("a".into()),
        hold: true,
        ..whole(10)
    };
    let submit = |spec| Request::Submit(Box::new(spec));
    let Reply::Submitted { job, .. } = w.ask_as(1, confined.clone(), submit(spec.clone())) else {
        panic!("refused");
    };
    let Reply::Refused(error) = w.ask_as(1, confined.clone(), submit(inside(spec))) else {
        panic!("accepted");
    };
    assert_eq!(
        (error.code, error.remedies),
        (ErrorCode::ReservationAccess, Vec::new())
    );
    let into = || Request::Update {
        jobs: JobSel::job(job),
        changes: vec![JobChange::Reservation(Some("r".into()))],
    };
    let reply = w.ask_as(1, confined, into());
    assert_eq!(failed(&reply), Some(ErrorCode::ReservationAccess));
    assert_eq!(failed(&w.ask(ROOT, into())), None);
}

#[test]
fn a_reservation_is_what_was_asked_for() {
    let mut w = World::with(config(3));
    let spec = |name: &str| ReserveSpec {
        name: Some(name.into()),
        ..keep(&["n0"], 100, 30)
    };
    let get = |w: &World, name: &str| w.core.state().reservations[name].clone();
    let minutes = |w: &World, name: &str| {
        let p = get(w, name).period;
        [p.from, p.until].map(|t| t.0 / 60_000)
    };
    // Names.
    let long = "x".repeat(65);
    assert_eq!(w.reserve(spec(&long)), Err(ErrorCode::Reservation));
    let nameless = |from| ReserveSpec {
        name: None,
        ..keep(&["n0"], from, 1)
    };
    assert_eq!(w.reserve(nameless(200)).as_deref(), Ok("resv_1000_1"));
    assert_eq!(w.reserve(nameless(300)).as_deref(), Ok("resv_1000_2"));
    // An end counts more than a length, and a change of one leaves the other alone.
    let end = |minute| Some(Time(0) + mins(minute));
    w.reserve(ReserveSpec {
        end: end(150),
        ..spec("r")
    })
    .unwrap();
    assert_eq!(minutes(&w, "r"), [100, 150]);
    let change = |change: ReserveSpec| ReserveSpec {
        name: Some("r".into()),
        update: true,
        ..change
    };
    w.reserve(change(ReserveSpec {
        end: end(120),
        ..ReserveSpec::default()
    }))
    .unwrap();
    assert_eq!(minutes(&w, "r"), [100, 120]);
    // Whom it is for: groups are enough.
    let whom = |uids: &[u32], gids: &[u32]| ReserveSpec {
        uids: Some(uids.to_vec()),
        gids: Some(gids.to_vec()),
        ..ReserveSpec::default()
    };
    w.reserve(change(whom(&[], &[5]))).unwrap();
    assert_eq!((get(&w, "r").uids, get(&w, "r").gids), (vec![], vec![5]));
    w.reserve(change(whom(&[7], &[]))).unwrap();
    assert_eq!((get(&w, "r").uids, get(&w, "r").gids), (vec![7], vec![]));
    // Names of nodes count more than a number, and a number is exact.
    w.reserve(ReserveSpec {
        count: Some(2),
        ..spec("named")
    })
    .unwrap_err();
    w.reserve(ReserveSpec {
        count: Some(2),
        ..keep(&["n1"], 100, 30)
    })
    .unwrap_err();
    let named = ReserveSpec {
        name: Some("named".into()),
        count: Some(2),
        ..keep(&["n1"], 100, 30)
    };
    w.reserve(named).unwrap();
    assert_eq!(get(&w, "named").nodes, ["n1"]);
    let one = ReserveSpec {
        name: Some("one".into()),
        nodes: None,
        count: Some(1),
        ..keep(&[], 500, 30)
    };
    w.reserve(one).unwrap();
    assert_eq!(get(&w, "one").nodes, ["n0"]);
}

#[test]
fn a_number_of_nodes_is_taken_from_the_partition_that_is_named() {
    let mut cfg = config(3);
    cfg.partitions.push(PartitionConfig {
        default: false,
        ..PartitionConfig::simple("other", vec!["n2".into()])
    });
    let mut w = World::with(cfg);
    let from = |partition: &str| ReserveSpec {
        nodes: None,
        count: Some(1),
        partition: Some(partition.into()),
        ..keep(&[], 0, 30)
    };
    assert_eq!(w.reserve(from("nowhere")), Err(ErrorCode::InvalidPartition));
    w.reserve(from("other")).unwrap();
    assert_eq!(w.core.state().reservations["r"].nodes, ["n2"]);
}

#[test]
fn a_limit_and_a_partition_can_be_changed_together() {
    let mut cfg = config(1);
    cfg.params.enforce = crate::cluster::EnforceLimits::All;
    cfg.partitions.push(PartitionConfig {
        default: false,
        max_time: mins(10),
        ..PartitionConfig::simple("short", vec!["n0".into()])
    });
    let mut w = World::with(cfg);
    let id = w.submit(JobSpec {
        hold: true,
        ..whole(60)
    });
    let change = |w: &mut World, changes| {
        let jobs = JobSel::job(id);
        failed(&w.ask(USER, Request::Update { jobs, changes }))
    };
    let to = JobChange::Partitions(vec!["short".into()]);
    assert_eq!(change(&mut w, vec![to.clone()]), Some(ErrorCode::TimeLimit));
    assert_eq!(change(&mut w, vec![to, JobChange::Limit(mins(5))]), None);
}

#[test]
fn reservation_metadata_and_access_fields_are_enforced() {
    let mut cfg = config(3);
    cfg.nodes[1].features = vec!["nvme".into(), "ib".into()];
    cfg.nodes[2].features = vec!["nvme".into()];
    cfg.partitions.push(PartitionConfig {
        default: false,
        ..PartitionConfig::simple("other", vec!["n2".into()])
    });
    let mut w = World::with(cfg);

    let bad_comment = ReserveSpec {
        comment: Some(Some("bad\nline".into())),
        ..keep(&["n0"], 0, 60)
    };
    assert_eq!(w.reserve(bad_comment), Err(ErrorCode::Reservation));

    let bad_purge = ReserveSpec {
        purge_comp: Some(Some(Span::UNLIMITED)),
        ..keep(&["n0"], 0, 60)
    };
    assert_eq!(w.reserve(bad_purge), Err(ErrorCode::Reservation));

    let bad_part = ReserveSpec {
        allowed_partitions: Some(vec!["missing".into()]),
        ..keep(&["n0"], 0, 60)
    };
    assert_eq!(w.reserve(bad_part), Err(ErrorCode::InvalidPartition));

    let missing_feat = ReserveSpec {
        features: Some(vec!["ib".into()]),
        ..keep(&["n0"], 0, 60)
    };
    assert_eq!(w.reserve(missing_feat), Err(ErrorCode::Feature));

    let feat_pick = ReserveSpec {
        name: Some("feat".into()),
        nodes: None,
        count: Some(1),
        features: Some(vec!["nvme".into(), "ib".into()]),
        uids: None,
        accounts: Some(vec!["Physics".into()]),
        allowed_partitions: Some(vec!["main".into()]),
        qos: Some(Some("High".into())),
        comment: Some(Some("  run window  ".into())),
        ..keep(&[], 0, 60)
    };
    w.reserve(feat_pick).unwrap();
    let r = w.core.state().reservations["feat"].clone();
    assert_eq!(r.nodes, ["n1"]);
    assert_eq!(r.accounts, ["physics"]);
    assert_eq!(r.allowed_partitions, ["main"]);
    assert_eq!(r.qos.as_deref(), Some("high"));
    assert_eq!(r.comment.as_deref(), Some("run window"));

    let denied = |w: &mut World, part: &str, account: Option<&str>, qos: Option<&str>| {
        let mut spec = whole(10);
        spec.partitions = vec![part.into()];
        spec.account = account.map(str::to_owned);
        spec.qos = qos.map(str::to_owned);
        spec.res.reservation = Some("feat".into());
        failed(&w.ask(USER, Request::Submit(Box::new(spec))))
    };
    assert_eq!(
        denied(&mut w, "other", Some("physics"), Some("high")),
        Some(ErrorCode::ReservationAccess)
    );
    assert_eq!(
        denied(&mut w, "main", Some("chem"), Some("high")),
        Some(ErrorCode::ReservationAccess)
    );
    assert_eq!(
        denied(&mut w, "main", Some("physics"), Some("low")),
        Some(ErrorCode::ReservationAccess)
    );
    assert_eq!(denied(&mut w, "main", Some("PHYSICS"), Some("HIGH")), None);

    let clear = ReserveSpec {
        name: Some("feat".into()),
        update: true,
        comment: Some(None),
        qos: Some(None),
        ..ReserveSpec::default()
    };
    w.reserve(clear).unwrap();
    let r = &w.core.state().reservations["feat"];
    assert_eq!(r.comment, None);
    assert_eq!(r.qos, None);
}

#[test]
fn no_hold_jobs_after_releases_pending_jobs_on_expiry() {
    let mut w = World::with(config(1));
    let spec = ReserveSpec {
        no_hold_jobs_after: Some(true),
        ..keep(&["n0"], 60, 30)
    };
    w.reserve(spec).unwrap();
    let blocker = w.submit(whole(60));
    let queued = w.submit(JobSpec {
        begin: Some(Time(w.now) + mins(120)),
        ..inside(whole(10))
    });
    assert!(w.runs(blocker));
    w.at(90);
    assert!(w.core.state().reservations.is_empty());
    let job = w.job(queued);
    assert_eq!(job.spec.res.reservation, None);
    assert_ne!(job.reason, Reason::ReservationDeleted);
}

#[test]
fn purge_comp_removes_reservation_after_jobs_finish() {
    let mut w = World::with(config(1));
    let spec = ReserveSpec {
        purge_comp: Some(Some(mins(5))),
        ..keep(&["n0"], 0, 60)
    };
    w.reserve(spec).unwrap();
    // Brand-new reservation with no completed jobs stays active.
    w.at(10);
    assert!(w.core.state().reservations.contains_key("r"));
    let id = w.submit(inside(whole(10)));
    assert!(w.runs(id));
    w.done(id);
    // Before purge grace elapses (still at minute 10), trigger reservation turn directly.
    w.core.turn_reservations();
    assert!(w.core.state().reservations.contains_key("r"));
    w.at(15);
    assert!(!w.core.state().reservations.contains_key("r"));
}
