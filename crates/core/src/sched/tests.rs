//! The scheduler is checked three ways: against hand-written cases, against a version of
//! itself without any shortcut, and against an independent book-keeper that recounts every
//! resource at every step.

mod histories;
mod hospitality;
mod variety;

use std::collections::BTreeMap;

use super::pass::PER_JOB;
use super::request::SHAPES_KEPT;
use super::*;
use crate::cluster::{CountConfig, DeviceConfig};
use crate::spec::{Constraint, GresReq, MemReq, Per};

pub(super) const GPU: GresIdx = GresIdx(0);
pub(super) const SHARD: GresIdx = GresIdx(1);

pub(super) fn gres(name: &str) -> Option<GresIdx> {
    match name {
        "gpu" => Some(GPU),
        "shard" => Some(SHARD),
        _ => None,
    }
}

pub(super) fn node_name(name: &str) -> Option<NodeIdx> {
    name.strip_prefix('n')?.parse().ok().map(NodeIdx)
}

pub(super) fn gpu(units: u32) -> DeviceConfig {
    DeviceConfig {
        kind: "gpu".into(),
        model: None,
        file: None,
        units,
        shared_as: (units > 1).then(|| "shard".into()),
    }
}

/// `count` nodes of 16 cores with two threads, 48 GB and the given GPUs.
fn cluster(count: u32, gpus: &[u32], depth: u32) -> Scheduler {
    let node = |i| {
        let mut cfg = NodeConfig::simple(&format!("n{i}"), 16, 2, 49_152);
        cfg.devices = gpus.iter().map(|u| gpu(*u)).collect();
        cfg
    };
    cluster_of((0..count).map(node).collect(), depth)
}

/// These nodes, which are called `n0`, `n1` and so on.
fn cluster_of(configs: Vec<NodeConfig>, depth: u32) -> Scheduler {
    let count = configs.len() as u32;
    let names = configs.iter().map(|c| c.name.clone()).collect();
    let nodes: Vec<NodeInput> = configs
        .into_iter()
        .map(|cfg| NodeInput {
            cfg: Some(Arc::new(cfg)),
            caches: vec![(0..8).collect(), (8..16).collect()],
            usable: true,
        })
        .collect();
    let part = PartitionConfig::simple("main", names);
    let idx = (0..count).map(NodeIdx).collect();
    Scheduler::new(
        &nodes,
        &[Some((part, idx))],
        SelectBy::Core,
        true,
        depth,
        &gres,
        Time(0),
    )
}

fn cpus(cpus: u32, mem_gb: u64) -> Resources {
    Resources {
        ntasks: Some(1),
        cpus_per_task: Some(cpus),
        mem: Some(MemReq::PerNode(mem_gb * 1024)),
        ..Resources::default()
    }
}

fn with_gres(mut res: Resources, kind: &str, count: u32) -> Resources {
    res.gres.push(GresReq {
        kind: kind.into(),
        model: None,
        count,
        per: Per::Node,
    });
    res
}

fn submit(s: &mut Scheduler, id: u32, res: &Resources, limit: i64) {
    s.enqueue(
        JobId(id),
        1,
        &[PartIdx(0)],
        res,
        Span(limit),
        false,
        None,
        &gres,
        &node_name,
    );
}

fn run(s: &mut Scheduler, now: i64) -> Vec<Start> {
    let (mut starts, mut waiting) = (Vec::new(), Vec::new());
    s.run(Time(now), usize::MAX, &mut starts, &mut waiting);
    starts
}

fn ids(starts: &[Start]) -> Vec<u32> {
    starts.iter().map(|s| s.job.0).collect()
}

fn finish(s: &mut Scheduler, id: u32, now: i64) {
    let nodes: Vec<NodeIdx> = s.held[&JobId(id)].nodes.iter().map(|n| n.0).collect();
    for n in nodes {
        s.free_node(JobId(id), n, Time(now));
    }
}

