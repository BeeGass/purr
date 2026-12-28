//! Emulated managed pools, owner consent and the measured second placement.

use super::*;
use crate::gpu_mode::{Backend, Consent, Mps, Pool, Rule, Workload};
use crate::msg::{GpuReport, GpuState};

fn mps() -> Mps {
    Mps {
        uid: USER,
        percent: 50,
        memory_mb: 4096,
        max_busy: 40,
        broker: "/run/gpu/broker".into(),
        pipes: "/run/gpu/pipes".into(),
    }
}

fn configured() -> ClusterConfig {
    let mut cfg = config(4);
    cfg.gres_types = vec!["gpu".into(), "mps".into()];
    cfg.params.node.constrain_devices = true;
    cfg.partitions.clear();
    for (i, part) in ["mig", "mps", "main", "main"].into_iter().enumerate() {
        let device = DeviceConfig {
            kind: "gpu".into(),
            model: None,
            file: Some("/dev/nvidia0".into()),
            units: if i == 1 { 100 } else { 1 },
            shared_as: (i == 1).then(|| "mps".into()),
        };
        cfg.nodes[i].devices = vec![device];
        if i == 3 {
            continue;
        }
        let mut p = PartitionConfig::simple(part, vec![format!("n{i}")]);
        p.default = part == "main";
        if i == 2 {
            p.nodes.push("n3".into());
            p.gpu_mode = Rule::Whole;
        } else {
            let pool = Pool {
                nodes: p.nodes.iter().cloned().collect(),
                class: Workload::Eval,
                backend: if i == 0 {
                    Backend::Mig
                } else {
                    Backend::Mps(mps())
                },
            };
            p.gpu_mode = Rule::Packed(Box::new(pool.clone()));
            cfg.params.node.gpu_pools.insert(part.into(), pool);
        }
        cfg.partitions.push(p);
    }
    cfg
}

fn ready() -> World {
    let mut w = World::with(configured());
    w.hardware.enforcement.devices = true;
    w.hardware.gpus = vec![FoundGpu {
        file: "/dev/nvidia0".into(),
        ..FoundGpu::default()
    }];
    for i in 0..4 {
        w.hello(i, &[], vec![]);
    }
    w.said();
    w
}

fn gpu() -> JobSpec {
    let mut job = batch(1);
    job.res.gres = vec![GresReq {
        kind: "gpu".into(),
        count: 1,
        model: None,
        per: Per::Node,
    }];
    job
}

fn opt(pool: &str) -> JobSpec {
    let mut job = gpu();
    job.res.set_extras(|e| {
        e.gpu_sharing = Some(Consent {
            class: Workload::Eval,
            uid: OTHER,
        });
    });
    if !pool.is_empty() {
        job.partitions = vec![pool.into()];
    }
    job
}

fn sample(w: &mut World, busy: u8, free: u64, slowed: bool) {
    w.input(Input::Node {
        conn: ConnId(101),
        node: NodeIdx(1),
        msg: NodeMsg::Gpus(Box::new(GpuReport {
            devices: vec![Some(GpuState {
                mem_mb: 8192,
                used_mb: 8192 - free,
                owners: busy,
                slowed,
                ..GpuState::default()
            })],
            runs: vec![],
        })),
    });
}

#[test]
fn a_managed_consent_cannot_apply_to_a_service_group_or_hardware_profile() {
    let mut w = ready();
    let mut slot = opt("mig");
    let plan = crate::service::Plan {
        replicas: 1,
        capacity: 1,
        spares: 0,
        elastic: false,
    };
    slot.res.max_nodes = Some(1);
    slot.array = Some(plan.slots());
    slot.service = Some(plan);
    slot.requeue = Some(true);
    let mut hardware = opt("mps");
    hardware
        .res
        .set_extras(|e| e.hardware_profile = Some("large".into()));
    for job in [slot, hardware] {
        assert!(!crate::gpu_mode::compatible(&job));
        assert!(matches!(
            w.ask(USER, Request::Submit(Box::new(job))),
            Reply::Refused(_)
        ));
    }
    assert!(matches!(
        w.ask(USER, Request::Group(vec![opt("mig"), opt("mps")])),
        Reply::Refused(_)
    ));
    assert_eq!(w.core.state().next_job, 1);
}

