//! Cases that the scheduler once got wrong, found while modelling it in Lean.
//! `proof/README.md` explains each case and what the Lean model says about it.

use std::sync::Arc;

use purr_core::cluster::{
    ClusterConfig, CountConfig, DeviceConfig, NodeConfig, PartitionConfig, SelectBy,
};
use purr_core::ids::{ConnId, GresIdx, JobId, NodeIdx, PartIdx};
use purr_core::machine::{Caller, Core, Input};
use purr_core::msg::{Hardware, JobChange, JobSel, NodeHello, Request};
use purr_core::sched::{NodeInput, Scheduler, Start};
use purr_core::spec::{Cred, GresReq, JobSpec, MemReq, Per, Resources};
use purr_core::state::State;
use purr_core::time::{Span, Time};

const GPU: GresIdx = GresIdx(0);

fn gres(name: &str) -> Option<GresIdx> {
    match name {
        "gpu" => Some(GPU),
        "shard" => Some(GresIdx(1)),
        "mps" => Some(GresIdx(2)),
        "lic" => Some(GresIdx(3)),
        _ => None,
    }
}

fn node_name(name: &str) -> Option<NodeIdx> {
    name.strip_prefix('n')?.parse().ok().map(NodeIdx)
}

fn scheduler(configs: Vec<NodeConfig>) -> Scheduler {
    let names = configs.iter().map(|c| c.name.clone()).collect();
    let idx = (0..configs.len() as u32).map(NodeIdx).collect();
    let nodes: Vec<NodeInput> = configs
        .into_iter()
        .map(|cfg| NodeInput {
            cfg: Some(Arc::new(cfg)),
            caches: Vec::new(),
            usable: true,
        })
        .collect();
    let part = PartitionConfig::simple("main", names);
    Scheduler::new(
        &nodes,
        &[Some((part, idx))],
        SelectBy::Core,
        true,
        100,
        &gres,
        Time(0),
    )
}

/// One task of `cpus` CPUs on one node with `mem_mb` of memory.
fn job(cpus: u32, mem_mb: u64) -> Resources {
    Resources {
        ntasks: Some(1),
        cpus_per_task: Some(cpus),
        mem: Some(MemReq::PerNode(mem_mb)),
        ..Resources::default()
    }
}

