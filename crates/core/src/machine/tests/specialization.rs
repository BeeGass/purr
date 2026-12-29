//! Reservations keep a full scheduler footprint and a separate application mask.
use super::*;
use crate::bits::BitSet;
use crate::cluster::SelectBy;
use crate::job::NodeAlloc;
use crate::spec::SocketPlacement;
use crate::specialization::{Policy, Request as Spec};

fn configure(nodes: u32, by: SelectBy) -> ClusterConfig {
    let mut cfg = config(nodes);
    cfg.params.select = by;
    cfg.params.allow_spec_resources_usage = true;
    cfg.params.node.constrain_cores = true;
    for n in &mut cfg.nodes {
        n.sockets = 2;
        n.cores_per_socket = 8;
    }
    cfg
}

fn register(w: &mut World) {
    w.hardware.socket_topology = true;
    w.hardware.sockets = 2;
    w.hardware.cores_per_socket = 8;
    w.hardware.enforcement.cores = true;
    for node in 0..w.core.config().nodes.len() as u32 {
        w.hello(node, &[], Vec::new());
    }
}

fn request(reserve: Spec) -> JobSpec {
    let mut j = batch(1);
    j.res.exclusive = true;
    j.res
        .set_extras(|extra| extra.specialization = Some(reserve));
    j
}

#[test]
fn specialization_full_footprint_but_distinct_charges_under_both_selectors() {
    for by in [SelectBy::Core, SelectBy::Cpu] {
        let mut w = World::with(configure(1, by));
        register(&mut w);
        for (reservation, usable, billable) in [
            (Spec::Cores(2), 28, 28),
            (Spec::Threads(3), 29, 32),
            (Spec::Cores(0), 32, 32),
            (Spec::Threads(0), 32, 32),
        ] {
            let id = w.submit(request(reservation));
            let a = w.job(id).alloc.as_ref().unwrap();
            assert_eq!(a.cpus(), billable);
            let here = &a.nodes[0];
            assert_eq!(here.usable_cpus(), usable);
            assert_eq!(here.cores.len(), if by == SelectBy::Core { 16 } else { 32 });
            let mask = here.application.as_ref().unwrap();
            if reservation == Spec::Cores(2) {
                for i in [14, 15, 30, 31] {
                    assert!(!mask.contains(i));
                }
            }
            if reservation == Spec::Threads(3) {
                for i in [31, 15, 29] {
                    assert!(!mask.contains(i));
                }
                for i in [30, 14, 28] {
                    assert!(mask.contains(i));
                }
            }
            let small = w.submit(batch(1));
            assert_eq!(w.state(small).0, JobState::Pending);
            w.restart();
            assert_eq!(w.state(small).0, JobState::Pending);
            w.done(id);
            assert_eq!(w.state(small).0, JobState::Running);
            w.done(small);
        }
    }
}

#[test]
fn specialization_sparse_site_masks_reclaim_and_restore_even_after_a_snapshot() {
    for by in [SelectBy::Core, SelectBy::Cpu] {
        let mut cfg = configure(1, by);
        cfg.nodes[0].specialized = vec![0, 9];
        let mut w = World::with(cfg.clone());
        register(&mut w);
        let normal = w.submit(batch(28));
        let a = &w.job(normal).alloc.as_ref().unwrap().nodes[0];
        assert_eq!(a.cpus, 28);
        let policy = Policy::for_node(&cfg.nodes[0], &cfg.params).unwrap();
        assert_eq!(a.cores, policy.available(by).unwrap());
        let mut j = request(Spec::Cores(1));
        j.res.ntasks = Some(30);
        let reclaimed = w.submit(j);
        assert_eq!(w.state(reclaimed).0, JobState::Pending);
        w.done(normal);
        let here = &w.job(reclaimed).alloc.as_ref().unwrap().nodes[0];
        assert_eq!((here.usable_cpus(), here.cpus), (30, 28));
        assert!(policy.accepts(by, Some(Spec::Cores(1)), here));
        let bytes = postcard::to_stdvec(w.core.state()).unwrap();
        w.core.st = postcard::from_bytes(&bytes).unwrap();
        w.restart();
        let next = w.submit(batch(28));
        assert_eq!(w.state(next).0, JobState::Pending);
        w.done(reclaimed);
        assert_eq!(
            w.job(next).alloc.as_ref().unwrap().nodes[0].cores,
            policy.available(by).unwrap()
        );
    }
}

