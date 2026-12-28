//! A new configuration, hardware that is not what it was, and a controller that starts
//! again.

use super::*;
use crate::bits::BitSet;

#[test]
fn a_restarted_controller_carries_on() {
    let mut w = World::new();
    let running = w.submit(batch(32));
    let waiting = w.submit(batch(4));
    w.ask_on(9, USER, Request::Submit(Box::new(srun(4))));
    let run = w.job(running).run();

    let state = w.core.state().clone();
    let mut w = World {
        core: Core::new(config(1), state.clone(), Time(w.now)),
        now: w.now,
        effects: Vec::new(),
        log: Vec::new(),
        initial: state,
        hardware: hardware(),
    };
    w.flush();
    w.hello(0, &[run], Vec::new());
    w.said();
    assert_eq!(w.state(running).0, JobState::Running);
    // The client of job 3 comes back, so the job is not given up.
    let news = w.ask_on(20, USER, Request::Reattach(JobId(3)));
    assert_eq!(news, Reply::Event(JobEvent::Waiting(Reason::Priority)));
    w.wait(100);
    assert_eq!(w.state(JobId(3)).0, JobState::Pending);
    w.done(running);
    assert_eq!(w.state(waiting).0, JobState::Running);
    assert_eq!(w.state(JobId(3)).0, JobState::Running);
}

#[test]
fn a_new_configuration_applies_to_waiting_jobs() {
    let mut w = World::new();
    w.submit(batch(32));
    let id = w.submit(batch(32));
    let mut cfg = config(2);
    // The order of nodes in the file does not matter.
    cfg.nodes.reverse();
    w.input(Input::Configured(Box::new(cfg)));
    assert_eq!(w.state(id).0, JobState::Pending);
    w.hello(1, &[], Vec::new());
    assert_eq!(w.state(id).0, JobState::Running);
    let alloc = w.job(id).alloc.as_ref().unwrap();
    let node = alloc.nodes[0].node;
    assert_eq!(w.core.state().node_names[node.idx()], "n1");
}

fn with_mem(mem_mb: u64) -> JobSpec {
    let mut spec = batch(2);
    spec.res.mem = Some(MemReq::PerNode(mem_mb));
    spec
}

#[test]
fn a_node_that_shrank_gets_no_new_jobs_until_the_running_ones_fit() {
    for restart in [false, true] {
        let mut w = World::new();
        let (big, small) = (w.submit(with_mem(24_000)), w.submit(with_mem(12_000)));
        let mut cfg = config(1);
        cfg.nodes[0].mem_mb = 32_000;
        let mut w = w.reconfigure(cfg, restart);
        assert_eq!(w.admin(), NodeAdmin::Drain, "36 GB of 32 are in use");
        let (too_much, fits) = (w.submit(with_mem(21_000)), w.submit(with_mem(1000)));
        assert_eq!(w.state(fits).0, JobState::Pending);
        w.done(big);
        assert_eq!(w.admin(), NodeAdmin::Up);
        assert_eq!(w.state(fits).0, JobState::Running);
        assert_eq!(w.state(too_much).0, JobState::Pending);
        w.done(small);
        assert_eq!(w.state(too_much).0, JobState::Running);
    }
}

#[test]
fn a_node_with_fewer_licences_than_its_jobs_hold_gets_no_new_jobs() {
    let with_licences = |count| {
        let mut cfg = config(1);
        cfg.gres_types = vec!["lic".into()];
        cfg.nodes[0].counts = vec![CountConfig {
            kind: "lic".into(),
            model: None,
            count,
        }];
        cfg
    };
    let mut w = World::with(with_licences(4));
    let mut spec = batch(2);
    spec.res.gres = vec![GresReq {
        kind: "lic".into(),
        model: None,
        count: 3,
        per: Per::Node,
    }];
    let first = w.submit(spec);
    let mut w = w.reconfigure(with_licences(2), false);
    let second = w.submit(batch(2));
    assert_eq!(w.state(second).0, JobState::Pending);
    w.done(first);
    assert_eq!(w.state(second).0, JobState::Running);
}