#[test]
fn a_job_that_fits_starts_even_if_another_waits_ahead_of_it() {
    let mut s = cluster(1, &[], 100);
    submit(&mut s, 1, &cpus(20, 4), 1000);
    submit(&mut s, 2, &cpus(32, 4), 500);
    submit(&mut s, 3, &cpus(2, 1), 900);
    assert_eq!(ids(&run(&mut s, 0)), [1, 3], "3 ends before 2 can start");
    assert_eq!(s.planned(), [(JobId(2), Time(1000))]);
}

#[test]
fn a_constraint_chooses_among_the_nodes() {
    let features = [&["amd"][..], &["amd", "ib"], &["intel", "ib"]];
    let nodes: Vec<NodeInput> = (0..3)
        .map(|i| {
            let mut cfg = NodeConfig::simple(&format!("n{i}"), 16, 2, 49_152);
            cfg.features = features[i].iter().map(|f| (*f).to_owned()).collect();
            NodeInput {
                cfg: Some(Arc::new(cfg)),
                caches: Vec::new(),
                usable: true,
            }
        })
        .collect();
    let part = PartitionConfig::simple("main", (0..3).map(|i| format!("n{i}")).collect());
    let parts = [Some((part, (0..3).map(NodeIdx).collect()))];
    let mut s = Scheduler::new(&nodes, &parts, SelectBy::Core, true, 9, &gres, Time(0));
    let has = |f: &str| Constraint::Has(f.into());
    let with = |constraint| Resources {
        constraint: Some(constraint),
        ..cpus(20, 1)
    };
    submit(&mut s, 1, &with(has("intel")), 100);
    submit(&mut s, 2, &with(has("ib")), 100);
    submit(&mut s, 3, &with(Constraint::Not(Box::new(has("ib")))), 100);
    submit(
        &mut s,
        4,
        &with(Constraint::All(vec![has("amd"), has("ib")])),
        100,
    );
    let starts = run(&mut s, 0);
    let on: Vec<(u32, u32)> = starts
        .iter()
        .map(|s| (s.job.0, s.alloc.nodes[0].node.0))
        .collect();
    assert_eq!(on, [(1, 2), (2, 1), (3, 0)]);
    assert_eq!(
        s.planned(),
        [(JobId(4), Time(100))],
        "though nobody else waits for n0"
    );

    let check = |res: &Resources| s.check(PartIdx(0), res, Span(1), false, &gres, &node_name);
    assert!(matches!(
        check(&with(has("arm"))),
        Err(Impossible::Feature(_))
    ));
    let both = Constraint::All(vec![has("amd"), has("intel")]);
    assert!(matches!(check(&with(both)), Err(Impossible::Feature(_))));
    for (list, excluded) in [("n0", None), ("n2", Some("n2"))] {
        let res = Resources {
            nodelist: vec![list.into()],
            exclude: excluded.into_iter().map(str::to_owned).collect(),
            ..with(has("ib"))
        };
        assert!(matches!(check(&res), Err(Impossible::Nodes(_))), "{list}");
    }
}

/// The case Slurm's node-level plans cannot see: C outlives B's planned start, but B leaves
/// room for it.
#[test]
fn a_job_may_use_what_the_blocked_job_will_leave_over() {
    let mut s = cluster(1, &[], 100);
    submit(&mut s, 1, &cpus(8, 4), 5000);
    submit(&mut s, 2, &cpus(28, 4), 9000);
    submit(&mut s, 3, &cpus(4, 4), 6000);
    assert_eq!(ids(&run(&mut s, 0)), [1, 3]);
    assert_eq!(s.planned(), [(JobId(2), Time(5000))]);
}

#[test]
fn a_job_that_would_delay_the_blocked_job_waits() {
    let mut s = cluster(1, &[], 100);
    submit(&mut s, 1, &cpus(8, 4), 5000);
    submit(&mut s, 2, &cpus(30, 4), 9000);
    submit(&mut s, 3, &cpus(4, 4), 6000);
    submit(&mut s, 4, &cpus(4, 4), 5000);
    assert_eq!(ids(&run(&mut s, 0)), [1, 4]);
}

