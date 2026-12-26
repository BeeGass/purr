//! Reservations: who can use the nodes when, and what is in the way.

mod making;

use super::*;
use crate::msg::ReserveSpec;

const HOUR: i64 = 3600;

fn mins(n: i64) -> Span {
    Span::from_mins(n)
}

/// Nodes from a number of minutes on, for so many minutes, for the usual user.
fn keep(nodes: &[&str], from: i64, lasts: i64) -> ReserveSpec {
    ReserveSpec {
        name: Some("r".into()),
        start: Some(Time(0) + mins(from)),
        duration: Some(mins(lasts)),
        nodes: Some(nodes.iter().map(|n| (*n).into()).collect()),
        uids: Some(vec![USER]),
        ..ReserveSpec::default()
    }
}

/// A job for all CPUs of a node.
fn whole(limit: i64) -> JobSpec {
    JobSpec {
        limit: Some(mins(limit)),
        ..batch(32)
    }
}

fn inside(mut spec: JobSpec) -> JobSpec {
    spec.res.reservation = Some("r".into());
    spec
}

impl World {
    fn reserve(&mut self, spec: ReserveSpec) -> Result<String, ErrorCode> {
        match self.ask(ROOT, Request::Reserve(Box::new(spec))) {
            Reply::Reserved(name) => Ok(name),
            Reply::Refused(e) => Err(e.code),
            other => panic!("{other:?}"),
        }
    }

    fn at(&mut self, minute: i64) {
        let passed = minute * 60 - self.now / 1000;
        self.wait(passed);
    }

    fn runs(&self, id: JobId) -> bool {
        self.state(id).0 == JobState::Running
    }

    fn planned(&self, id: JobId) -> Option<i64> {
        let mut all = self.core.scheduler().planned().iter();
        all.find(|p| p.0 == id).map(|p| p.1.0 / 60_000)
    }
}

#[test]
fn nobody_else_runs_into_a_reservation() {
    let mut w = World::new();
    w.reserve(keep(&["n0"], 60, 30)).unwrap();
    let fits = w.submit(whole(50));
    assert!(w.runs(fits));
    w.done(fits);
    let too_long = w.submit(whole(61));
    assert_eq!(
        w.state(too_long),
        (JobState::Pending, Reason::NodesReserved)
    );
    assert_eq!(w.planned(too_long), Some(90));
    // A shorter one goes ahead of it.
    let short = w.submit(whole(60));
    assert!(w.runs(short));
    w.done(short);
    w.at(90);
    assert!(w.runs(too_long), "as soon as it is over");
    assert!(w.core.state().reservations.is_empty());
}

/// `scontrol` never asks for that, but whoever speaks the protocol can.
#[test]
fn nothing_is_planned_behind_a_reservation_that_never_ends() {
    let mut w = World::with(config(3));
    let forever = ReserveSpec {
        duration: Some(Span::UNLIMITED),
        ..keep(&["n1", "n2"], 0, 0)
    };
    w.reserve(forever).unwrap();
    let first = w.submit(whole(10));
    assert!(w.runs(first));
    let mut wide = whole(10);
    (wide.res.min_nodes, wide.res.max_nodes) = (2, Some(2));
    wide.res.ntasks = Some(2);
    let mut there = whole(10);
    there.res.nodelist = vec!["n1".into()];
    for never in [wide, there] {
        let id = w.submit(never);
        assert_eq!(w.state(id), (JobState::Pending, Reason::NodesReserved));
        assert_eq!(w.planned(id), None);
    }
    let next = w.submit(whole(10));
    assert_eq!(w.planned(next), Some(10));
}