#[test]
fn devices_that_change_places_are_not_given_out_twice() {
    let with_gpus = |models: &[&str]| {
        let mut cfg = config(1);
        cfg.gres_types = vec!["gpu".into()];
        let device = |m: &&str| DeviceConfig {
            kind: "gpu".into(),
            model: Some((*m).into()),
            file: None,
            units: 1,
            shared_as: None,
        };
        cfg.nodes[0].devices = models.iter().map(device).collect();
        cfg
    };
    let wants = |model: &str| {
        let mut spec = batch(2);
        spec.res.gres = vec![GresReq {
            kind: "gpu".into(),
            model: Some(model.into()),
            count: 1,
            per: Per::Node,
        }];
        spec
    };
    for restart in [false, true] {
        let mut w = World::with(with_gpus(&["a", "b"]));
        let first = w.submit(wants("b"));
        assert_eq!(w.state(first).0, JobState::Running);
        // The other device is taken out of the machine.
        let mut w = w.reconfigure(with_gpus(&["b"]), restart);
        let second = w.submit(wants("b"));
        assert_eq!(w.state(second).0, JobState::Pending);
        w.done(first);
        assert_eq!(w.state(second).0, JobState::Running);
        let alloc = w.job(second).alloc.as_ref().unwrap();
        assert_eq!(alloc.nodes[0].devices[0].device, 0);
    }
}

#[test]
fn memory_defaults_come_from_the_partition_or_else_the_cluster() {
    let mem = |cluster, partition| {
        let mut cfg = config(1);
        cfg.params.def_mem = cluster;
        cfg.partitions[0].def_mem = partition;
        let mut w = World::with(cfg);
        let mut spec = batch(4);
        spec.res.mem = None;
        let id = w.submit(spec);
        w.job(id).alloc.as_ref().unwrap().mem_mb()
    };
    let per_cpu = |m| Some(MemReq::PerCpu(m));
    assert_eq!(mem(None, None), 49_152);
    assert_eq!(mem(per_cpu(100), None), 400);
    assert_eq!(mem(per_cpu(100), per_cpu(200)), 800);
}

#[test]
fn a_node_smaller_than_configured_is_drained() {
    let mut cfg = config(1);
    cfg.nodes[0].mem_mb = 128_000;
    let w = World::with(cfg);
    let status = &w.core.state().nodes[0].status;
    assert_eq!(status.admin, NodeAdmin::Drain);
    let why = "Low RealMemory (reported:64000 < 100.00% of configured:128000)";
    assert_eq!(status.reason.as_ref().unwrap().text, why);
}

#[test]
fn the_state_survives_storage() {
    let mut w = World::new();
    w.submit(batch(8));
    w.submit(array(4, Some(1)));
    let id = w.submit(batch(1));
    w.done(id);
    let bytes = postcard::to_stdvec(w.core.state()).unwrap();
    let back: State = postcard::from_bytes(&bytes).unwrap();
    let live = w.core.state();
    assert!(live.jobs.iter().eq(back.jobs.iter()));
    assert_eq!(live.arrays, back.arrays);
    assert_eq!(live.next_job, back.next_job);
    // Tasks of an array share what was submitted, before and after.
    let shared = |s: &State| {
        let spec = |i| Arc::clone(&s.jobs.get(JobId(i)).unwrap().spec);
        Arc::ptr_eq(&spec(2), &spec(5))
    };
    assert!(shared(live) && shared(&back));
}

#[test]
fn a_node_taken_out_of_the_configuration_does_not_keep_its_jobs_for_ever() {
    for restart in [false, true] {
        let mut w = World::with(config(2));
        let id = w.submit(batch(32));
        assert_eq!(w.job(id).alloc.as_ref().unwrap().nodes[0].node, NodeIdx(0));
        let mut cfg = config(2);
        cfg.nodes.remove(0);
        cfg.partitions[0].nodes.remove(0);
        let mut w = w.reconfigure(cfg, restart);
        if restart {
            w.hello(1, &[], Vec::new());
        } else {
            w.lose(0);
        }
        w.wait(301);
        assert_eq!(w.job(id).attempt, 1, "given up: nothing will report it");
        assert_eq!(w.state(id).0, JobState::Running, "on the node that is left");
    }
}

#[test]
fn a_longer_node_timeout_still_ends_in_the_node_being_given_up() {
    let mut w = World::with(config(2));
    let id = w.submit(batch(32));
    let node = w.job(id).alloc.as_ref().unwrap().nodes[0].node.0;
    w.lose(node);
    let mut cfg = config(2);
    cfg.params.node_timeout = Span::from_secs(600);
    w.input(Input::Configured(Box::new(cfg)));
    w.wait(301);
    assert_eq!(w.job(id).attempt, 0, "the new timeout applies");
    w.wait(300);
    assert_eq!(w.job(id).attempt, 1);
}