#[test]
fn an_overdue_job_keeps_its_cores_in_a_continued_pass() {
    let mut s = cluster(1, &[], 100);
    submit(&mut s, 1, &cpus(32, 4), 1000);
    assert_eq!(ids(&run(&mut s, 0)), [1]);
    submit(&mut s, 2, &cpus(2, 1), 100);
    assert_eq!(run(&mut s, 1500), [], "job 1 has not ended yet");
    finish(&mut s, 1, 1600);
    assert_eq!(ids(&run(&mut s, 1600)), [2]);
}

#[test]
fn whole_gpus_and_shards_exclude_each_other() {
    let mut s = cluster(1, &[96, 96], 100);
    let one = cpus(2, 1);
    submit(&mut s, 1, &with_gres(one.clone(), "shard", 40), 1000);
    submit(&mut s, 2, &with_gres(one.clone(), "shard", 40), 1000);
    submit(&mut s, 3, &with_gres(one.clone(), "gpu", 1), 1000);
    submit(&mut s, 4, &with_gres(one.clone(), "shard", 17), 1000);
    submit(&mut s, 5, &with_gres(one, "shard", 16), 1000);
    let starts = run(&mut s, 0);
    assert_eq!(ids(&starts), [1, 2, 3, 5], "17 shards fit on neither GPU");
    let device = |i: usize| starts[i].alloc.nodes[0].devices[0].device;
    assert_eq!(
        [device(0), device(1), device(2), device(3)],
        [0, 0, 1, 0],
        "shards pack onto one GPU and leave the other whole"
    );
}

#[test]
fn a_node_whose_free_gpus_are_slowed_down_comes_last() {
    let one = cpus(2, 1);
    let requests = [
        // What is asked, which GPUs of the first of two nodes are slow, and which node it gets.
        (with_gres(one.clone(), "gpu", 1), [true, true], 1),
        (with_gres(one.clone(), "gpu", 1), [true, false], 0),
        (with_gres(one.clone(), "gpu", 2), [true, false], 1),
        (with_gres(one.clone(), "shard", 9), [true, true], 1),
        (with_gres(one.clone(), "shard", 9), [false, true], 0),
        (one, [true, true], 0),
    ];
    for (i, (res, slowed, node)) in requests.into_iter().enumerate() {
        let mut s = cluster(2, &[96, 96], 100);
        s.set_slowed(NodeIdx(0), slowed.to_vec());
        submit(&mut s, 1, &res, 100);
        let starts = run(&mut s, 0);
        assert_eq!(starts[0].alloc.nodes[0].node, NodeIdx(node), "case {i}");
    }
}

#[test]
fn impossible_requests_are_rejected_with_the_reason() {
    let s = cluster(2, &[96], 100);
    let check = |res: &Resources| {
        s.check(PartIdx(0), res, Span(1000), false, &gres, &node_name)
            .unwrap_err()
    };
    assert_eq!(
        check(&cpus(64, 1)),
        Impossible::Nodes("64 CPUs per task requested, the largest node has 32".into())
    );
    assert!(matches!(check(&cpus(1, 200)), Impossible::Memory(_)));
    assert!(matches!(
        check(&with_gres(cpus(1, 1), "shard", 97)),
        Impossible::Gres(_)
    ));
    assert!(matches!(
        check(&with_gres(cpus(1, 1), "tpu", 1)),
        Impossible::Gres(_)
    ));
    let both = with_gres(with_gres(cpus(1, 1), "gpu", 1), "shard", 2);
    assert!(matches!(check(&both), Impossible::Gres(_)));
    let three = Resources {
        min_nodes: 3,
        ..cpus(1, 1)
    };
    assert!(matches!(check(&three), Impossible::Nodes(_)));
    let elsewhere = Resources {
        nodelist: vec!["n7".into()],
        ..cpus(1, 1)
    };
    assert_eq!(check(&elsewhere), Impossible::NodeName("n7".into()));
}

