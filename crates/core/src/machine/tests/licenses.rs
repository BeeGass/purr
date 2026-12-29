//! Licences: counted across the cluster, planned for like nodes, and reserved.

use super::*;
use crate::msg::ReserveSpec;

/// So many nodes of 32 CPUs, and these licences.
fn world(nodes: u32, licenses: &[(&str, u32)]) -> World {
    let mut cfg = config(nodes);
    cfg.params.licenses = licenses.iter().map(|(n, c)| ((*n).into(), *c)).collect();
    World::with(cfg)
}

/// A job of so many minutes that holds licences.
fn licensed(licenses: &str, cpus: u32, mins: i64) -> JobSpec {
    let mut spec = batch(cpus);
    spec.limit = Some(Span::from_mins(mins));
    spec.res
        .set_extras(|extras| extras.licenses = Some(licenses.into()));
    spec
}

/// The same without any.
fn plain(cpus: u32, mins: i64) -> JobSpec {
    let mut spec = batch(cpus);
    spec.limit = Some(Span::from_mins(mins));
    spec
}

const RUNNING: (JobState, Reason) = (JobState::Running, Reason::None);
const SHORT: (JobState, Reason) = (JobState::Pending, Reason::Licenses);

impl World {
    fn held(&self, id: JobId) -> Vec<(&str, u32)> {
        let alloc = self.job(id).alloc.as_ref().expect("it has a place");
        let each = alloc.licenses.iter();
        each.map(|(n, c)| (n.as_str(), *c)).collect()
    }

    /// The minute at which a waiting job is planned to start.
    fn planned_at(&self, id: JobId) -> Option<i64> {
        let mut all = self.core.scheduler().planned().iter();
        all.find(|p| p.0 == id).map(|p| p.1.0 / 60_000)
    }

    fn finish(&mut self, node: u32, id: JobId) {
        self.report(node, id, NodeEnd::Ended, 0, 0);
    }

    fn node_of(&self, id: JobId) -> u32 {
        self.job(id).alloc.as_ref().expect("it runs").nodes[0]
            .node
            .0
    }
}

#[test]
fn licences_are_counted_across_the_cluster() {
    let mut w = world(2, &[("tool", 3)]);
    let first = w.submit(licensed("tool:2", 1, 10));
    assert_eq!(
        (w.state(first), w.held(first)),
        (RUNNING, vec![("tool", 2)])
    );
    // A node is free, but not two licences.
    let waits = w.submit(licensed("tool:2", 1, 10));
    assert_eq!(w.state(waits), SHORT);
    assert_eq!(w.planned_at(waits), Some(10));
    let one = w.submit(licensed("tool", 1, 10));
    assert_eq!(w.state(one), RUNNING);
    let node = w.node_of(first);
    w.finish(node, first);
    assert_eq!(w.state(waits), RUNNING);
}

#[test]
fn what_is_planned_for_is_not_taken_by_those_behind() {
    let mut w = world(2, &[("tool", 3)]);
    let first = w.submit(licensed("tool:2", 1, 10));
    let all = w.submit(licensed("tool:3", 1, 10));
    assert_eq!((w.state(all), w.planned_at(all)), (SHORT, Some(10)));
    // One more is free now. It may be taken for as long as the job ahead does not need it.
    let too_long = w.submit(licensed("tool", 1, 20));
    assert_eq!(w.state(too_long), SHORT);
    let short = w.submit(licensed("tool", 1, 5));
    assert_eq!(w.state(short), RUNNING);
    let node = w.node_of(first);
    w.finish(node, first);
    // All three at once are there only when the short one is gone.
    assert_eq!(w.state(all), SHORT);
    let node = w.node_of(short);
    w.finish(node, short);
    assert_eq!(w.state(all), RUNNING);
    assert_eq!(w.state(too_long), SHORT);
}

#[test]
fn a_job_that_waits_for_licences_keeps_its_nodes_from_then() {
    let mut w = world(1, &[("tool", 1)]);
    let first = w.submit(licensed("tool", 1, 10));
    let whole = w.submit(licensed("tool", 32, 10));
    assert_eq!((w.state(whole), w.planned_at(whole)), (SHORT, Some(10)));
    // Half of the node is free, but not past the time at which the whole of it is wanted.
    let long = w.submit(plain(16, 20));
    assert_eq!(w.state(long).0, JobState::Pending);
    let short = w.submit(plain(16, 5));
    assert_eq!(w.state(short), RUNNING);
    w.finish(0, short);
    w.finish(0, first);
    assert_eq!(w.state(whole), RUNNING);
    assert_eq!(w.state(long).0, JobState::Pending);
}