#[test]
fn specialization_checks_floor_socket_caps_and_multi_node_availability() {
    let mut w = World::with(configure(2, SelectBy::Core));
    register(&mut w);
    let mut j = request(Spec::Cores(14));
    j.res.min_nodes = 2;
    j.res.max_nodes = Some(2);
    j.res.ntasks = Some(4);
    j.res.set_extras(|e| {
        e.socket = Some(SocketPlacement {
            tasks: 1,
            ..SocketPlacement::default()
        });
        e.min_cpus = 4;
    });
    let mut high = j.clone();
    high.res.set_extras(|e| e.min_cpus = 5);
    assert_eq!(w.refuse(high), ErrorCode::Topology);
    let mut sockets = j.clone();
    sockets.res.ntasks = Some(5);
    assert!(matches!(
        w.refuse(sockets),
        ErrorCode::Topology | ErrorCode::NodeConfig
    ));
    let id = w.submit(j);
    let grant = w.job(id).alloc.as_ref().unwrap();
    assert_eq!(grant.cpus(), 8);
    assert_eq!(grant.tasks(), 4);
    for a in &grant.nodes {
        let mask = a.application.as_ref().unwrap();
        assert_eq!(mask.iter().collect::<Vec<_>>(), [0, 1, 16, 17]);
    }
}

#[test]
fn specialization_rejects_disabled_unverified_or_stale_nodes_and_never_lends() {
    let mut cfg = configure(1, SelectBy::Core);
    cfg.params.allow_spec_resources_usage = false;
    let mut w = World::with(cfg.clone());
    register(&mut w);
    assert_eq!(w.refuse(request(Spec::Cores(0))), ErrorCode::AccessDenied);
    cfg.params.allow_spec_resources_usage = true;
    w.input(Input::Configured(Box::new(cfg.clone())));
    let mut j = request(Spec::Threads(1));
    j.res.exclusive = false;
    assert_eq!(w.refuse(j), ErrorCode::Invalid);
    for bad in [Spec::Cores(16), Spec::Threads(32), Spec::Cores(u32::MAX)] {
        assert_eq!(w.refuse(request(bad)), ErrorCode::Topology);
    }
    let mut held = request(Spec::Threads(1));
    held.hold = true;
    let id = w.submit(held);
    w.hardware.enforcement.cores = false;
    w.hello(0, &[], Vec::new());
    w.ask(USER, Request::Release(sel(id)));
    assert_eq!(w.state(id), (JobState::Pending, Reason::ReqNodeNotAvail));
    assert_eq!(w.refuse(request(Spec::Cores(1))), ErrorCode::Topology);
    register(&mut w);
    assert_eq!(w.state(id).0, JobState::Running);
    cfg.params.spec_cores_first = true;
    w.input(Input::Configured(Box::new(cfg)));
    assert_eq!(w.admin(), NodeAdmin::Drain);
    let waiting = w.submit(batch(1));
    assert_eq!(w.state(waiting).0, JobState::Pending);
    w.done(id);
    assert_eq!(w.state(waiting).0, JobState::Running);
}

#[test]
fn specialization_cannot_lose_its_policy_while_queued() {
    let mut cfg = configure(1, SelectBy::Core);
    let mut w = World::with(cfg.clone());
    register(&mut w);
    let blocker = w.submit(batch(1));
    let pending = w.submit(request(Spec::Cores(1)));
    cfg.params.allow_spec_resources_usage = false;
    w.input(Input::Configured(Box::new(cfg.clone())));
    w.done(blocker);
    assert_eq!(
        w.state(pending),
        (JobState::Pending, Reason::ReqNodeNotAvail)
    );
    cfg.params.allow_spec_resources_usage = true;
    w.input(Input::Configured(Box::new(cfg)));
    assert_eq!(w.state(pending).0, JobState::Running);
    let change = Request::Update {
        jobs: JobSel::job(pending),
        changes: vec![JobChange::Specialization(Spec::Threads(0))],
    };
    assert_eq!(failed(&w.ask(ROOT, change)), Some(ErrorCode::JobState));
}

#[test]
fn specialization_legacy_readers_do_not_consume_the_trailing_fields() {
    let spec = request(Spec::Cores(2));
    let node = NodeAlloc {
        cores: BitSet::first(16),
        cpus: 28,
        application: Some(BitSet::first(28)),
        ..NodeAlloc::default()
    };
    let value = (spec.res, node, 919_u16);
    let bytes = crate::format::reply_as(4, || postcard::to_stdvec(&value)).unwrap();
    let (res, a, suffix) = crate::format::read_as(4, || {
        postcard::from_bytes::<(Resources, NodeAlloc, u16)>(&bytes)
    })
    .unwrap();
    assert_eq!(suffix, 919);
    assert_eq!(res.specialization(), None);
    assert_eq!(a.application, None);
    assert_eq!(a.cpus, 28);
    let full = postcard::to_stdvec(&value).unwrap();
    assert_eq!(
        postcard::from_bytes::<(Resources, NodeAlloc, u16)>(&full).unwrap(),
        value
    );
}