#[test]
fn tasks_spread_evenly_over_the_requested_nodes() {
    let mut s = cluster(3, &[], 100);
    let res = Resources {
        min_nodes: 2,
        max_nodes: Some(2),
        ntasks: Some(5),
        mem: Some(MemReq::PerCpu(100)),
        ..Resources::default()
    };
    submit(&mut s, 1, &res, 1000);
    let starts = run(&mut s, 0);
    let nodes = &starts[0].alloc.nodes;
    let shape: Vec<_> = nodes
        .iter()
        .map(|n| (n.node.0, n.tasks, n.cpus, n.mem_mb))
        .collect();
    assert_eq!(shape, [(0, 3, 4, 400), (1, 2, 2, 200)]);
}

/// The lightest node cannot take half of the job, so it is as if it was not there.
#[test]
fn a_node_with_too_little_room_does_not_bring_heavy_ones_in() {
    let node = |(i, (cores, weight)): (usize, &(u16, u32))| NodeConfig {
        weight: *weight,
        ..NodeConfig::simple(&format!("n{i}"), *cores, 1, 1000)
    };
    let nodes = [(2, 1), (4, 9), (4, 2), (4, 2)];
    let two = Resources {
        min_nodes: 2,
        max_nodes: Some(2),
        ntasks: Some(8),
        ntasks_per_node: Some(4),
        ..cpus(1, 0)
    };
    // Whether it is passed over at once, or looked at first.
    for plain in [false, true] {
        let mut s = cluster_of(nodes.iter().enumerate().map(node).collect(), 100);
        s.set_plain(plain);
        submit(&mut s, 1, &two, 1000);
        let starts = run(&mut s, 0);
        let on: Vec<u32> = starts[0].alloc.nodes.iter().map(|n| n.node.0).collect();
        assert_eq!(on, [2, 3]);
    }
}

#[test]
fn a_multi_node_job_is_planned_when_enough_nodes_overlap() {
    let mut s = cluster(3, &[], 100);
    let on = |n: u32, c: u32| Resources {
        nodelist: vec![format!("n{n}")],
        ..cpus(c, 1)
    };
    submit(&mut s, 1, &on(0, 32), 1000);
    submit(&mut s, 2, &on(1, 32), 3000);
    submit(&mut s, 3, &on(2, 32), 2000);
    let two = Resources {
        min_nodes: 2,
        max_nodes: Some(2),
        ..cpus(20, 1)
    };
    submit(&mut s, 4, &two, 500);
    assert_eq!(ids(&run(&mut s, 0)), [1, 2, 3]);
    assert_eq!(s.planned(), [(JobId(4), Time(2000))]);
    finish(&mut s, 1, 100);
    finish(&mut s, 2, 200);
    let starts = run(&mut s, 200);
    assert_eq!(ids(&starts), [4]);
    assert_eq!(starts[0].alloc.nodes.len(), 2);
}

#[test]
fn a_wide_job_is_planned_behind_the_ends_of_very_many() {
    let node = |i| NodeConfig::simple(&format!("n{i}"), 256, 1, 49_152);
    let mut s = cluster_of(vec![node(0), node(1)], 100);
    for i in 0..512 {
        submit(&mut s, i + 1, &cpus(1, 0), 1000 + 10 * i64::from(i));
    }
    let all = Resources {
        min_nodes: 2,
        max_nodes: Some(2),
        ntasks: Some(512),
        ..cpus(1, 0)
    };
    submit(&mut s, 1000, &all, 100);
    assert_eq!(run(&mut s, 0).len(), 512);
    assert_eq!(s.planned(), [(JobId(1000), Time(1000 + 10 * 511))]);
}