#[test]
fn whom_it_is_for_gets_the_nodes_when_it_begins() {
    let mut w = World::new();
    w.reserve(keep(&["n0"], 60, 30)).unwrap();
    let mine = w.submit(inside(whole(30)));
    assert_eq!(w.state(mine), (JobState::Pending, Reason::Reservation));
    assert_eq!(w.planned(mine), Some(60));
    w.at(59);
    let other = w.submit(whole(10));
    w.at(60);
    assert!(w.runs(mine) && !w.runs(other));
    assert_eq!(w.refuse(inside(batch(33))), ErrorCode::NodeConfig);
    // Whoever comes later finds nothing of the reservation.
    let late = w.submit(inside(whole(30)));
    w.at(90);
    w.done(mine);
    assert_eq!(w.refuse(inside(whole(1))), ErrorCode::Reservation);
    assert_eq!(
        w.state(late),
        (JobState::Pending, Reason::ReservationDeleted)
    );
    assert!(w.runs(other));
}

#[test]
fn a_job_ends_with_its_reservation() {
    let mut cfg = config(1);
    cfg.params.over_time = mins(1);
    let mut w = World::with(cfg);
    w.reserve(keep(&["n0"], 0, 60)).unwrap();
    let id = w.submit(inside(whole(600)));
    let limit = |w: &World| (w.job(id).limit, w.job(id).uncut);
    assert_eq!(limit(&w), (mins(59), Some(mins(600))));
    assert!(
        w.said()
            .iter()
            .any(|e| { matches!(e, Effect::Launch { info, .. } if info.limit == mins(59)) })
    );
    // The next run of the job gets what is left by then.
    let again = |hold| Request::Requeue {
        jobs: sel(id),
        hold,
        incomplete: false,
    };
    w.at(10);
    assert_eq!(w.ask(USER, again(true)), OK);
    w.report(0, id, NodeEnd::Ended, 0, 15);
    assert_eq!(limit(&w), (mins(600), None));
    assert_eq!(w.ask(USER, Request::Release(sel(id))), OK);
    assert_eq!(limit(&w), (mins(49), Some(mins(600))));
    // What somebody decides afterwards stays.
    let shorter = Request::Update {
        jobs: JobSel::job(id),
        changes: vec![JobChange::Limit(mins(5))],
    };
    assert_eq!(w.ask(USER, shorter), OK);
    assert_eq!(w.ask(USER, again(true)), OK);
    w.report(0, id, NodeEnd::Ended, 0, 15);
    assert_eq!(limit(&w), (mins(5), None));
    // One that asked for more does not start for the last minute, but one that needs no more.
    w.at(58);
    let long = w.submit(inside(whole(2)));
    assert_eq!(w.job(long).limit, mins(1));
    w.wait(1);
    w.done(long);
    let long = w.submit(inside(whole(2)));
    let short = w.submit(inside(JobSpec {
        limit: Some(Span::from_secs(50)),
        ..whole(1)
    }));
    assert!(!w.runs(long) && w.runs(short));
    assert_eq!(w.job(short).limit, Span::from_secs(50));
}

#[test]
fn a_reservation_of_seconds_is_used_all_the_same() {
    let mut w = World::new();
    let short = ReserveSpec {
        duration: Some(Span::from_secs(20)),
        ..keep(&["n0"], 1, 0)
    };
    w.reserve(short).unwrap();
    let id = w.submit(inside(whole(10)));
    w.at(1);
    assert_eq!((w.runs(id), w.job(id).limit), (true, Span::from_secs(20)));
    w.done(id);
    w.wait(15);
    let late = w.submit(inside(whole(10)));
    assert!(w.runs(late), "also by whoever comes when it has begun");
    assert_eq!(w.job(late).limit, Span::from_secs(5));
    // Unless a job could not be over by then.
    let mut cfg = config(1);
    cfg.params.over_time = mins(1);
    let mut w = World::with(cfg);
    w.reserve(keep(&["n0"], 1, 1)).unwrap();
    let id = w.submit(inside(whole(10)));
    w.at(1);
    assert!(!w.runs(id));
}