#[test]
fn a_licence_frees_when_its_job_ends_however_it_ends() {
    let mut w = world(1, &[("tool", 1)]);
    let first = w.submit(licensed("tool", 1, 10));
    let second = w.submit(licensed("tool", 1, 10));
    assert_eq!(w.state(second), SHORT);
    assert_eq!(w.ask(USER, cancel(first)), OK);
    // Its node has yet to say that it is gone.
    assert_eq!(w.state(second), SHORT);
    w.finish(0, first);
    assert_eq!(w.state(second), RUNNING);
    let third = w.submit(licensed("tool", 1, 10));
    // Past its limit it still holds what it holds.
    w.wait(11 * 60);
    assert_eq!(w.state(third), SHORT);
    w.report(0, second, NodeEnd::TimeLimit, 0, 0);
    assert_eq!(w.state(third), RUNNING);
}

#[test]
fn any_one_of_several_licences_will_do() {
    let mut w = world(2, &[("fast", 1), ("slow", 1)]);
    let first = w.submit(licensed("fast|slow", 1, 10));
    let second = w.submit(licensed("fast|slow", 1, 10));
    assert_eq!(w.held(first), [("fast", 1)]);
    assert_eq!(w.held(second), [("slow", 1)]);
    let third = w.submit(licensed("fast|slow", 1, 10));
    assert_eq!((w.state(third), w.planned_at(third)), (SHORT, Some(10)));
    let node = w.node_of(second);
    w.finish(node, second);
    assert_eq!(
        (w.state(third), w.held(third)),
        (RUNNING, vec![("slow", 1)])
    );
}

#[test]
fn the_plan_of_a_job_in_one_partition_is_not_in_its_way_in_another() {
    let mut cfg = config(2);
    cfg.params.licenses = vec![("tool".into(), 1)];
    cfg.partitions = [("one", "n0"), ("two", "n1")]
        .map(|(name, node)| PartitionConfig::simple(name, vec![node.into()]))
        .into();
    let mut w = World::with(cfg);
    let on = |part: &str, spec: JobSpec| JobSpec {
        partitions: vec![part.into()],
        ..spec
    };
    let busy = w.submit(on("one", plain(32, 30)));
    assert_eq!(w.state(busy), RUNNING);
    let mut both = licensed("tool", 1, 30);
    both.partitions = vec!["one".into(), "two".into()];
    let both = w.submit(both);
    assert_eq!((w.state(both), w.node_of(both)), (RUNNING, 1));
}

#[test]
fn requests_that_can_never_be_met_are_refused() {
    let mut w = world(1, &[("tool", 2)]);
    for wrong in ["nosuch", "tool:3", "tool|tool:3", "tool,x|tool", "tool:x"] {
        assert_eq!(
            w.refuse(licensed(wrong, 1, 10)),
            ErrorCode::License,
            "{wrong}"
        );
    }
    // None of a licence is a request like any other.
    let none = w.submit(licensed("tool:0", 1, 10));
    assert_eq!((w.state(none), w.held(none)), (RUNNING, Vec::new()));
    // Unless the site would rather have them wait.
    let mut cfg = config(1);
    cfg.params.licenses = vec![("tool".into(), 2)];
    cfg.params.allow_zero_lic = true;
    let mut w = World::with(cfg);
    let over = w.submit(licensed("tool:3", 1, 10));
    assert_eq!((w.state(over), w.planned_at(over)), (SHORT, None));
}

#[test]
fn licences_are_still_held_after_a_restart() {
    let mut w = world(1, &[("tool", 1)]);
    let first = w.submit(licensed("tool", 1, 10));
    w.restart();
    let second = w.submit(licensed("tool", 1, 10));
    assert_eq!(w.state(second), SHORT);
    w.finish(0, first);
    assert_eq!(w.state(second), RUNNING);
}