#[test]
fn nodes_hear_of_settings_that_have_changed() {
    let mut w = World::with(config(2));
    let told = |w: &mut World| {
        let said = w.said().into_iter();
        let settings = said.filter_map(|e| match e {
            Effect::ToNode(node, CtlMsg::Welcome { params, .. }) => Some((node.0, params)),
            _ => None,
        });
        settings.map(|(n, p)| (n, p.kill_wait)).collect::<Vec<_>>()
    };
    let mut cfg = w.core.config().clone();
    w.input(Input::Configured(Box::new(cfg.clone())));
    assert_eq!(told(&mut w), [], "nothing is new");
    // One that is away hears it when it is back.
    w.lose(1);
    cfg.params.kill_wait = Span::from_secs(7);
    w.input(Input::Configured(Box::new(cfg)));
    assert_eq!(told(&mut w), [(0, Span::from_secs(7))]);
    w.hello(1, &[], Vec::new());
    assert_eq!(told(&mut w), [(1, Span::from_secs(7))]);
}

#[test]
fn a_job_gets_gpus_that_are_close_to_each_other_and_cores_next_to_them() {
    // Four GPUs: the first and the third, and the others, are linked and share a socket.
    let mut cfg = config(1);
    let file = |i: usize| format!("/dev/nvidia{i}");
    cfg.gres_types = vec!["gpu".into()];
    // The configuration names them in another order than the node finds them.
    let device = |i| DeviceConfig {
        kind: "gpu".into(),
        model: None,
        file: Some(file(i)),
        units: 1,
        shared_as: None,
    };
    cfg.nodes[0].devices = [3, 2, 1, 0].map(device).to_vec();
    let gpu = |i: usize| FoundGpu {
        file: file(i),
        cores: (i % 2 * 8..i % 2 * 8 + 8).collect(),
        links: (0..4).map(|o| u8::from(o != i && o % 2 == i % 2)).collect(),
        ..FoundGpu::default()
    };
    let wants = |count| {
        let mut spec = batch(4);
        spec.res.gres = vec![GresReq {
            kind: "gpu".into(),
            model: None,
            count,
            per: Per::Node,
        }];
        spec
    };
    let mut w = World::with(cfg.clone());
    w.hardware.gpus = (0..4).map(gpu).collect();
    w.hello(0, &[], Vec::new());
    // It makes no difference whether the controller hears of it now or finds it in its records.
    for restart in [false, true] {
        let first = w.submit(wants(1));
        let pair = w.submit(wants(2));
        let got = |w: &World, id: JobId| {
            let place = &w.job(id).alloc.as_ref().unwrap().nodes[0];
            let gpus: Vec<u16> = place.devices.iter().map(|d| d.device).collect();
            (gpus, place.cores.iter().collect::<Vec<usize>>())
        };
        assert_eq!(got(&w, first), (vec![0], vec![8, 9]));
        assert_eq!(got(&w, pair), (vec![1, 3], vec![0, 1]));
        for id in [first, pair] {
            w.done(id);
        }
        w = w.reconfigure(cfg.clone(), restart);
    }
}

