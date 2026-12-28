use super::*;

use purr_core::spec::GresReq;
use purr_net::sites::Capacity;

fn route() -> Route {
    Route {
        federation: "lab".into(),
        home: "a".into(),
        owner: String::new(),
        key: "trial".into(),
        site: String::new(),
        digest: [0; 32],
        dataset: Some("sample".into()),
        fabric: Some("fast".into()),
        staged: false,
    }
}

fn profile() -> Capacity {
    let shape = Shape {
        cpus: 12,
        memory_mib: 4000,
        gpus: 4,
        datasets: vec!["sample".into()],
        fabrics: vec!["fast".into()],
    };
    Capacity {
        shape,
        nodes: 4,
        online: 3,
        idle: 2,
    }
}

#[test]
fn resources_and_both_locality_tags_must_coincide_for_a_positive_hint() {
    let mut route = route();
    let res = Resources {
        min_nodes: 2,
        cpus_per_task: Some(4),
        mem: Some(MemReq::PerCpu(1000)),
        gres: vec![GresReq {
            kind: "gpu".into(),
            per: Per::Node,
            count: 4,
            model: None,
        }],
        ..Resources::default()
    };
    let mut a = profile();
    let mut b = profile();
    a.shape.datasets.clear();
    b.shape.fabrics.clear();
    let mut sample = Summary {
        capacity: vec![a, b],
        ..Summary::default()
    };
    assert_eq!(hint(&sample, &res, &route), Hint::Unlikely);
    sample.partial = true;
    assert_eq!(hint(&sample, &res, &route), Hint::Unknown);
    sample.partial = false;
    route.staged = true;
    assert_eq!(hint(&sample, &res, &route), Hint::Fit(333));
    sample.capacity[0].shape.gpus = 3;
    assert_eq!(hint(&sample, &res, &route), Hint::Unlikely);
    sample.capacity[0].shape.gpus = 4;
    sample.capacity[0].shape.memory_mib = 3999;
    assert_eq!(hint(&sample, &res, &route), Hint::Unlikely);
    sample.capacity[0].shape.memory_mib = 4000;
    sample.capacity[0].online = 1;
    sample.capacity[0].idle = 1;
    assert_eq!(hint(&sample, &res, &route), Hint::Unlikely);
}

#[test]
fn equally_sized_sites_rank_by_queue_pressure() {
    let route = route();
    let res = Resources::default();
    let mut sample = Summary {
        capacity: vec![profile()],
        ..Summary::default()
    };
    let light = hint(&sample, &res, &route);
    sample.queued = 6;
    assert_eq!(hint(&sample, &res, &route), Hint::Fit(2333));
    assert!(light < hint(&sample, &res, &route));
    sample.queued = u64::MAX;
    assert!(light < hint(&sample, &res, &route));
}