/// The tasks of an array name a node that is away. One search says that there is no time for any.
#[test]
fn one_search_is_enough_for_jobs_of_a_kind() {
    let spent = |jobs: u32| {
        let mut s = cluster(4, &[], 100);
        s.set_usable(NodeIdx(3), false);
        let all = Resources {
            nodelist: (0..4).map(|i| format!("n{i}")).collect(),
            ..cpus(4, 1)
        };
        for i in 0..jobs {
            submit(&mut s, i + 1, &all, 1000);
        }
        s.refill(1_000_000);
        let (mut starts, mut waiting) = (Vec::new(), Vec::new());
        s.run(Time(0), usize::MAX, &mut starts, &mut waiting);
        assert!(starts.is_empty() && s.planned().is_empty());
        1_000_000 - s.budget.unwrap()
    };
    assert_eq!(spent(101), spent(1) + 100 * PER_JOB);
}

/// Every job has a time limit of its own, as with those who work out how long they need.
#[test]
fn what_only_finished_jobs_asked_for_is_forgotten() {
    let mut s = cluster(1, &[], 100);
    let stays = cpus(20, 1);
    submit(&mut s, 1, &cpus(20, 1), 1_000_000);
    submit(&mut s, 2, &stays, 1000);
    run(&mut s, 0);
    for i in 0..200 {
        submit(&mut s, 3 + i, &cpus(1, 1), 100 + i64::from(i));
        assert_eq!(ids(&run(&mut s, i64::from(i))), [3 + i]);
        finish(&mut s, 3 + i, i64::from(i));
    }
    let kept = s.shapes.len() + s.examples.len();
    assert!(kept <= 2 * SHAPES_KEPT, "{kept}");
    // Whoever still waits is known all the same.
    finish(&mut s, 1, 200);
    assert_eq!(ids(&run(&mut s, 200)), [2]);
}

#[test]
fn an_estimate_knows_what_has_just_become_free() {
    let mut s = cluster(2, &[], 100);
    let on = |n: u32| Resources {
        nodelist: vec![format!("n{n}")],
        ..cpus(32, 1)
    };
    submit(&mut s, 1, &on(0), 500);
    submit(&mut s, 2, &on(1), 1000);
    assert_eq!(ids(&run(&mut s, 0)), [1, 2]);
    let when = |s: &mut Scheduler, now| {
        let res = cpus(4, 1);
        let now = Time(now);
        let found = s.estimate(
            (PartIdx(0), 0),
            &res,
            Span(50),
            false,
            &gres,
            &node_name,
            now,
        );
        found.unwrap().0
    };
    assert_eq!(when(&mut s, 50), Time(500));
    finish(&mut s, 2, 100);
    assert_eq!(when(&mut s, 100), Time(100));
}

#[test]
fn gpus_without_device_files_are_counted() {
    let mut node = NodeConfig::simple("n0", 16, 2, 49_152);
    node.counts = vec![CountConfig {
        kind: "gpu".into(),
        model: None,
        count: 4,
    }];
    let mut s = cluster_of(vec![node], 100);
    for id in 1..4 {
        submit(&mut s, id, &with_gres(cpus(2, 1), "gpu", 2), 1000);
    }
    assert_eq!(ids(&run(&mut s, 0)), [1, 2]);
    assert_eq!(s.planned(), [(JobId(3), Time(1000))]);
}

#[test]
fn array_throttle_limits_running_tasks() {
    let mut s = cluster(1, &[], 100);
    for i in 0..5 {
        s.enqueue(
            JobId(10 + i),
            1,
            &[PartIdx(0)],
            &cpus(2, 1),
            Span(1000),
            false,
            Some((JobId(10), 2)),
            &gres,
            &node_name,
        );
    }
    assert_eq!(ids(&run(&mut s, 0)), [10, 11]);
    finish(&mut s, 10, 100);
    assert_eq!(ids(&run(&mut s, 100)), [12]);
}

#[test]
fn reasons_name_the_first_blocked_job() {
    let mut s = cluster(1, &[], 100);
    for id in 1..=3 {
        submit(&mut s, id, &cpus(32, 1), 1000);
    }
    let (mut starts, mut waiting) = (Vec::new(), Vec::new());
    s.run(Time(0), usize::MAX, &mut starts, &mut waiting);
    let reasons: Vec<_> = waiting.iter().map(|w| (w.job.0, w.reason)).collect();
    assert_eq!(reasons, [(2, Reason::Resources), (3, Reason::Priority)]);
}