#[test]
fn a_port_below_the_same_switch_wins_even_if_device_order_is_reversed() {
    use crate::affinity::{Endpoint, Hca, IoTopology, Transport};
    let file = |card: usize| format!("/dev/nvidia{card}");
    let mut cfg = config(1);
    cfg.gres_types = vec!["gpu".into()];
    cfg.nodes[0].devices = [1, 0]
        .map(|card| DeviceConfig {
            kind: "gpu".into(),
            model: None,
            file: Some(file(card)),
            units: 1,
            shared_as: None,
        })
        .to_vec();
    let mut w = World::with(cfg.clone());
    w.hardware.gpus = [0, 1]
        .map(|i| FoundGpu {
            file: file(i),
            cores: BitSet::first(16),
            ..FoundGpu::default()
        })
        .to_vec();
    let location = |path: &[&str], switches: &[&str]| Endpoint {
        root: Some("pci0000:00".into()),
        numa: Some(0),
        path: path.iter().map(|s| (*s).into()).collect(),
        switches: Some(switches.iter().map(|s| (*s).into()).collect()),
    };
    w.hardware.io_topology = Arc::new(IoTopology {
        gpus: [
            (file(0), location(&["root", "x", "a", "gpu0"], &["x"])),
            (
                file(1),
                location(&["root", "x", "b", "y", "c", "gpu1"], &["x", "y"]),
            ),
        ]
        .into(),
        ports: vec![Hca {
            name: "mlx5_9".into(),
            port: 1,
            transport: Transport::InfiniBand,
            endpoint: location(&["root", "x", "e", "nic"], &["x"]),
            cores: [6, 7].into_iter().collect(),
        }],
    });
    w.hello(0, &[], Vec::new());
    for restart in [false, true] {
        let mut spec = batch(4);
        spec.res.gres = vec![GresReq {
            kind: "gpu".into(),
            model: None,
            count: 1,
            per: Per::Node,
        }];
        let id = w.submit(spec);
        let alloc = &w.job(id).alloc.as_ref().unwrap().nodes[0];
        assert_eq!(alloc.devices[0].device, 1);
        assert_eq!(alloc.cores.iter().collect::<Vec<_>>(), [6, 7]);
        w.done(id);
        w = w.reconfigure(cfg.clone(), restart);
    }
}

#[test]
fn active_local_hcas_break_single_and_multi_node_ties_after_hard_constraints() {
    use crate::affinity::{Endpoint, Hca, IoTopology, Transport};
    let mut cfg = config(3);
    cfg.gres_types = vec!["gpu".into()];
    for node in &mut cfg.nodes {
        node.devices = vec![DeviceConfig {
            kind: "gpu".into(),
            model: None,
            file: Some("/dev/gpu".into()),
            units: 1,
            shared_as: None,
        }];
    }
    let make = || {
        let mut w = World::with(cfg.clone());
        for n in 0..3 {
            w.hardware.gpus = vec![FoundGpu {
                file: "/dev/gpu".into(),
                cores: BitSet::first(8),
                ..FoundGpu::default()
            }];
            let location = |numa| Endpoint {
                numa: Some(numa),
                ..Endpoint::default()
            };
            w.hardware.io_topology = Arc::new(IoTopology {
                gpus: [("/dev/gpu".into(), location(0))].into(),
                ports: vec![Hca {
                    name: "ib0".into(),
                    port: 1,
                    transport: Transport::InfiniBand,
                    endpoint: location(u32::from(n == 0)),
                    cores: BitSet::first(8),
                }],
            });
            w.hello(n, &[], Vec::new());
        }
        w
    };
    let placed = |nodes, required: &[&str]| {
        let mut w = make();
        let mut spec = batch(1);
        spec.res.gres = vec![GresReq {
            kind: "gpu".into(),
            model: None,
            count: 1,
            per: Per::Node,
        }];
        spec.res.min_nodes = nodes;
        spec.res.max_nodes = Some(nodes);
        spec.res.ntasks = Some(nodes);
        spec.res.nodelist = required.iter().map(|s| (*s).into()).collect();
        let id = w.submit(spec);
        w.job(id)
            .alloc
            .as_ref()
            .unwrap()
            .nodes
            .iter()
            .map(|n| n.node.0)
            .collect::<Vec<_>>()
    };
    assert_eq!(placed(1, &[]), [1]);
    assert_eq!(placed(2, &[]), [1, 2]);
    assert_eq!(placed(1, &["n0"]), [0]);
}

#[test]
fn a_task_half_on_a_changed_node_still_counts_towards_the_array_limit() {
    let mut w = World::with(config(3));
    let mut spec = array(2, Some(1));
    spec.res.cpus_per_task = Some(32);
    (spec.res.min_nodes, spec.res.max_nodes) = (2, Some(2));
    spec.res.ntasks = Some(2);
    let first = w.submit(spec);
    let second = JobId(first.0 + 1);
    assert_eq!(w.state(first).0, JobState::Running);
    let mut cfg = w.core.config().clone();
    cfg.nodes[1].cores_per_socket /= 2;
    w.input(Input::Configured(Box::new(cfg)));
    assert!(w.core.unsettled.contains_key(&NodeIdx(1)));
    w.report(0, first, NodeEnd::Ended, 0, 0);
    assert_eq!(
        w.state(second).0,
        JobState::Pending,
        "{:?}",
        w.job(first).active
    );
}
