//! Admission never allows a caller to choose an unavailable driver.
use super::*;
use crate::equipment::{Caps, Driver, Profile};

fn managed() -> ClusterConfig {
    let mut cfg = config(1);
    cfg.partitions[0].exclusive = true;
    cfg.params.node.hardware.push(Profile {
        name: "large".into(),
        partition: "main".into(),
        default: false,
        driver: Driver::Program("/opt/site-driver".into()),
        layout: None,
        attach_mib: Some(4096),
        caps: Caps::default(),
        peak: None,
        timeout: 5,
    });
    cfg
}

fn selected(name: &str) -> JobSpec {
    let mut spec = batch(1);
    spec.res
        .set_extras(|e| e.hardware_profile = Some(name.into()));
    spec
}

fn fabric(total: u32) -> ClusterConfig {
    let mut cfg = config(4);
    cfg.partitions[0].exclusive = true;
    cfg.params.select_memory = true;
    cfg.params.node.constrain_ram = true;
    cfg.params.node.hardware = managed().params.node.hardware;
    cfg.params
        .node
        .memory_pools
        .push(crate::equipment::MemoryPool {
            name: "rack".into(),
            capacity_mib: total,
            profiles: vec![("main".into(), "large".into())],
        });
    cfg.params.licenses = vec![("a".into(), 1), ("b".into(), 1)];
    cfg
}

fn attached(nodes: u32) -> JobSpec {
    let mut job = selected("large");
    job.res.min_nodes = nodes;
    job.res.max_nodes = Some(nodes);
    job.res.ntasks = Some(nodes);
    job.res.mem = Some(MemReq::PerNode(53_248));
    job
}

fn cleared(w: &mut World, node: u32, id: JobId) {
    w.input(Input::Node {
        conn: ConnId(100 + u64::from(node)),
        node: NodeIdx(node),
        msg: NodeMsg::MemoryReleased(w.job(id).run()),
    });
}

#[test]
fn a_cleanup_failure_never_replays_a_payload_or_hides_a_failed_secondary() {
    for requeue in [false, true] {
        for multi in [false, true] {
            let mut w = World::with(config(3));
            let mut spec = batch(1);
            spec.requeue = Some(requeue);
            if multi {
                spec.res.min_nodes = 2;
                spec.res.ntasks = Some(2);
            }
            let id = w.submit(spec);
            let run = w.job(id).run();
            if multi {
                w.report(0, id, NodeEnd::Lost, 1, 0);
            }
            let n = u32::from(multi);
            w.report(n, id, NodeEnd::CleanupFailed, 0, 0);
            w.restart();
            assert_eq!(w.job(id).run(), run);
            assert_eq!(w.state(id).0, JobState::NodeFail);
            assert!(!w.job(id).exit.success());
            assert_eq!(w.core.node_status(NodeIdx(n)).admin, NodeAdmin::Drain);
        }
    }
}

#[test]
fn missing_clearance_response_retries_without_reconnect_then_stops() {
    let mut w = World::with(fabric(4096));
    let id = w.submit(attached(1));
    let run = w.job(id).run();
    let probes =
        |w: &mut World| {
            w.said().iter().filter(|e|
        matches!(e, Effect::ToNode(NodeIdx(0), CtlMsg::CheckMemory(r)) if *r == run)
    ).count()
        };
    w.done(id);
    assert_eq!(probes(&mut w), 1);
    w.wait(1);
    assert_eq!(probes(&mut w), 0);
    w.wait(5);
    assert_eq!(probes(&mut w), 3);
    let last = w.core.state().applied;
    cleared(&mut w, 0, id);
    assert!(!w.core.memory_published(last));
    assert!(w.core.memory_published(w.core.state().applied));
    w.wait(6);
    assert_eq!(probes(&mut w), 0);
}

#[test]
fn outstanding_return_pins_the_original_profile_host_and_pool_after_eviction() {
    let mut w = World::with(fabric(4096));
    let id = w.submit(attached(1));
    let run = w.job(id).run();
    w.done(id);
    let mut state = w.core.state().clone();
    state.jobs = crate::state::JobTable::default();
    let valid = |cfg: &ClusterConfig| crate::equipment::compatible(cfg, &state);
    assert!(valid(&fabric(512)));
    let mut moved = fabric(4096);
    let mut other = moved.params.node.memory_pools[0].clone();
    moved.params.node.memory_pools[0].profiles[0].1 = "different".into();
    other.name = "other".into();
    moved.params.node.memory_pools.push(other);
    assert!(!valid(&moved));
    let mut changed = fabric(4096);
    changed.nodes[0].addr = "different".into();
    assert!(!valid(&changed));
    changed = fabric(4096);
    changed.params.node.hardware[0].driver = Driver::Program("/other".into());
    assert!(!valid(&changed));
    w.hello(0, &[run], vec![]);
    w.said();
    w.report_run(0, run, NodeEnd::Ended, 0, 0);
    assert!(w.said().iter().any(|e| matches!(e,
        Effect::ToNode(NodeIdx(0), CtlMsg::CheckMemory(r)) if *r == run)));
    assert!(w.core.state().backing.contains_key(&NodeIdx(0)));
}