#[test]
fn a_daily_reservation_comes_again() {
    let day = 24 * 60;
    let mut w = World::new();
    let nightly = ReserveSpec {
        every: Some(Some(mins(day))),
        maintenance: Some(true),
        ..keep(&["n0"], 60, 30)
    };
    w.reserve(nightly).unwrap();
    // Between the first and the second there are 23 and a half hours.
    let long = w.submit(whole(day - 30));
    assert_eq!(w.planned(long), Some(90));
    let never = w.submit(whole(day - 29));
    assert_eq!(w.planned(never), None);
    w.at(90);
    assert!(w.runs(long));
    w.done(long);
    w.at(day + 45);
    let short = w.submit(whole(16));
    assert_eq!(w.planned(short), Some(day + 90));
    let stop = ReserveSpec {
        name: Some("r".into()),
        update: true,
        every: Some(None),
        ..ReserveSpec::default()
    };
    assert_eq!(
        w.reserve(stop),
        Err(ErrorCode::Reservation),
        "that one is over"
    );
    assert_eq!(w.ask(ROOT, Request::Unreserve("r".into())), OK);
    assert!(w.runs(never), "it has waited longer than the short one");
}

#[test]
fn guests_leave_when_a_reservation_begins() {
    let mut cfg = config(1);
    let mut spare = PartitionConfig::simple("spare", cfg.partitions[0].nodes.clone());
    (spare.sharing.spare, spare.default) = (true, false);
    cfg.partitions.push(spare);
    let mut w = World::with(cfg);
    let guest = |limit| JobSpec {
        partitions: vec!["spare".into()],
        ..whole(limit)
    };
    w.reserve(keep(&["n0"], 10, 30)).unwrap();
    let first = w.submit(guest(600));
    assert!(w.runs(first), "nobody plans around guests");
    w.at(10);
    assert_eq!(w.state(first).0, JobState::Preempted);
    w.report(0, first, NodeEnd::Yielded, 0, 15);
    assert_eq!(w.state(first).0, JobState::Pending);
    w.at(40);
    assert!(w.runs(first));
}

#[test]
fn a_restarted_controller_still_keeps_the_nodes() {
    let mut w = World::new();
    w.reserve(keep(&["n0"], 10, 30)).unwrap();
    let waits = w.submit(whole(20));
    for minute in [5, 20] {
        w.at(minute);
        let state = w.core.state().clone();
        let cfg = w.core.config().clone();
        w.core = Core::new(cfg, state.clone(), Time(w.now));
        (w.initial, w.log) = (state, Vec::new());
        w.hello(0, &[], Vec::new());
        assert_eq!(w.planned(waits), Some(40));
    }
    // It ends while no controller is there.
    let state = w.core.state().clone();
    let cfg = w.core.config().clone();
    w.now = HOUR * 1000;
    w.core = Core::new(cfg, state.clone(), Time(w.now));
    (w.initial, w.log) = (state, Vec::new());
    w.hello(0, &[], Vec::new());
    assert!(w.runs(waits));
    assert!(w.core.state().reservations.is_empty());
}

#[test]
fn jobs_on_several_nodes_go_around_reservations() {
    let mut w = World::with(config(3));
    let two = |spec: JobSpec| {
        let mut spec = spec;
        (spec.res.min_nodes, spec.res.max_nodes) = (2, Some(2));
        spec.res.ntasks = Some(2);
        spec
    };
    let nightly = |name: &str, nodes: &[&str], from| ReserveSpec {
        name: Some(name.into()),
        every: Some(Some(mins(100))),
        ..keep(nodes, from, 50)
    };
    // n0 is free in the first half of every 100 minutes, n1 and n2 in the second.
    w.reserve(nightly("r", &["n0"], 50)).unwrap();
    w.reserve(nightly("s", &["n1", "n2"], 0)).unwrap();
    let pair = w.submit(two(whole(50)));
    let nodes: Vec<u32> = match &w.job(pair).alloc {
        Some(a) => a.nodes.iter().map(|n| n.node.0).collect(),
        None => Vec::new(),
    };
    assert_eq!((nodes, w.planned(pair)), (Vec::new(), Some(50)));
    // Three nodes are never free together.
    let mut all = whole(1);
    (all.res.min_nodes, all.res.max_nodes, all.res.ntasks) = (3, Some(3), Some(3));
    let never = w.submit(all);
    assert_eq!((w.planned(never), w.runs(never)), (None, false));
}