#[test]
fn the_licences_of_a_job_can_be_changed() {
    let mut w = world(1, &[("tool", 2), ("other", 1)]);
    let first = w.submit(licensed("tool:2", 1, 10));
    let second = w.submit(licensed("tool", 1, 10));
    let update = |w: &mut World, id: JobId, to: Option<&str>| {
        let changes = vec![JobChange::Licenses(to.map(Into::into))];
        let jobs = JobSel::job(id);
        let reply = w.ask(USER, Request::Update { jobs, changes });
        failed(&reply)
    };
    // A waiting job may ask for something else.
    assert_eq!(
        update(&mut w, second, Some("nosuch")),
        Some(ErrorCode::License)
    );
    assert_eq!(update(&mut w, second, Some("other")), None);
    assert_eq!(
        (w.state(second), w.held(second)),
        (RUNNING, vec![("other", 1)])
    );
    // A running one too, as far as what is free goes.
    let third = w.submit(licensed("tool", 1, 10));
    assert_eq!(w.state(third), SHORT);
    let too_much = update(&mut w, first, Some("other"));
    assert_eq!(too_much, Some(ErrorCode::License));
    assert_eq!(update(&mut w, first, Some("tool")), None);
    assert_eq!(w.held(first), [("tool", 1)]);
    assert_eq!(w.state(third), RUNNING);
    assert_eq!(update(&mut w, first, None), None);
    assert_eq!(
        (w.held(first), w.job(first).spec.res.licenses()),
        (Vec::new(), None)
    );
}

#[test]
fn an_owner_cannot_take_licences_that_an_earlier_job_waits_for() {
    let mut w = world(3, &[("tool", 2)]);
    w.submit(licensed("tool", 1, 10));
    let waiting = w.submit(licensed("tool:2", 1, 10));
    let long = w.submit(plain(1, 30));
    assert_eq!((w.state(waiting), w.state(long)), (SHORT, RUNNING));
    let change = |who| {
        let changes = vec![JobChange::Licenses(Some("tool".into()))];
        let jobs = JobSel::job(long);
        (who, Request::Update { jobs, changes })
    };
    let (who, request) = change(USER);
    assert_eq!(failed(&w.ask(who, request)), Some(ErrorCode::License));
    let (who, request) = change(ROOT);
    assert_eq!(failed(&w.ask(who, request)), None);
    assert_eq!(w.held(long), [("tool", 1)]);
}

/// Licences alone, for the usual user, from now on for an hour.
fn kept(name: &str, licenses: &[(&str, u32)]) -> ReserveSpec {
    ReserveSpec {
        name: Some(name.into()),
        start: Some(Time(0)),
        duration: Some(Span::from_mins(60)),
        uids: Some(vec![USER]),
        licenses: Some(licenses.iter().map(|(n, c)| ((*n).into(), *c)).collect()),
        ..ReserveSpec::default()
    }
}

#[test]
fn a_reservation_keeps_licences_for_its_jobs() {
    let mut w = world(2, &[("tool", 4)]);
    let reserve =
        |w: &mut World, spec: ReserveSpec| match w.ask(ROOT, Request::Reserve(Box::new(spec))) {
            Reply::Reserved(_) => Ok(()),
            Reply::Refused(e) => Err(e.code),
            other => panic!("{other:?}"),
        };
    assert_eq!(reserve(&mut w, kept("r", &[("tool", 3)])), Ok(()));
    // Never more than there are, with all that overlap.
    for wrong in [&[("tool", 2)][..], &[("nosuch", 1)]] {
        assert_eq!(
            reserve(&mut w, kept("s", wrong)),
            Err(ErrorCode::License),
            "{wrong:?}"
        );
    }
    // Those who are not in it get what it does not keep.
    let outside = w.submit_as(OTHER, licensed("tool:2", 1, 90));
    assert_eq!(w.state(outside), SHORT);
    assert_eq!(w.planned_at(outside), Some(60));
    let one = w.submit_as(OTHER, licensed("tool", 1, 10));
    assert_eq!(w.state(one), RUNNING);
    // One of its jobs runs on any node, with its licences and what else is free.
    let mut inside = licensed("tool:3", 1, 10);
    inside.res.reservation = Some("r".into());
    let inside = w.submit(inside);
    assert_eq!(w.state(inside), RUNNING);
    w.wait(61 * 60);
    w.finish(w.node_of(one), one);
    w.finish(w.node_of(inside), inside);
    assert_eq!(w.state(outside), RUNNING);
}

