//! The variables of jobs, as scripts and launchers read them back.

use super::*;
use crate::ids::{JobId, NodeIdx, Run};
use crate::job::{Alloc, NodeAlloc};
use crate::msg::{ArrayInfo, Peer};
use crate::spec::{GresReq, JobSpec};
use crate::time::{Span, Time};
use std::collections::BTreeMap;
use std::sync::Arc;

fn info(spec: JobSpec, nodes: &[(u32, u32)]) -> RunInfo {
    let peer = |i: usize| Peer {
        node: NodeIdx(i as u32),
        name: format!("n{}", i + 1),
        addr: String::new(),
        port: 0,
        devices: Vec::new(),
        network: Default::default(),
    };
    let alloc = nodes
        .iter()
        .enumerate()
        .map(|(i, &(cpus, tasks))| NodeAlloc {
            node: NodeIdx(i as u32),
            cpus,
            tasks,
            mem_mb: 4096,
            ..NodeAlloc::default()
        })
        .collect();
    RunInfo {
        run: Run {
            job: JobId(42),
            attempt: 0,
        },
        cluster: "c".into(),
        partition: "main".into(),
        array: None,
        spec: Arc::new(spec),
        alloc: Arc::new(Alloc {
            nodes: alloc,
            ..Alloc::default()
        }),
        peers: (0..nodes.len()).map(peer).collect(),
        gres_names: Vec::new(),
        select: crate::cluster::SelectBy::Core,
        started: Time::from_secs(1000),
        limit: Span::from_mins(2),
        mem: None,
        sharing: crate::cluster::Sharing::default(),
        resume_from: None,
    }
}

fn env(info: &RunInfo, rank: Option<usize>) -> BTreeMap<String, String> {
    let list = job_env(info, rank);
    let count = list.len();
    let map: BTreeMap<_, _> = list.into_iter().collect();
    assert_eq!(map.len(), count, "no variable twice");
    map
}

#[test]
fn counts_are_run_length_encoded() {
    assert_eq!(run_length([8, 8, 4]), "8(x2),4");
    assert_eq!(run_length([1]), "1");
    assert_eq!(run_length([2, 3, 2, 2, 2]), "2,3,2(x3)");
    assert_eq!(run_length([]), "");
}

#[test]
fn a_plain_job_on_two_nodes() {
    let mut spec = JobSpec {
        name: "train".into(),
        cwd: "/work".into(),
        submit_host: "login".into(),
        ..JobSpec::default()
    };
    spec.res.cpus_per_task = Some(2);
    spec.cred.uid = 1001;
    let info = info(spec, &[(8, 1), (4, 1)]);
    let node = env(&info, Some(1));
    for (name, value) in [
        ("SLURM_JOB_ID", "42"),
        ("SLURM_JOBID", "42"),
        ("SLURM_JOB_NODELIST", "n[1-2]"),
        ("SLURM_NNODES", "2"),
        ("SLURM_JOB_CPUS_PER_NODE", "8,4"),
        // No task count was asked for: CPUs over CPUs per task.
        ("SLURM_TASKS_PER_NODE", "4,2"),
        ("SLURM_CPUS_PER_TASK", "2"),
        ("SLURM_TRES_PER_TASK", "cpu=2"),
        ("SLURM_MEM_PER_NODE", "4096"),
        ("SLURM_CPUS_ON_NODE", "4"),
        ("SLURMD_NODENAME", "n2"),
        ("SLURM_JOB_UID", "1001"),
        ("SLURM_JOB_START_TIME", "1000"),
        ("SLURM_JOB_END_TIME", "1120"),
    ] {
        assert_eq!(node.get(name).map(String::as_str), Some(value), "{name}");
    }
    for absent in ["SLURM_NTASKS", "SLURM_ARRAY_JOB_ID", "SLURM_RESTART_COUNT"] {
        assert!(!node.contains_key(absent), "{absent}");
    }
    let salloc = env(&info, None);
    for absent in [
        "SLURM_JOB_UID",
        "SLURM_JOB_START_TIME",
        "SLURM_CPUS_ON_NODE",
    ] {
        assert!(!salloc.contains_key(absent), "{absent}");
    }
    assert_eq!(salloc["SLURM_SUBMIT_DIR"], "/work");
}

#[test]
fn what_was_asked_for_is_reported() {
    let mut spec = JobSpec::default();
    spec.res.ntasks_per_node = Some(3);
    spec.res.one_thread_per_core = true;
    spec.res.gres = vec![
        GresReq {
            kind: "gpu".into(),
            model: Some("a100".into()),
            count: 2,
            per: Per::Job,
        },
        GresReq {
            kind: "gpu".into(),
            model: None,
            count: 1,
            per: Per::Task,
        },
    ];
    spec.stdio.append = Some(false);
    spec.dependency = Some(Dependency {
        all: false,
        terms: vec![
            DepTerm::After(JobId(1).into(), Span::from_mins(5)),
            DepTerm::AfterOk(JobId(2).into()),
            DepTerm::Singleton,
        ],
    });
    let mut info = info(spec, &[(6, 3), (6, 3)]);
    info.mem = Some(MemReq::PerCpu(1536));
    info.limit = Span::UNLIMITED;
    info.run.attempt = 2;
    info.array = Some(ArrayInfo {
        base: JobId(40),
        task: 6,
        count: 3,
        min: 2,
        max: 10,
        step: 4,
    });
    let env = env(&info, Some(0));
    for (name, value) in [
        ("SLURM_TASKS_PER_NODE", "3(x2)"),
        ("SLURM_NTASKS", "6"),
        ("SLURM_NPROCS", "6"),
        ("SLURM_NTASKS_PER_NODE", "3"),
        ("SLURM_MEM_PER_CPU", "1536"),
        ("SLURM_GPUS", "a100:2"),
        ("SLURM_TRES_PER_TASK", "gres/gpu=1"),
        ("SLURM_THREADS_PER_CORE", "1"),
        ("SLURM_OPEN_MODE", "t"),
        ("SLURM_JOB_DEPENDENCY", "after:1+5?afterok:2?singleton"),
        ("SLURM_ARRAY_JOB_ID", "40"),
        ("SLURM_ARRAY_TASK_ID", "6"),
        ("SLURM_ARRAY_TASK_COUNT", "3"),
        ("SLURM_ARRAY_TASK_MIN", "2"),
        ("SLURM_ARRAY_TASK_MAX", "10"),
        ("SLURM_ARRAY_TASK_STEP", "4"),
        ("SLURM_RESTART_COUNT", "2"),
        ("SLURM_JOB_END_TIME", "31537000"),
    ] {
        assert_eq!(env.get(name).map(String::as_str), Some(value), "{name}");
    }
    assert!(!env.contains_key("SLURM_MEM_PER_NODE"));
}
