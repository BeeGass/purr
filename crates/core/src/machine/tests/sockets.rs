//! Package placement against actual controller grants. Only synthetic hardware.
use super::*;
use crate::cluster::SelectBy;
use crate::spec::SocketPlacement;

fn world(nodes: u32, cpu: bool) -> World {
    let mut cfg = config(nodes);
    cfg.params.node.constrain_devices = true;
    if cpu {
        cfg.params.select = SelectBy::Cpu;
    }
    cfg.gres_types = vec!["gpu".into()];
    for n in &mut cfg.nodes {
        n.sockets = 2;
        n.cores_per_socket = 8;
        n.devices = (0..4)
            .map(|i| DeviceConfig {
                kind: "gpu".into(),
                model: Some(if i % 2 == 0 { "large" } else { "small" }.into()),
                file: Some(format!("/fixture/card{i}")),
                shared_as: None,
                units: 1,
            })
            .collect();
    }
    let mut w = World::with(cfg);
    w.hardware.sockets = 2;
    w.hardware.cores_per_socket = 8;
    w.hardware.socket_topology = true;
    w.hardware.enforcement.devices = true;
    // Reverse reporting order to detect device ordinal assumptions.
    w.hardware.gpus = (0..4)
        .rev()
        .map(|i| FoundGpu {
            file: format!("/fixture/card{i}"),
            cores: (i / 2 * 8..i / 2 * 8 + 8).collect(),
            ..Default::default()
        })
        .collect();
    register(&mut w);
    w
}

fn register(w: &mut World) {
    for i in 0..w.core.config().nodes.len() as u32 {
        let running = w
            .core
            .jobs_on(NodeIdx(i))
            .map(|id| w.job(id).run())
            .collect::<Vec<_>>();
        w.hello(i, &running, Vec::new());
    }
}

fn socket(tasks: u32, cap: u32) -> JobSpec {
    let mut j = batch(1);
    j.res.ntasks = Some(tasks);
    j.res.max_nodes = Some(1);
    j.res.set_extras(|e| {
        e.socket = Some(SocketPlacement {
            tasks: cap,
            gpu_sockets: 0,
            bind_cores: false,
        });
    });
    j
}

fn paired() -> JobSpec {
    let mut j = socket(2, 1);
    j.res.cpus_per_task = None;
    j.res.set_extras(|e| {
        e.socket.as_mut().unwrap().gpu_sockets = 2;
        e.node_minimum.sockets = 2;
        e.cpus_per_gpu = Some(3);
    });
    j.res.gres.push(GresReq {
        kind: "gpu".into(),
        model: Some("large".into()),
        count: 2,
        per: Per::Node,
    });
    j
}

#[test]
fn socket_caps_are_hard_on_one_and_multiple_nodes_even_with_smt() {
    for cpu in [false, true] {
        let mut w = world(2, cpu);
        let mut j = socket(3, 1);
        assert_eq!(w.refuse(j.clone()), ErrorCode::Topology);
        j.res.max_nodes = Some(2);
        let id = w.submit(j);
        let grant = w.job(id).alloc.as_ref().unwrap();
        assert_eq!(grant.nodes.len(), 2);
        assert_eq!(grant.tasks(), 3);
        let width = if cpu { 16 } else { 8 };
        assert_eq!(grant.nodes[0].cores.iter().collect::<Vec<_>>(), [0, width]);
        let other = w.submit(socket(2, 1));
        let a = &w.job(other).alloc.as_ref().unwrap().nodes[0];
        assert_eq!(a.cores.iter().collect::<Vec<_>>(), [1, width + 1]);
    }
}

#[test]
fn socket_gpu_group_is_typed_local_and_keeps_floors_across_restart() {
    let mut w = world(1, false);
    let mut j = paired();
    j.res.mem = Some(MemReq::PerCpu(32));
    j.res.set_extras(|e| e.min_cpus = 11);
    let id = w.submit(j.clone());
    let a = &w.job(id).alloc.as_ref().unwrap().nodes[0];
    assert_eq!(a.cpus, 12);
    assert_eq!(a.mem_mb, 12 * 32);
    assert_eq!(a.cores.iter().filter(|c| *c >= 8).count(), 2);
    assert_eq!(
        a.devices.iter().map(|d| d.device).collect::<Vec<_>>(),
        [0, 2]
    );
    let blocked = w.submit(j);
    assert_eq!(w.state(blocked).0, JobState::Pending);
    w.restart();
    assert_eq!(w.state(blocked).0, JobState::Pending);
    w.done(id);
    assert_eq!(w.state(blocked).0, JobState::Running);
    assert_eq!(
        w.job(blocked).alloc.as_ref().unwrap().nodes[0]
            .devices
            .len(),
        2
    );
}

