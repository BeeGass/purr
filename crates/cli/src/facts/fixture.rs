//! An invented cluster for the tests of the query commands: two nodes of eight cores,
//! two partitions, and jobs in the states that matter.

use std::sync::Arc;

use purr_core::bits::BitSet;
use purr_core::cluster::{ClusterConfig, NodeConfig, PartitionConfig};
use purr_core::ids::{GresIdx, JobId, NodeIdx, PartIdx};
use purr_core::job::{Alloc, ArrayTask, DeviceAlloc, Exit, Job, JobState, NodeAlloc};
use purr_core::job::{NodeEnd, Reason, Usage};
use purr_core::spec::{Cred, JobKind, JobSpec, MemReq, Resources};
use purr_core::time::{Span, Time};
use purr_core::view::{JobsView, Names};

pub(crate) const NOW: i64 = 1_800_000_000;

pub(crate) fn config() -> ClusterConfig {
    let node = |name: &str| NodeConfig::simple(name, 8, 2, 32_768);
    let mut main = PartitionConfig::simple("main", vec!["n1".into(), "n2".into()]);
    main.def_mem = Some(MemReq::PerCpu(1024));
    main.max_time = Span::from_mins(3 * 24 * 60);
    let debug = PartitionConfig::simple("debug", vec!["n2".into()]);
    ClusterConfig {
        name: "test".into(),
        nodes: vec![node("n1"), node("n2")],
        partitions: vec![main, debug],
        gres_types: vec!["gpu".into(), "shard".into()],
        params: purr_core::cluster::Params::default(),
        topology: purr_core::topology::Topology::default(),
    }
}

pub(crate) fn job(id: u32, state: JobState) -> Job {
    let spec = JobSpec {
        kind: JobKind::Batch,
        name: "train".into(),
        cred: Cred {
            uid: 1000,
            gid: 1000,
            groups: Vec::new(),
        },
        res: Resources {
            cpus_per_task: Some(4),
            mem: Some(MemReq::PerNode(8192)),
            ..Resources::default()
        },
        cwd: "/home/alice/work".into(),
        script_path: "/home/alice/work/train.sh".into(),
        submit_line: "sbatch -c4 --mem=8G train.sh".into(),
        submit_host: "n1".into(),
        ..JobSpec::default()
    };
    Job {
        id: JobId(id),
        array: None,
        spec: Arc::new(spec),
        parts: vec![PartIdx(0)],
        state,
        ending: None,
        reason: Reason::None,
        note: None,
        hold: None,
        priority: 1_000_000,
        priority_fixed: false,
        submit: Time::from_secs(NOW - 600),
        eligible: Time::from_secs(NOW - 600),
        start: None,
        end: None,
        limit: Span::from_mins(60),
        uncut: None,
        attempt: 0,
        launch_failures: 0,
        alloc: None,
        active: BitSet::new(),
        exit: Exit::default(),
        cancelled_by: None,
        usage: Usage::default(),
        steps: Vec::new(),
        tail: None,
        machines: Vec::new(),
        node_end: NodeEnd::Ended,
        suspended: None,
        suspended_for: Span(0),
        work: None,
        trace: None,
        accrual: None,
        suspend_cause: None,
        resumed_at: None,
    }
}

/// Gives a job four CPUs, its memory and, for every other id, one GPU.
pub(crate) fn start(job: &mut Job, node: u32, at: i64) {
    let devices = (job.id.0 % 2 == 1).then_some(DeviceAlloc {
        kind: GresIdx(0),
        device: 0,
        units: 4,
    });
    job.start = Some(Time::from_secs(at));
    job.active = BitSet::first(1);
    job.alloc = Some(Arc::new(Alloc {
        nodes: vec![NodeAlloc {
            application: None,
            node: NodeIdx(node),
            cores: BitSet::from_iter([0, 1]),
            cpus: 4,
            mem_mb: 8192,
            tasks: 1,
            devices: devices.into_iter().collect(),
            counts: Vec::new(),
        }],
        ..Alloc::default()
    }));
}

/// Task `task` of the array whose first id is `base`.
pub(crate) fn task(base: u32, task: u32) -> Job {
    let mut job = job(base + task, JobState::Pending);
    job.array = Some(ArrayTask {
        base: JobId(base),
        task,
    });
    job
}

pub(crate) fn view(jobs: Vec<Job>) -> JobsView {
    JobsView {
        now: Time::from_secs(NOW),
        names: Names {
            cluster: "test".into(),
            nodes: Arc::new(vec!["n1".into(), "n2".into()]),
            partitions: Arc::new(vec!["main".into(), "debug".into()]),
            gres: Arc::new(vec!["gpu".into(), "shard".into()]),
        },
        threads: Arc::new(vec![2, 2]),
        jobs: jobs.into_iter().map(Arc::new).collect(),
        planned: Vec::new(),
        throttles: Vec::new(),
        missing: Vec::new(),
        me: 1000,
        users: Vec::new(),
    }
}