#[test]
fn removing_a_failed_member_does_not_clear_unconfirmed_memory() {
    let mut w = World::with(fabric(4096));
    let id = w.submit(JobSpec {
        requeue: Some(false),
        ..attached(1)
    });
    let second = w.submit(attached(1));
    w.report(0, id, NodeEnd::Lost, 1, 0);
    assert_eq!(w.state(id).0, JobState::NodeFail);
    let mut without = fabric(4096);
    without.partitions[0].nodes.retain(|name| name != "n0");
    assert!(!crate::equipment::compatible(&without, w.core.state()));
    w.input(Input::Configured(Box::new(without)));
    assert!(w.core.config().partitions[0].nodes.contains(&"n0".into()));
    w.restart();
    for n in 1..4 {
        w.hello(n, &[], vec![]);
    }
    assert_eq!(w.state(second).0, JobState::Pending);
    let run = w.core.state().backing[&NodeIdx(0)].run;
    w.input(Input::Node {
        conn: ConnId(100),
        node: NodeIdx(0),
        msg: NodeMsg::MemoryReleased(Run {
            attempt: run.attempt + 1,
            ..run
        }),
    });
    assert_eq!(w.state(second).0, JobState::Pending);
    w.hello_as(0, &[], Vec::new(), [9; 16], 100);
    w.input(Input::Node {
        conn: ConnId(100),
        node: NodeIdx(0),
        msg: NodeMsg::MemoryReleased(run),
    });
    assert_eq!(w.state(second).0, JobState::Pending);
    w.hello(0, &[], vec![]);
    w.input(Input::Node {
        conn: ConnId(100),
        node: NodeIdx(0),
        msg: NodeMsg::MemoryReleased(run),
    });
    assert_eq!(w.state(second).0, JobState::Running);
}

#[test]
fn charges_the_fabric_once_per_node_and_never_loses_the_claim_with_the_license() {
    let mut w = World::with(fabric(8192));
    let mut request = attached(2);
    request.res.set_extras(|e| e.licenses = Some("a|b".into()));
    let held = w.submit(request);
    let grant = w.job(held).alloc.as_ref().unwrap();
    assert_eq!(grant.nodes.len(), 2);
    assert_eq!(grant.mem_mb(), 2 * 53_248);
    assert_eq!(crate::equipment::per_node(grant), Some(4096));
    let key = "purr.budget.cxl.rack.attached_mib";
    assert!(grant.licenses.contains(&(key.into(), 8192)));
    let other = w.submit(attached(1));
    assert_eq!(w.state(other), (JobState::Pending, Reason::Licenses));
    let change = Request::Update {
        jobs: JobSel::job(held),
        changes: vec![JobChange::Licenses(None)],
    };
    assert_eq!(w.ask(USER, change), OK);
    assert_eq!(
        w.job(held).alloc.as_ref().unwrap().licenses,
        [(key.into(), 8192)]
    );
    assert_eq!(w.ask(USER, cancel(held)), OK);
    w.done(held);
    assert_eq!(w.state(other).0, JobState::Pending);
    w.report(1, held, NodeEnd::Ended, 0, 15);
    assert_eq!(w.state(other).0, JobState::Pending);
    cleared(&mut w, 1, held);
    assert_eq!(w.state(other).0, JobState::Pending);
    cleared(&mut w, 0, held);
    assert_eq!(w.state(other).0, JobState::Running);
}

#[test]
fn a_fabric_needs_connected_members_and_keeps_charges_over_reload_and_recovery() {
    let mut w = World::with(fabric(8192));
    let first = w.submit(attached(1));
    let actual = w.job(first).run();
    w.restart();
    let next = w.submit(attached(1));
    for n in 1..3 {
        w.hello(n, &[], vec![]);
    }
    assert_eq!(w.state(next).0, JobState::Pending);
    w.hello(3, &[], vec![]);
    assert_eq!(w.state(next).0, JobState::Running);
    let smaller = fabric(4096);
    let mut changed = smaller.clone();
    changed.params.node.memory_pools[0].name = "renamed".into();
    assert!(!crate::equipment::compatible(&changed, w.core.state()));
    assert!(crate::equipment::compatible(&smaller, w.core.state()));
    w.input(Input::Configured(Box::new(smaller)));
    let third = w.submit(attached(1));
    w.report_run(0, actual, NodeEnd::Ended, 0, 0);
    cleared(&mut w, 0, first);
    assert_eq!(w.state(third).0, JobState::Pending);
    let node = w.job(next).alloc.as_ref().unwrap().nodes[0].node.0;
    w.report(node, next, NodeEnd::Ended, 0, 0);
    cleared(&mut w, node, next);
    assert_eq!(w.state(third).0, JobState::Running);
}