#[test]
fn socket_admission_rechecks_evidence_after_a_disconnected_gpu_changes_package() {
    let mut w = world(1, false);
    let first = w.submit(paired());
    let next = w.submit(paired());
    let hw = w.hardware.clone();
    // Card two moves to the package containing card zero.
    w.hardware.gpus[1].cores = (0..8).collect();
    register(&mut w);
    w.done(first);
    assert_eq!(w.state(next), (JobState::Pending, Reason::ReqNodeNotAvail));
    assert_eq!(w.refuse(paired()), ErrorCode::Topology);
    w.hardware = hw;
    register(&mut w);
    assert_eq!(w.state(next).0, JobState::Running);
}

#[test]
fn socket_unknown_packages_ambiguous_gpu_locality_and_missing_fences_fail_closed() {
    for which in 0..7 {
        let mut w = world(1, false);
        match which {
            0 => w.hardware.socket_topology = false,
            1 => w.hardware.enforcement.devices = false,
            2 => w.hardware.gpus[1].cores = (0..16).collect(),
            3 => w.hardware.gpus[1].cores = crate::bits::BitSet::new(),
            4 => w.hardware.gpus[1].file = "/fixture/not-here".into(),
            5 => w.hardware.cores_per_socket = 9,
            _ => w.hardware.gpus.push(w.hardware.gpus[1].clone()),
        }
        register(&mut w);
        assert_eq!(w.refuse(paired()), ErrorCode::Topology);
        let ordinary = w.submit(batch(1));
        assert!(w.job(ordinary).holds_resources());
    }
}

#[test]
fn socket_backfill_never_fragments_a_future_promise() {
    let mut w = world(1, false);
    let blocker = w.submit(batch(16)); // The first package is occupied.
    let owner = w.submit(socket(2, 1));
    let at = Time::from_secs(600);
    assert_eq!(w.core.scheduler().planned(), [(owner, at)]);
    let mut backfill = batch(4);
    backfill.limit = Some(Span::from_secs(900));
    backfill
        .res
        .set_extras(|e| e.time_min = Some(Span::from_secs(60)));
    let short = w.submit(backfill);
    assert_eq!(w.job(short).limit, Span::from_secs(600));
    assert_eq!(w.core.scheduler().planned().first(), Some(&(owner, at)));
    let mut long = batch(1);
    long.limit = Some(Span::from_secs(700));
    let later = w.submit(long);
    assert_eq!(w.state(later).0, JobState::Pending);
    w.now = at.0;
    w.done(short);
    w.done(blocker);
    assert_eq!(w.job(owner).start, Some(at));
}

#[test]
fn socket_job_cannot_request_partial_cards_or_malformed_ratios_over_the_api() {
    let mut w = world(1, false);
    let mut j = paired();
    j.res.gres[0].count = 3;
    assert_eq!(w.refuse(j), ErrorCode::Gres);
    let mut j = paired();
    j.res.gres[0].per = Per::Job;
    assert_eq!(w.refuse(j), ErrorCode::Gres);
    let mut j = paired();
    j.tasks.overcommit = true;
    assert_eq!(w.refuse(j), ErrorCode::Invalid);
    let mut j = paired();
    j.res.exclusive = true;
    assert_eq!(w.refuse(j.clone()), ErrorCode::Topology);
    j.res.gres.push(GresReq {
        kind: "gpu".into(),
        model: Some("small".into()),
        count: 2,
        per: Per::Node,
    });
    let id = w.submit(j);
    assert_eq!(w.job(id).alloc.as_ref().unwrap().nodes[0].devices.len(), 4);
}

#[test]
fn socket_legacy_queries_omit_only_the_new_fields() {
    let w = world(1, false);
    let resources = paired().res;
    let expected = (resources, w.hardware, 137_u16);
    let current = postcard::to_stdvec(&expected).unwrap();
    assert_eq!(
        postcard::from_bytes::<(Resources, Hardware, u16)>(&current).unwrap(),
        expected
    );
    let previous = crate::format::reply_as(3, || postcard::to_stdvec(&expected)).unwrap();
    let (request, hw, end) = crate::format::read_as(3, || {
        postcard::from_bytes::<(Resources, Hardware, u16)>(&previous)
    })
    .unwrap();
    assert_eq!(end, 137);
    assert!(request.socket_placement().is_none() && !hw.socket_topology);
    assert_eq!(request.gres, expected.0.gres);
    assert_eq!(hw.gpus, expected.1.gpus);
}

#[test]
fn socket_explicit_core_masks_get_distinct_cores_and_keep_all_siblings() {
    let mut w = world(1, false);
    let mut spec = socket(4, 2);
    spec.res
        .set_extras(|e| e.socket.as_mut().unwrap().bind_cores = true);
    let id = w.submit(spec);
    let grant = &w.job(id).alloc.as_ref().unwrap().nodes[0];
    assert_eq!(grant.cores.iter().collect::<Vec<_>>(), [0, 1, 8, 9]);
    assert_eq!(grant.cpus, 8);
}