#[test]
fn eligible_pools_are_chosen_across_backends_and_unconsented_requests_fail() {
    let mut w = ready();
    for pool in ["mps", "mig"] {
        let mut bare = gpu();
        bare.partitions = vec![pool.into()];
        assert_eq!(w.refuse(bare), ErrorCode::AccessDenied);
        let mut distributed = opt(pool);
        distributed.res.min_nodes = 2;
        assert_eq!(w.refuse(distributed), ErrorCode::Gres);
    }
    let wrong = w.ask(OTHER, Request::Submit(Box::new(opt("mps"))));
    assert_eq!(failed(&wrong), Some(ErrorCode::AccessDenied));
    assert_eq!(w.refuse(opt("main")), ErrorCode::AccessDenied);
    let mut tiny = opt("mig");
    tiny.res.gres[0].count = 0;
    w.refuse(tiny);
    let mut crossing = opt("mig");
    crossing.hold = true;
    let held = w.submit(crossing);
    let update = Request::Update {
        jobs: JobSel::job(held),
        changes: vec![JobChange::Partitions(vec!["main".into()])],
    };
    assert!(failed(&w.ask(USER, update)).is_some());
    let mig = w.submit(opt("mig"));
    let auto = w.submit(opt(""));
    let alloc = |id| &w.job(id).alloc.as_ref().unwrap().nodes[0];
    assert_eq!(
        (alloc(mig).node, alloc(mig).devices[0].units),
        (NodeIdx(0), 1)
    );
    assert_eq!(
        (alloc(auto).node, alloc(auto).devices[0].units),
        (NodeIdx(1), 50)
    );
    assert_eq!(w.job(auto).spec.res.gpu_consent().unwrap().uid, USER);
}

#[test]
fn fitting_a_second_managed_owner_needs_measured_headroom_and_remaining_units() {
    let mut w = ready();
    let first = w.submit(opt("mps"));
    assert_eq!(w.state(first).0, JobState::Running);
    let waits = w.submit(opt("mps"));
    assert_eq!(w.state(waits).0, JobState::Pending);
    for (busy, free, slow) in [(41, 8192, false), (40, 4095, false), (0, 8192, true)] {
        sample(&mut w, busy, free, slow);
        assert_eq!(w.state(waits).0, JobState::Pending);
    }
    sample(&mut w, 40, 4096, false);
    assert_eq!(w.state(waits).0, JobState::Running);
    let third = w.submit(opt("mps"));
    sample(&mut w, 0, 8192, false);
    assert_eq!(w.state(third).0, JobState::Pending);
    w.report(1, first, NodeEnd::Ended, 0, 0);
    sample(&mut w, 0, 8192, false);
    assert_eq!(w.state(third).0, JobState::Running);
}

#[test]
fn stale_reports_and_missing_fences_do_not_authorize_packing() {
    let mut unfenced = World::with(configured());
    let id = unfenced.submit(opt("mig"));
    assert_eq!(unfenced.state(id).0, JobState::Pending);
    let mut w = ready();
    w.submit(opt("mps"));
    sample(&mut w, 0, 8192, false);
    w.wait(6);
    let pending = w.submit(opt("mps"));
    assert_eq!(w.state(pending).0, JobState::Pending);
    sample(&mut w, 0, 8192, false);
    assert_eq!(w.state(pending).0, JobState::Running);
}

#[test]
fn training_takes_complete_nodes_while_unconfigured_sites_keep_legacy_placement() {
    for guarded in [false, true] {
        let mut cfg = configured();
        if !guarded {
            cfg.params.node.gpu_pools.clear();
            for p in &mut cfg.partitions {
                p.gpu_mode = Rule::Legacy;
            }
        }
        let mut w = World::with(cfg);
        let mut distributed = gpu();
        distributed.res.min_nodes = 2;
        distributed.res.max_nodes = Some(2);
        distributed.res.ntasks = Some(2);
        let id = w.submit(distributed);
        let j = w.job(id);
        let a = j.alloc.as_ref().unwrap();
        assert_eq!(j.spec.res.exclusive, guarded);
        assert_eq!(a.nodes.len(), 2);
        assert_eq!(a.cpus(), if guarded { 64 } else { 4 });
        let cpu = w.submit(batch(1));
        assert_eq!(
            w.state(cpu).0,
            if guarded {
                JobState::Pending
            } else {
                JobState::Running
            }
        );
    }
}