#[test]
fn whoever_waited_for_guests_does_not_start_with_less_than_a_minute_left() {
    let mut cfg = config(1);
    let mut spare = PartitionConfig::simple("spare", cfg.partitions[0].nodes.clone());
    spare.sharing.spare = true;
    spare.sharing.grace = Span::from_secs(30);
    cfg.partitions.push(spare);
    let mut w = World::with(cfg);
    let mut lodger = whole(60);
    lodger.partitions = vec!["spare".into()];
    let guest = w.submit(lodger);
    let spec = ReserveSpec {
        start: Some(Time(w.now)),
        duration: Some(Span::from_secs(90)),
        ..keep(&["n0"], 0, 1)
    };
    w.reserve(spec).unwrap();
    let job = w.submit(inside(whole(10)));
    // The guest takes its time, and 45 seconds are left when it is gone.
    w.wait(45);
    w.report(0, guest, NodeEnd::Yielded, 0, 15);
    assert!(!w.runs(job), "{:?}", w.job(job));
    // Its place is free for one that needs no more than that.
    let short = w.submit(inside(JobSpec {
        limit: Some(Span::from_secs(30)),
        ..whole(1)
    }));
    assert!(w.runs(short));
}

#[test]
fn what_runs_in_a_reservation_is_not_in_its_way() {
    let mut w = World::new();
    w.reserve(keep(&["n0"], 0, 60)).unwrap();
    // Operators can use every reservation, and so can those whose own group is named.
    let submit = |w: &mut World, cred: Cred| {
        let request = Request::Submit(Box::new(inside(whole(50))));
        w.ask_as(1, cred.into(), request)
    };
    let Reply::Submitted { job, .. } = submit(&mut w, cred(ROOT)) else {
        panic!("refused");
    };
    assert!(w.runs(job));
    let change = ReserveSpec {
        name: Some("r".into()),
        update: true,
        duration: Some(mins(90)),
        gids: Some(vec![88]),
        ..ReserveSpec::default()
    };
    w.reserve(change).unwrap();
    assert!(w.runs(job));
    let member = Cred {
        gid: 88,
        ..cred(OTHER)
    };
    assert!(matches!(submit(&mut w, member), Reply::Submitted { .. }));
}

#[test]
fn guests_stay_until_a_reservation_begins_and_in_their_own() {
    let mut cfg = config(2);
    let mut spare = PartitionConfig::simple("spare", cfg.partitions[0].nodes.clone());
    (spare.sharing.spare, spare.default) = (true, false);
    cfg.partitions.push(spare);
    let mut w = World::with(cfg);
    let guest = || JobSpec {
        partitions: vec!["spare".into()],
        ..whole(600)
    };
    let first = w.submit(guest());
    let second = w.submit(guest());
    let on = |w: &World, id| w.job(id).alloc.as_ref().unwrap().nodes[0].node.0;
    // Whoever is on n0 has to go in minute 10, and nobody before.
    w.reserve(keep(&["n0"], 10, 60)).unwrap();
    assert!(w.runs(first) && w.runs(second));
    let (gone, stays) = if on(&w, first) == 0 {
        (first, second)
    } else {
        (second, first)
    };
    w.at(10);
    assert_eq!(
        (w.state(gone).0, w.runs(stays)),
        (JobState::Preempted, true)
    );
    w.report(0, gone, NodeEnd::Yielded, 0, 15);
    // One that belongs there may stay when another reservation begins.
    let own = w.submit(inside(guest()));
    assert!(w.runs(own));
    let other = ReserveSpec {
        name: Some("s".into()),
        ..keep(&["n1"], 20, 10)
    };
    w.reserve(other).unwrap();
    w.at(20);
    assert_eq!((w.runs(own), w.state(stays).0), (true, JobState::Preempted));
}

#[test]
fn what_comes_after_a_reservation_is_no_obstacle_for_jobs_in_it() {
    let mut w = World::with(config(2));
    let two = |spec: JobSpec| {
        let mut spec = spec;
        (spec.res.min_nodes, spec.res.max_nodes) = (2, Some(2));
        spec.res.ntasks = Some(2);
        spec
    };
    w.reserve(keep(&["n0", "n1"], 0, 60)).unwrap();
    for _ in 0..2 {
        w.submit(inside(whole(10)));
    }
    // Both nodes are promised to somebody else for later.
    let later = w.submit(two(whole(100)));
    assert_eq!(w.planned(later), Some(60));
    let long = w.submit(inside(two(whole(600))));
    assert_eq!(w.planned(long), Some(10));
}