#[test]
fn a_job_of_a_licence_reservation_starts_only_while_enough_of_it_is_left() {
    let mut w = world(2, &[("tool", 1)]);
    let reply = w.ask(ROOT, Request::Reserve(Box::new(kept("r", &[("tool", 1)]))));
    assert!(matches!(reply, Reply::Reserved(_)), "{reply:?}");
    w.wait(59 * 60 + 30);
    let mut late = licensed("tool", 1, 10);
    late.res.reservation = Some("r".into());
    let late = w.submit(late);
    assert_eq!(w.state(late).0, JobState::Pending);
}

#[test]
fn licences_and_nodes_that_are_never_free_together_give_no_plan() {
    let mut w = world(1, &[("tool", 1)]);
    let every = Some(Some(Span::from_mins(2)));
    let node = ReserveSpec {
        nodes: Some(vec!["n0".into()]),
        licenses: None,
        uids: Some(vec![OTHER]),
        duration: Some(Span::from_mins(1)),
        every,
        ..kept("node", &[])
    };
    let tool = ReserveSpec {
        start: Some(Time(60_000)),
        duration: Some(Span::from_mins(1)),
        every,
        uids: Some(vec![OTHER]),
        ..kept("tool", &[("tool", 1)])
    };
    for spec in [node, tool] {
        let reply = w.ask(ROOT, Request::Reserve(Box::new(spec)));
        assert!(matches!(reply, Reply::Reserved(_)), "{reply:?}");
    }
    let mut short = licensed("tool", 1, 1);
    short.limit = Some(Span::from_secs(20));
    let waits = w.submit(short);
    assert_eq!(
        (w.state(waits).0, w.planned_at(waits)),
        (JobState::Pending, None)
    );
}

#[test]
fn a_guest_keeps_its_licences_until_it_is_done() {
    let mut cfg = config(2);
    cfg.params.licenses = vec![("tool".into(), 1)];
    let mut spare = PartitionConfig::simple("spare", cfg.partitions[0].nodes.clone());
    spare.sharing.spare = true;
    cfg.partitions.push(spare);
    let mut w = World::with(cfg);
    let mut guest = licensed("tool", 1, 10);
    guest.partitions = vec!["spare".into()];
    let guest = w.submit(guest);
    assert_eq!(w.state(guest), RUNNING);
    // Licences are not taken back from guests, so an owner waits for this one.
    let owner = w.submit(licensed("tool", 1, 10));
    assert_eq!((w.state(owner), w.planned_at(owner)), (SHORT, Some(10)));
    let ended = w.said().into_iter();
    let ended = ended.filter(|e| matches!(e, Effect::ToNode(_, CtlMsg::End { .. })));
    assert_eq!(ended.count(), 0, "it was sent away");
    w.finish(w.node_of(guest), guest);
    assert_eq!(w.state(owner), RUNNING);
    // And a guest may not take what an owner waits for.
    let other = w.submit(licensed("tool", 1, 10));
    assert_eq!(w.state(other), SHORT);
    let mut again = licensed("tool", 1, 10);
    again.partitions = vec!["spare".into()];
    let again = w.submit(again);
    assert_eq!(w.state(again), SHORT);
    w.finish(w.node_of(owner), owner);
    assert_eq!(w.state(other), RUNNING);
    assert_eq!(w.state(again), SHORT);
}

#[test]
fn test_submit_with_far_begin_does_not_hang_with_held_licenses() {
    let mut w = world(1, &[("tool", 1)]);
    let running = w.submit(licensed("tool", 1, 10));
    assert_eq!(w.state(running), RUNNING);

    for begin in [Time::FAR, Time(i64::MAX)] {
        let mut probe = plain(1, 5);
        probe.begin = Some(begin);
        let reply = w.ask(USER, Request::TestSubmit(Box::new(probe)));
        assert!(
            matches!(&reply, Reply::Refused(err) if err.code == ErrorCode::NodeConfig),
            "{begin:?}: {reply:?}"
        );
    }

    // One millisecond before `Time::FAR`, `now + INSTANT` still advances past `now`.
    let mut just_before = plain(1, 5);
    just_before.begin = Some(Time::FAR - Span(1));
    let reply = w.ask(USER, Request::TestSubmit(Box::new(just_before)));
    assert!(matches!(reply, Reply::Estimate { .. }), "{reply:?}");
    assert_eq!(w.state(running), RUNNING);
}