#[test]
fn a_narrower_attachment_never_violates_tasks_per_node() {
    let mut w = World::with(fabric(8192));
    let first = w.submit(attached(1));
    let mut flexible = attached(1);
    flexible.res.ntasks = Some(2);
    flexible.res.ntasks_per_node = Some(1);
    flexible.res.max_nodes = Some(2);
    let id = w.submit(flexible);
    assert_eq!(w.state(id).0, JobState::Pending);
    w.done(first);
    cleared(&mut w, 0, first);
    let grant = w.job(id).alloc.as_ref().unwrap();
    assert_eq!(grant.nodes.len(), 2);
    assert!(grant.nodes.iter().all(|n| n.tasks == 1));
}

#[test]
fn variable_width_fits_the_whole_calendar_and_unmanaged_requests_get_no_extra_memory() {
    let mut w = World::with(fabric(8192));
    let mut impossible = attached(1);
    impossible.res.mem = Some(MemReq::PerNode(53_249));
    assert_eq!(w.refuse(impossible), ErrorCode::Memory);
    let mut none = attached(1);
    none.res.set_extras(|e| e.hardware_profile = None);
    assert_eq!(w.refuse(none), ErrorCode::Memory);
    assert_eq!(w.refuse(attached(3)), ErrorCode::License);
    let mut forged = batch(1);
    forged
        .res
        .set_extras(|e| e.licenses = Some("purr.budget.cxl.rack.attached_mib".into()));
    assert_eq!(w.refuse(forged), ErrorCode::License);
    let _first = w.submit(attached(1));
    let mut flexible = attached(1);
    flexible.res.ntasks = Some(4);
    flexible.res.max_nodes = Some(4);
    flexible.res.set_extras(|e| e.spread = true);
    let id = w.submit(flexible);
    let grant = w.job(id).alloc.as_ref().unwrap();
    assert_eq!(grant.nodes.len(), 1);
    assert_eq!(grant.nodes[0].tasks, 4);
    assert_eq!(crate::equipment::per_node(grant), Some(4096));
    let third = w.submit(attached(1));
    assert_eq!(w.state(third).0, JobState::Pending);
    assert!(
        w.core
            .scheduler()
            .planned()
            .iter()
            .any(|(job, _)| *job == third)
    );
}

#[test]
fn version_three_extras_leave_the_following_field_intact() {
    let old = crate::spec::Extras {
        licenses: Some("pool:2".into()),
        cpus_per_gpu: Some(5),
        budget: crate::budget::Demand {
            watts: 75,
            ..Default::default()
        },
        ..Default::default()
    };
    let prefix = (
        &old.licenses,
        &old.prefer,
        old.contiguous,
        old.spread,
        old.segment,
        old.switches,
        old.cpus_per_gpu,
        old.time_min,
        (
            old.budget.watts,
            old.budget.io_mibps,
            old.budget.network_mbps,
        ),
    );
    let bytes = postcard::to_stdvec(&(prefix, 171_u16)).unwrap();
    let read = crate::format::read_as(3, || {
        postcard::from_bytes::<(crate::spec::Extras, u16)>(&bytes)
    });
    assert_eq!(read.unwrap(), (old, 171));
}

#[test]
fn hardware_profile_requires_its_authorized_exclusive_partition_and_replays() {
    let mut cfg = managed();
    let mut w = World::with(cfg.clone());
    assert_eq!(w.refuse(selected("unknown")), ErrorCode::Invalid);
    let job = w.submit(selected("large"));
    assert_eq!(w.state(job).0, JobState::Running);
    assert_eq!(w.job(job).alloc.as_ref().unwrap().cpus(), 32);
    let second = w.submit(batch(1));
    assert_eq!(w.state(second).0, JobState::Pending);
    let bytes = postcard::to_stdvec(w.core.state()).unwrap();
    w.core.st = postcard::from_bytes(&bytes).unwrap();
    w.restart();
    assert_eq!(w.job(job).spec.res.hardware_profile(), Some("large"));
    w.done(job);
    assert_eq!(w.state(second).0, JobState::Running);
    cfg.partitions[0].exclusive = false;
    assert_eq!(
        World::with(cfg.clone()).refuse(selected("large")),
        ErrorCode::Invalid
    );
    cfg.partitions[0].exclusive = true;
    cfg.partitions[0].allow_gids = vec![OTHER];
    assert_eq!(
        World::with(cfg.clone()).refuse(selected("large")),
        ErrorCode::PartitionAccess
    );
    cfg.partitions[0].allow_gids.clear();
    cfg.partitions[0].sharing.lend = true;
    assert_eq!(
        World::with(cfg).refuse(selected("large")),
        ErrorCode::Invalid
    );
}