#[test]
fn an_owner_that_waited_for_guests_ends_with_its_reservation_all_the_same() {
    let mut cfg = config(1);
    let mut spare = PartitionConfig::simple("spare", cfg.partitions[0].nodes.clone());
    (spare.sharing.spare, spare.default) = (true, false);
    cfg.partitions.push(spare);
    let mut w = World::with(cfg);
    let guest = w.submit(JobSpec {
        partitions: vec!["spare".into()],
        ..whole(600)
    });
    w.reserve(keep(&["n0"], 0, 30)).unwrap();
    let own = w.submit(inside(whole(600)));
    w.wait(20);
    w.report(0, guest, NodeEnd::Yielded, 0, 15);
    assert!(w.runs(own));
    let next = w.submit(whole(10));
    assert_eq!(w.planned(next), Some(30));
}

#[test]
fn an_owner_takes_the_place_of_a_guest_in_their_reservation() {
    let mut cfg = config(1);
    let mut spare = PartitionConfig::simple("spare", cfg.partitions[0].nodes.clone());
    (spare.sharing.spare, spare.sharing.grace) = (true, Span::from_secs(10));
    cfg.partitions.push(spare);
    let mut w = World::with(cfg);
    w.reserve(keep(&["n0"], 0, 30)).unwrap();
    let guest = w.submit(inside(JobSpec {
        partitions: vec!["spare".into()],
        ..whole(600)
    }));
    assert!(w.runs(guest));
    // Somebody else has the node right after the reservation. The owner is over by then, however
    // long the guest takes to leave.
    let next = w.submit(whole(10));
    assert_eq!(w.planned(next), Some(30));
    let own = w.submit(inside(whole(600)));
    assert_eq!(w.state(guest).0, JobState::Preempted);
    w.wait(10);
    w.report(0, guest, NodeEnd::Yielded, 0, 15);
    assert!(w.runs(own));
    assert_eq!(w.planned(next), Some(30));
}

#[test]
fn guests_wait_for_their_reservation_like_everybody() {
    let mut cfg = config(1);
    let mut spare = PartitionConfig::simple("spare", cfg.partitions[0].nodes.clone());
    (spare.sharing.spare, spare.default) = (true, false);
    cfg.partitions.push(spare);
    let guest = || {
        inside(JobSpec {
            partitions: vec!["spare".into()],
            ..whole(10)
        })
    };
    let waits = (JobState::Pending, Reason::Reservation);
    // It has yet to begin, or too little is left of it.
    let mut w = World::with(cfg.clone());
    w.reserve(keep(&["n0"], 5, 60)).unwrap();
    for spec in [guest(), inside(whole(10))] {
        let id = w.submit(spec);
        assert_eq!(w.state(id), waits);
    }
    let mut w = World::with(cfg);
    w.reserve(keep(&["n0"], 0, 30)).unwrap();
    w.wait(29 * 60 + 30);
    for spec in [guest(), inside(whole(10))] {
        let id = w.submit(spec);
        assert_eq!(w.state(id), waits);
    }
}

#[test]
fn a_job_that_can_no_longer_be_over_in_time_hears_that() {
    let mut w = World::new();
    w.reserve(keep(&["n0"], 100, 30)).unwrap();
    assert_eq!(w.submit(whole(90)), JobId(1));
    let first = w.submit(whole(60));
    assert_eq!(w.state(first), (JobState::Pending, Reason::Resources));
    // The same request, when nothing has happened since but time.
    w.at(45);
    let late = w.submit(whole(60));
    assert_eq!(w.state(late), (JobState::Pending, Reason::NodesReserved));
    let short = w.submit(whole(50));
    assert_eq!(w.state(short), (JobState::Pending, Reason::Priority));
}
