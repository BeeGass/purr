//! Preference changes must preserve reachability, grants and hard constraints.

use super::*;
use crate::budget::{Demand, Domain};
use crate::pressure::Sample;
use crate::topology::{Plugin, Unit};

fn where_is(w: &World, job: JobId) -> Vec<u32> {
    w.job(job)
        .alloc
        .as_ref()
        .unwrap()
        .nodes
        .iter()
        .map(|n| n.node.0)
        .collect()
}

fn tag(name: &str) -> JobSpec {
    let mut job = batch(2);
    job.res.set_extras(|e| e.dataset = Some(name.into()));
    job
}

#[test]
fn exclusive_peaks_become_a_user_specific_floor_after_replay() {
    let mut cfg = config(2);
    cfg.params.node.placement_meter = Some("/local/metrics".into());
    cfg.params.node.learn_power = true;
    cfg.params.budgets = vec![Domain {
        name: "rack".into(),
        partitions: vec!["main".into()],
        limit: Demand {
            watts: 500,
            ..Demand::default()
        },
        floor: Demand::default(),
    }];
    let mut w = World::with(cfg);
    let mut spec = batch(2);
    spec.res.exclusive = true;
    let training = w.submit(spec.clone());
    let node = where_is(&w, training)[0];
    w.wait(17);
    report(&mut w, node, "20 55 350 0 0");
    w.wait(2);
    report(&mut w, node, "20 55 320 0 0");
    w.report(node, training, NodeEnd::Ended, 0, 0);
    w.restart();
    w.hello(1, &[], Vec::new());
    let mut busy = batch(1);
    busy.name = "other".into();
    busy.res.set_extras(|e| e.budget.watts = 200);
    let neighbor = w.submit(busy);
    let second = w.submit(spec.clone());
    assert_eq!(w.job(second).spec.res.budget().watts, 350);
    assert_eq!(w.state(second).0, JobState::Pending);
    let another = w.submit_as(OTHER, spec.clone());
    assert_eq!(w.job(another).spec.res.budget().watts, 0);
    assert_eq!(w.state(another).0, JobState::Running);
    spec.res.set_extras(|e| {
        e.budget.watts = 400;
        e.learned_watts = 999;
    });
    let more = w.submit(spec);
    assert_eq!(w.job(more).spec.res.budget().watts, 400);
    w.report(where_is(&w, neighbor)[0], neighbor, NodeEnd::Ended, 0, 0);
    assert_eq!(w.state(second).0, JobState::Running);
    let spec = &w.job(second).spec;
    assert_eq!(
        w.core
            .state()
            .power_profiles
            .prediction(spec, Time::from_secs(8 * 86400)),
        None
    );
}

fn report(w: &mut World, node: u32, sample: &str) {
    w.input(Input::Node {
        conn: ConnId(100 + u64::from(node)),
        node: NodeIdx(node),
        msg: NodeMsg::Placement(Some(Sample::parse(sample).unwrap())),
    });
}

#[test]
fn cache_affinity_never_relaxes_constraints_or_prevents_fallback() {
    let mut cfg = config(3);
    cfg.nodes[2].features = vec!["data_tiny".into()];
    cfg.nodes[1].features = vec!["compute".into()];
    let mut w = World::with(cfg);
    let cached = w.submit(tag("tiny"));
    assert_eq!(where_is(&w, cached), [2]);
    let mut hard = tag("tiny");
    hard.res.constraint = Some(crate::spec::Constraint::Has("compute".into()));
    let job = w.submit(hard);
    assert_eq!(where_is(&w, job), [1]);
    let any = w.submit(tag("absent"));
    assert_eq!(w.state(any).0, JobState::Running);
    assert_eq!(w.refuse(tag("f/../oo")), ErrorCode::Invalid);
}

#[test]
fn live_pressure_and_affinity_change_placement_until_expiry() {
    for hot in [
        "22 85 100 0 0",
        "28 50 100 0 0",
        "22 50 100 0 5000",
        "22 50 600 0 0",
    ] {
        let mut cfg = config(2);
        cfg.params.node.placement_meter = Some("/local/metrics".into());
        let mut w = World::with(cfg);
        report(&mut w, 0, hot);
        report(&mut w, 1, "22 50 100 0 0 train");
        let cool = w.submit(batch(1));
        assert_eq!(where_is(&w, cool), [1], "{hot}");
        w.report(1, cool, NodeEnd::Ended, 0, 0);
        report(&mut w, 0, "22 50 100 0 0");
        let cfg = w.core.config().clone();
        w.input(Input::Configured(Box::new(cfg)));
        let cached = w.submit(tag("train"));
        assert_eq!(where_is(&w, cached), [1]);
        w.report(1, cached, NodeEnd::Ended, 0, 0);
        w.wait(8);
        let expired = w.submit(tag("train"));
        assert_eq!(where_is(&w, expired), [0]);
        w.lose(1);
        w.hello_as(1, &[], Vec::new(), [2; 16], 233);
        report(&mut w, 1, "21 50 1 0 0 new");
        let stale = w.submit(tag("new"));
        assert_eq!(where_is(&w, stale), [0]);
    }
}

fn tree() -> ClusterConfig {
    let mut cfg = config(4);
    cfg.params.node.balance_fabric = true;
    cfg.topology.plugin = Plugin::Tree;
    cfg.topology.units = vec![
        Unit {
            name: "left".into(),
            nodes: vec!["n0".into(), "n1".into()],
            link_speed: 1000,
            ..Unit::default()
        },
        Unit {
            name: "right".into(),
            nodes: vec!["n2".into(), "n3".into()],
            link_speed: 1000,
            ..Unit::default()
        },
        Unit {
            name: "root".into(),
            nodes: cfg.nodes.iter().map(|n| n.name.clone()).collect(),
            switches: vec!["left".into(), "right".into()],
            level: 1,
            link_speed: 10000,
        },
    ];
    cfg.params.budgets = vec![Domain {
        name: "net".into(),
        partitions: vec!["main".into()],
        limit: Demand {
            network_mbps: 5000,
            ..Demand::default()
        },
        floor: Demand::default(),
    }];
    cfg
}

#[test]
fn a_leaf_reservation_reaches_its_spine_and_outlives_the_first_departure() {
    let mut w = World::with(tree());
    let mut busy = batch(2);
    busy.res.set_extras(|e| e.budget.network_mbps = 800);
    busy.res.min_nodes = 2;
    busy.res.max_nodes = Some(2);
    busy.res.ntasks = Some(2);
    busy.res.nodelist = vec!["n0".into(), "n1".into()];
    let holder = w.submit(busy);
    assert_eq!(where_is(&w, holder), [0, 1]);
    let mut wide = batch(1);
    wide.res.min_nodes = 2;
    wide.res.max_nodes = Some(2);
    wide.res.ntasks = Some(2);
    let across = w.submit(wide);
    assert_eq!(where_is(&w, across), [2, 3]);
    w.report(1, holder, NodeEnd::Ended, 0, 0);
    w.restart();
    for i in 1..4 {
        let runs: Vec<_> = w
            .core
            .jobs_on(NodeIdx(i))
            .map(|id| w.job(id).run())
            .collect();
        w.hello(i, &runs, Vec::new());
    }
    let single = w.submit(batch(1));
    assert!(where_is(&w, single)[0] >= 2);
    w.done(holder);
    let after = w.submit(batch(1));
    assert_eq!(w.state(after).0, JobState::Running);
}