fn with_gres(mut res: Resources, kind: &str, model: Option<&str>, count: u32) -> Resources {
    res.gres.push(GresReq {
        kind: kind.into(),
        model: model.map(str::to_owned),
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
        Time(0),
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

/// Nine nodes of which the last has more memory, so that shapes are compared
/// (that needs more than eight candidates).
fn nine_nodes() -> Vec<NodeConfig> {
    (0..9)
        .map(|i| {
            let mem = if i == 8 { 65_536 } else { 16_384 };
            NodeConfig::simple(&format!("n{i}"), 16, 2, mem)
        })
        .collect()
}

/// `--mem=0` (also the default without `DefMemPerCPU`) counts as at least as hard
/// as any `--mem-per-cpu`, although a whole small node is less memory than eight
/// tasks ask for.
#[test]
fn a_whole_node_job_starts_although_a_per_cpu_job_cannot() {
    let decide = |plain: bool| {
        let mut s = scheduler(nine_nodes());
        s.set_plain(plain);
        // Occupies part of the big node, the only one the second job fits on.
        let running = Resources {
            nodelist: vec!["n8".into()],
            ..job(2, 40_960)
        };
        submit(&mut s, 1, &running, 100_000);
        let big = Resources {
            max_nodes: Some(1),
            ntasks: Some(8),
            mem: Some(MemReq::PerCpu(4096)),
            ..Resources::default()
        };
        submit(&mut s, 2, &big, 1000);
        let whole = Resources {
            max_nodes: Some(1),
            ntasks: Some(8),
            mem: Some(MemReq::WholeNode),
            ..Resources::default()
        };
        submit(&mut s, 3, &whole, 1000);
        (ids(&run(&mut s, 0)), s.planned().to_vec())
    };
    // Without the shortcut the whole-node job starts on a free small node.
    assert_eq!(decide(true), (vec![1, 3], vec![(JobId(2), Time(100_000))]));
    // With it the job is planned for this very instant and never started.
    assert_eq!(decide(false), decide(true));
}

/// An exclusive job gets a whole node, but only one that is large enough for its tasks.
#[test]
fn an_exclusive_job_waits_for_a_node_that_is_large_enough() {
    let decide = |plain: bool| {
        let cfgs = (0..9)
            .map(|i| {
                let cores = if i == 8 { 16 } else { 4 };
                NodeConfig::simple(&format!("n{i}"), cores, 2, 16_384)
            })
            .collect();
        let mut s = scheduler(cfgs);
        s.set_plain(plain);
        let running = Resources {
            nodelist: vec!["n8".into()],
            ..job(20, 1024)
        };
        submit(&mut s, 1, &running, 100_000);
        let shape = |ntasks, exclusive| Resources {
            max_nodes: Some(1),
            ntasks: Some(ntasks),
            mem: Some(MemReq::PerNode(1024)),
            exclusive,
            ..Resources::default()
        };
        submit(&mut s, 2, &shape(16, true), 1000);
        submit(&mut s, 3, &shape(16, false), 1000);
        submit(&mut s, 4, &shape(8, true), 1000);
        submit(&mut s, 5, &shape(8, false), 1000);
        (ids(&run(&mut s, 0)), s.planned().to_vec())
    };
    let (started, planned) = decide(true);
    assert_eq!(started, [1, 4, 5]);
    assert_eq!(planned[0], (JobId(2), Time(100_000)));
    assert_eq!(decide(false), (started, planned));
}

/// The product of tasks and CPUs per task is taken in `u32` when shapes are
/// compared. An exclusive job may ask for any number of either.
#[test]
fn comparing_huge_shapes_does_not_overflow() {
    let mut s = scheduler(nine_nodes());
    let too_big = Resources {
        nodelist: vec!["n8".into()],
        ..job(2, 40_960)
    };
    submit(&mut s, 1, &too_big, 100_000);
    submit(&mut s, 2, &job(2, 40_960), 1000);
    let huge = Resources {
        ntasks: Some(100_000),
        cpus_per_task: Some(100_000),
        max_nodes: Some(1),
        exclusive: true,
        mem: Some(MemReq::PerNode(1024)),
        ..Resources::default()
    };
    submit(&mut s, 3, &huge, 1000);
    run(&mut s, 0);
}

/// Only "gpu" and "shard" are known to name the same devices. With another
/// sharing name one job is given a whole device and a share of it, the share
/// overwrites the whole in its resource vector, and the rest of the device is
/// handed to somebody else.
#[test]
fn a_whole_gpu_is_not_shared_with_another_job() {
    let mut cfg = NodeConfig::simple("n0", 16, 2, 49_152);
    cfg.devices = vec![DeviceConfig {
        kind: "gpu".into(),
        model: None,
        file: None,
        units: 100,
        shared_as: Some("mps".into()),
    }];
    let mut s = scheduler(vec![cfg]);
    let both = with_gres(with_gres(job(2, 1024), "gpu", None, 1), "mps", None, 50);
    submit(&mut s, 1, &both, 1000);
    submit(&mut s, 2, &with_gres(job(2, 1024), "mps", None, 50), 1000);
    let starts = run(&mut s, 0);
    let held: u32 = starts
        .iter()
        .flat_map(|st| &st.alloc.nodes[0].devices)
        .filter(|d| d.kind == GPU)
        .map(|d| d.units)
        .chain(
            starts
                .iter()
                .filter(|st| st.job == JobId(2))
                .flat_map(|st| &st.alloc.nodes[0].devices)
                .map(|d| d.units),
        )
        .sum();
    assert!(held <= 100, "{held} of 100 units handed out: {starts:?}");
}

/// The record of an allocation names a counted resource but not its model, so a
/// rebuilt scheduler (restart, `reconfigure`, `scontrol update PartitionName=`)
/// books it under the first model of that name.
#[test]
fn a_rebuilt_scheduler_remembers_which_counted_resource_is_held() {
    let cfg = || {
        let mut cfg = NodeConfig::simple("n0", 16, 2, 49_152);
        cfg.counts = ["a", "b"]
            .map(|m| CountConfig {
                kind: "lic".into(),
                model: Some(m.into()),
                count: 1,
            })
            .to_vec();
        cfg
    };
    let wants_b = with_gres(job(2, 1024), "lic", Some("b"), 1);
    let mut s = scheduler(vec![cfg()]);
    submit(&mut s, 1, &wants_b, 100_000);
    let started = run(&mut s, 0);
    assert_eq!(ids(&started), [1]);

    let mut again = scheduler(vec![cfg()]);
    again.hold(JobId(1), &started[0].alloc, Time(0), Time(100_000), None);
    submit(&mut again, 2, &wants_b, 1000);
    assert_eq!(ids(&run(&mut again, 0)), [], "licence b is held by job 1");
}

/// A request without a model is served from all models together, and what it got of
/// each is remembered.
#[test]
fn counted_resources_of_several_models_add_up() {
    let mut cfg = NodeConfig::simple("n0", 16, 2, 49_152);
    let count = |(m, count): (&str, u32)| CountConfig {
        kind: "lic".into(),
        model: Some(m.into()),
        count,
    };
    cfg.counts = [("a", 1), ("b", 2)].map(count).to_vec();
    let mut s = scheduler(vec![cfg]);
    submit(&mut s, 1, &with_gres(job(2, 1024), "lic", None, 2), 1000);
    submit(
        &mut s,
        2,
        &with_gres(job(2, 1024), "lic", Some("a"), 1),
        1000,
    );
    submit(
        &mut s,
        3,
        &with_gres(job(2, 1024), "lic", Some("b"), 1),
        1000,
    );
    submit(&mut s, 4, &with_gres(job(2, 1024), "lic", None, 1), 1000);
    let starts = run(&mut s, 0);
    assert_eq!(ids(&starts), [1, 3]);
    let got = |i: usize| -> Vec<(u16, u32)> {
        let counts = &starts[i].alloc.nodes[0].counts;
        counts.iter().map(|c| (c.item, c.units)).collect()
    };
    assert_eq!((got(0), got(1)), (vec![(0, 1), (1, 1)], vec![(1, 1)]));
}

/// A limit of zero holds nothing in the skyline, so jobs behind it in the same
/// pass are given the same memory and devices. Submission raises limits to one
/// second; `scontrol update TimeLimit=` sent over the socket does not.
#[test]
fn a_job_without_duration_still_holds_its_resources() {
    let mut s = scheduler(vec![NodeConfig::simple("n0", 16, 2, 49_152)]);
    submit(&mut s, 1, &job(2, 30_000), 0);
    submit(&mut s, 2, &job(2, 30_000), 1000);
    assert_eq!(ids(&run(&mut s, 0)), [1], "both need 30 GB of 48");
}

/// Two jobs reach their limit at the same instant and are reported one after the
/// other. The pass in between expects the second one a minute later, moves the
/// plan of the first waiting job out with it, and backfills against the new plan.
/// The same happens to a single job that outlives its limit by the grace period
/// while anything else triggers a pass.
#[test]
fn the_first_job_is_not_delayed_by_late_reports() {
    let mut s = scheduler(vec![NodeConfig::simple("n0", 10, 1, 49_152)]);
    submit(&mut s, 1, &job(4, 1024), 100_000);
    submit(&mut s, 2, &job(4, 1024), 100_000);
    submit(&mut s, 3, &job(2, 1024), 130_000);
    submit(&mut s, 4, &job(8, 1024), 1_000_000);
    assert_eq!(ids(&run(&mut s, 0)), [1, 2, 3]);
    assert_eq!(s.planned(), [(JobId(4), Time(100_000))]);

    submit(&mut s, 5, &job(2, 1024), 10_000_000);
    s.free_node(JobId(1), NodeIdx(0), Time(100_000));
    let early = run(&mut s, 100_000);
    s.free_node(JobId(2), NodeIdx(0), Time(100_001));
    let later = run(&mut s, 100_001);
    assert!(
        later.iter().any(|st| st.job == JobId(4)),
        "promised 100000; in between {:?} started, plan now {:?}",
        ids(&early),
        s.planned()
    );
}

/// The same through the controller: the owner of a held job sets its limit to
/// zero over the socket, then releases it together with another job.
#[test]
fn an_owner_cannot_oversubscribe_memory_with_a_zero_limit() {
    let cfg = ClusterConfig {
        name: "test".into(),
        nodes: vec![NodeConfig::simple("n0", 16, 2, 49_152)],
        partitions: vec![PartitionConfig::simple("main", vec!["n0".into()])],
        ..ClusterConfig::default()
    };
    let mut core = Core::new(cfg, State::default(), Time(0));
    let hello = NodeHello {
        name: "n0".into(),
        version: String::new(),
        epoch: [1; 16],
        hardware: Hardware {
            sockets: 1,
            cores_per_socket: 16,
            threads_per_core: 2,
            mem_mb: 64_000,
            ..Hardware::default()
        },
        running: Vec::new(),
        finished: Vec::new(),
    };
    let ask = |core: &mut Core, input| {
        core.handle(Time(0), input);
        core.settle(Time(0));
        core.take();
    };
    ask(
        &mut core,
        Input::Hello {
            conn: ConnId(100),
            hello: Box::new(hello),
        },
    );
    let user = |request| Input::Request {
        conn: ConnId(1),
        caller: Caller::from(Cred {
            uid: 1000,
            gid: 1000,
            groups: Vec::new(),
        }),
        request,
    };
    let held = JobSpec {
        limit: Some(Span::from_secs(600)),
        res: job(2, 30_000),
        hold: true,
        ..JobSpec::default()
    };
    ask(&mut core, user(Request::Submit(Box::new(held.clone()))));
    ask(&mut core, user(Request::Submit(Box::new(held))));
    let ids: Vec<JobId> = core.state().jobs.iter().map(|j| j.id).collect();
    assert_eq!(ids.len(), 2);
    ask(
        &mut core,
        user(Request::Update {
            jobs: JobSel::job(ids[0]),
            changes: vec![JobChange::Limit(Span(0))],
        }),
    );
    let both = ids.iter().copied().map(JobSel::job).collect();
    ask(&mut core, user(Request::Release(both)));
    let running = core
        .state()
        .jobs
        .iter()
        .filter(|j| j.holds_resources())
        .count();
    assert_eq!(running, 1, "two jobs of 30 GB run on a node of 48 GB");
}
