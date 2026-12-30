//! The search finds what trying every instant finds, on random clusters with running jobs,
//! plans and reservations. A search for what never comes is soon over.

use std::sync::Arc;

use proptest::prelude::*;

use super::super::node::Demand;
use super::super::tests::{gres, node_name};
use super::super::{Holder, NodeInput};
use super::*;
use crate::cluster::{NodeConfig, PartitionConfig, SelectBy};
use crate::ids::{NodeIdx, PartIdx};
use crate::reserve::Period;
use crate::spec::Resources;
use crate::time::Span;

/// Whatever keeps a job waiting begins before this, but for reservations that come again.
const BUSY: i64 = 120;
/// By then a job has started if it ever does, with few exceptions.
const HORIZON: i64 = 400;

#[derive(Clone, Debug)]
struct Machine {
    cores: u16,
    weight: u32,
    usable: bool,
    /// Jobs: cores and time limit.
    running: Vec<(u32, i64)>,
    /// Cores, beginning and time limit.
    planned: Vec<(u32, i64, i64)>,
    reserved: [bool; 2],
}

/// How long a job may run, which is sometimes for ever.
fn limit() -> impl Strategy<Value = i64> {
    prop_oneof![12 => 1..100_i64, 1 => Just(Span::UNLIMITED.0)]
}

fn machine() -> impl Strategy<Value = Machine> {
    let running = proptest::collection::vec((1..9_u32, limit()), 0..4);
    let planned = proptest::collection::vec((1..9_u32, 0..BUSY, limit()), 0..4);
    let reserved = proptest::array::uniform2(any::<bool>());
    let usable = proptest::bool::weighted(0.9);
    (2..13_u16, 1..3_u32, usable, running, planned, reserved).prop_map(
        |(cores, weight, usable, running, planned, reserved)| Machine {
            cores,
            weight,
            usable,
            running,
            planned,
            reserved,
        },
    )
}

fn period() -> impl Strategy<Value = Period> {
    let pause = proptest::option::weighted(0.3, 1..80_i64);
    let ends = (0..BUSY, 1..50_i64, pause).prop_map(|(from, lasts, pause)| Period {
        from: Time(from),
        until: Time(from + lasts),
        every: pause.map(|p| Span(lasts + p)),
    });
    let never_ends = (0..BUSY).prop_map(|from| Period {
        from: Time(from),
        until: Time::FAR,
        every: None,
    });
    prop_oneof![5 => ends, 1 => never_ends]
}

fn cluster(machines: &[Machine], periods: &[Period], plain: bool) -> Scheduler {
    let names: Vec<String> = (0..machines.len()).map(|i| format!("n{i}")).collect();
    let nodes = names.iter().zip(machines).map(|(name, m)| {
        let mut cfg = NodeConfig::simple(name, m.cores, 1, 1000);
        cfg.weight = m.weight;
        NodeInput {
            cfg: Some(Arc::new(cfg)),
            caches: Vec::new(),
            usable: m.usable,
        }
    });
    let nodes: Vec<NodeInput> = nodes.collect();
    let all = (0..machines.len() as u32).map(NodeIdx).collect();
    let parts = [Some((PartitionConfig::simple("main", names), all))];
    let mut s = Scheduler::new(&nodes, &parts, SelectBy::Core, false, 9, &gres, Time(0));
    let holders = periods.iter().enumerate().map(|(i, period)| {
        let nodes = (0..).zip(machines).filter(|(_, m)| m.reserved[i]);
        Holder {
            name: format!("r{i}"),
            period: *period,
            nodes: nodes.map(|(n, _)| NodeIdx(n)).collect(),
            maintenance: false,
            anywhere: false,
            licenses: Vec::new(),
            core_cnt: Vec::new(),
        }
    });
    s.set_reservations(holders.collect());
    s.set_plain(plain);
    let mut free = vec![0; 2];
    for (n, m) in s.nodes.iter_mut().zip(machines) {
        for (cores, limit) in &m.running {
            let end = Time(0) + Span(*limit);
            n.base.window_min(Time(0), end, &mut free);
            n.base.take(Time(0), end, &[free[0].min(*cores), 0]);
        }
    }
    s.begin_pass(Time(0));
    for (n, m) in s.nodes.iter_mut().zip(machines) {
        for (cores, from, limit) in &m.planned {
            let (from, end) = (Time(*from), Time(*from) + Span(*limit));
            n.sky().window_min(from, end, &mut free);
            n.reserve(from, end, &[free[0].min(*cores), 0]);
        }
    }
    s
}