#[test]
fn another_job_is_the_first_when_the_first_is_cancelled() {
    let mut s = cluster(1, &[], 100);
    // Nobody can tell when this ends, so nothing is planned for those who wait.
    submit(&mut s, 1, &cpus(32, 1), Span::UNLIMITED.0);
    submit(&mut s, 2, &cpus(32, 1), 1000);
    submit(&mut s, 3, &cpus(32, 1), 1000);
    assert_eq!(ids(&run(&mut s, 0)), [1]);
    assert_eq!(s.planned(), []);
    s.dequeue(JobId(2));
    let (mut starts, mut waiting) = (Vec::new(), Vec::new());
    s.run(Time(0), usize::MAX, &mut starts, &mut waiting);
    let first = Waiting {
        job: JobId(3),
        reason: Reason::Resources,
    };
    assert_eq!((starts, waiting), (vec![], vec![first]));
}

#[test]
fn nodes_out_of_service_are_not_waited_for_like_busy_ones() {
    let node = |i: u32| NodeConfig::simple(&format!("n{i}"), if i == 0 { 16 } else { 4 }, 1, 8192);
    let mut s = cluster_of((0..4).map(node).collect(), 100);
    let on = |nodes, tasks| Resources {
        min_nodes: nodes,
        max_nodes: Some(nodes),
        ntasks: Some(tasks),
        mem: Some(MemReq::PerNode(1024)),
        ..Resources::default()
    };
    s.set_usable(NodeIdx(0), false);
    // Three of the nodes that are left could run it, but it may only have two.
    submit(&mut s, 1, &on(2, 12), 1000);
    submit(&mut s, 2, &on(4, 4), 1000);
    submit(&mut s, 3, &on(2, 8), 1000);
    submit(&mut s, 4, &on(3, 3), 1000);
    submit(&mut s, 5, &on(1, 4), 5000);
    let named = Resources {
        nodelist: vec!["n0".into()],
        ..on(1, 1)
    };
    submit(&mut s, 6, &named, 1000);
    let (mut starts, mut waiting) = (Vec::new(), Vec::new());
    s.run(Time(0), usize::MAX, &mut starts, &mut waiting);
    assert_eq!(ids(&starts), [3]);
    let mut reasons = |s: &mut Scheduler| {
        let mut waiting = std::mem::take(&mut waiting);
        s.run(Time(0), usize::MAX, &mut starts, &mut waiting);
        let told = waiting.iter().map(|w| (w.job.0, w.reason));
        told.collect::<BTreeMap<_, _>>()
    };
    let away = Reason::ReqNodeNotAvail;
    let told = [
        (1, away),
        (2, away),
        (4, Reason::Resources),
        (5, Reason::Priority),
        (6, away),
    ];
    assert_eq!(reasons(&mut s), told.into());
    // The next one takes its turn when the first is cancelled.
    s.dequeue(JobId(4));
    assert_eq!(reasons(&mut s), [].into(), "it starts");
    submit(&mut s, 7, &on(3, 3), 1000);
    assert_eq!(reasons(&mut s), [(7, Reason::Resources)].into());
    // Now they are waited for like any other.
    s.set_usable(NodeIdx(0), true);
    let told = [
        (1, Reason::Resources),
        (2, Reason::Priority),
        (7, Reason::Priority),
    ];
    assert_eq!(reasons(&mut s), told.into());
    s.set_usable(NodeIdx(3), false);
    assert_eq!(reasons(&mut s)[&2], away);
}

#[test]
fn a_new_job_at_the_end_continues_the_pass() {
    let mut s = cluster(1, &[], 1);
    submit(&mut s, 1, &cpus(32, 1), 1000);
    run(&mut s, 0);
    for id in 2..100 {
        submit(&mut s, id, &cpus(32, 1), 1000);
        assert_eq!(run(&mut s, 1), []);
    }
    let stats = s.stats();
    assert_eq!(stats.full_passes, 1);
    assert_eq!(stats.examined, 99, "each job was looked at once");
}