prop_compose! {
    fn request()(
        min in prop_oneof![1 => Just(1), 5 => 2..5_u32],
        more in proptest::option::weighted(0.7, prop_oneof![Just(0), 0..3_u32]),
        tasks in proptest::option::weighted(0.8, 1..30_u32),
        per_node in proptest::option::weighted(0.2, 3..9_u32),
        cpus in 1..4_u32,
        exclusive in proptest::bool::weighted(0.1),
        reserved in proptest::bool::weighted(0.2),
    ) -> Resources {
        Resources {
            min_nodes: min,
            max_nodes: more.map(|more| min + more),
            ntasks: tasks,
            ntasks_per_node: per_node,
            cpus_per_task: Some(cpus),
            exclusive,
            reservation: reserved.then(|| "r0".to_owned()),
            ..Resources::default()
        }
    }
}

fn shape_of(s: &Scheduler, res: &Resources, limit: i64) -> Shape {
    let shape = s.shape(PartIdx(0), res, Span(limit), false, &gres, &node_name);
    shape.unwrap()
}

/// Two halves of the cluster are kept by turns, and a job wants all of it.
#[test]
fn a_search_for_what_never_comes_is_soon_over() {
    const NODES: i64 = 200;
    let machine = |i: i64| Machine {
        cores: 4,
        weight: 1,
        usable: true,
        running: vec![(1, 50 + i)],
        planned: Vec::new(),
        reserved: [i % 2 == 0, i % 2 == 1],
    };
    let machines: Vec<Machine> = (0..NODES).map(machine).collect();
    let period = |from| Period {
        from: Time(from),
        until: Time(from + 100),
        every: Some(Span(200)),
    };
    let s = cluster(&machines, &[period(0), period(100)], false);
    let all = Resources {
        min_nodes: NODES as u32,
        max_nodes: Some(NODES as u32),
        ntasks: Some(4 * NODES as u32),
        ..Resources::default()
    };
    let shape = shape_of(&s, &all, 50);
    let mut looked = 0;
    let found = s.earliest_set(&shape, Time(0), &mut Vec::new(), &mut looked);
    assert!(found.is_none());
    // Every node a few times, and not whenever something changes.
    assert!(looked < 40 * NODES as usize, "{looked}");
}

/// Or many such searches would seem to be nothing, and take the time of everybody else.
#[test]
fn a_search_that_fails_at_once_counts_too() {
    let machine = |i| Machine {
        cores: 4,
        weight: 1,
        usable: i < 9,
        running: Vec::new(),
        planned: Vec::new(),
        reserved: [false; 2],
    };
    let machines: Vec<Machine> = (0..10).map(machine).collect();
    let s = cluster(&machines, &[], false);
    let all = Resources {
        nodelist: (0..10).map(|i| format!("n{i}")).collect(),
        ..Resources::default()
    };
    let mut looked = 0;
    let shape = shape_of(&s, &all, 50);
    let found = s.earliest_set(&shape, Time(0), &mut Vec::new(), &mut looked);
    assert!(found.is_none());
    assert_eq!(looked, 10 * LOOK);
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 3000,
        max_global_rejects: 30_000,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    /// The search finds the same as if every single moment was tried.
    #[test]
    fn the_first_moment_is_found(
        machines in proptest::collection::vec(machine(), 2..12),
        periods in proptest::collection::vec(period(), 0..3),
        mut res in request(),
        named in proptest::collection::vec(any::<prop::sample::Index>(), 0..3),
        limit in limit(),
        plain in any::<bool>(),
    ) {
        let s = cluster(&machines, &periods, plain);
        if res.min_nodes >= 2 {
            let named = named.iter().map(|n| format!("n{}", n.index(machines.len())));
            res.nodelist = named.collect();
        }
        let shape = s.shape(PartIdx(0), &res, Span(limit), false, &gres, &node_name);
        let Some(shape) = shape.ok().filter(|s| !s.is_single_node()) else {
            return Err(TestCaseError::reject("not a job on several nodes"));
        };
        let mut low = Vec::new();
        let tried = (0..HORIZON).find_map(|t| {
            let view = View::Owner(Time(t), shape.stay.until(Time(t)));
            Some((Time(t), s.best_set(&shape, view, &shape.candidates, &mut low)?))
        });
        let found = s.earliest_set(&shape, Time(0), &mut low, &mut 0);
        let tasks = |places: Vec<(NodeIdx, Demand)>| -> Vec<(NodeIdx, u32)> {
            places.into_iter().map(|(n, d)| (n, d.tasks)).collect()
        };
        let tried = tried.map(|(at, places)| (at, tasks(places)));
        let found = found.map(|(at, places)| (at, tasks(places)));
        prop_assert_eq!(found.filter(|(at, _)| *at < Time(HORIZON)), tried);
    }
}