#[test]
fn memory_limits_of_a_partition() {
    let with_limit = |max_mem| {
        let mut s = cluster(1, &[], 100);
        s.parts[0].as_mut().unwrap().cfg.max_mem = Some(max_mem);
        s
    };
    let got = |s: &mut Scheduler, res: &Resources| {
        submit(s, 1, res, 1000);
        let starts = run(s, 0);
        let node = &starts.first()?.alloc.nodes[0];
        Some((node.cpus, node.mem_mb))
    };
    let per_cpu = |cpus, mem| Resources {
        ntasks: Some(1),
        cpus_per_task: Some(cpus),
        mem: Some(MemReq::PerCpu(mem)),
        ..Resources::default()
    };
    // More memory for each CPU than allowed means more CPUs.
    let mut s = with_limit(MemReq::PerCpu(1000));
    assert_eq!(got(&mut s, &per_cpu(2, 3000)), Some((6, 6000)));
    let mut s = with_limit(MemReq::PerCpu(1024));
    assert_eq!(got(&mut s, &cpus(2, 8)), Some((8, 8192)));
    let mut s = with_limit(MemReq::PerCpu(1024));
    assert_eq!(got(&mut s, &cpus(16, 8)), Some((16, 8192)));

    let limit = MemReq::PerNode(4096);
    assert_eq!(got(&mut with_limit(limit), &cpus(2, 4)), Some((2, 4096)));
    let whole = Resources {
        mem: Some(MemReq::WholeNode),
        ..cpus(2, 1)
    };
    assert_eq!(got(&mut with_limit(limit), &whole), Some((2, 4096)));
    let ask = |res: &Resources| {
        let s = with_limit(limit);
        s.check(PartIdx(0), res, Span(1000), false, &gres, &node_name)
    };
    assert_eq!(ask(&cpus(2, 5)), Ok(Some(Reason::MaxMemPerLimit)));
    assert!(matches!(ask(&per_cpu(8, 1000)), Err(Impossible::Memory(_))));
}

/// Two partitions of one node each.
fn two_partitions() -> Scheduler {
    let nodes: Vec<NodeInput> = (0..2)
        .map(|i| NodeInput {
            cfg: Some(Arc::new(NodeConfig::simple(
                &format!("n{i}"),
                16,
                2,
                49_152,
            ))),
            caches: vec![(0..8).collect(), (8..16).collect()],
            usable: true,
        })
        .collect();
    let part = |i: u32| {
        let cfg = PartitionConfig::simple(&format!("p{i}"), vec![format!("n{i}")]);
        Some((cfg, vec![NodeIdx(i)]))
    };
    let parts = [part(0), part(1)];
    Scheduler::new(&nodes, &parts, SelectBy::Core, true, 100, &gres, Time(0))
}

/// A job that lists two partitions may have to wait in one and start in the other. What was
/// planned for it in the first must not stay reserved.
#[test]
fn a_job_that_starts_in_another_partition_gives_its_planned_place_back() {
    let mut s = two_partitions();
    let submit = |s: &mut Scheduler, id, parts: &[PartIdx], wish, limit| {
        s.enqueue(
            JobId(id),
            1,
            parts,
            &cpus(wish, 1),
            Span(limit),
            false,
            None,
            &gres,
            &node_name,
        );
    };
    submit(&mut s, 1, &[PartIdx(0)], 2, 1000);
    submit(&mut s, 2, &[PartIdx(0), PartIdx(1)], 32, 1000);
    submit(&mut s, 3, &[PartIdx(0)], 2, 5000);
    let mut starts = run(&mut s, 0);
    while s.is_stale() {
        starts.extend(run(&mut s, 0));
    }
    assert_eq!(ids(&starts), [1, 2, 3], "3 fits beside 1 once 2 is gone");
    assert_eq!(s.planned(), []);
}
