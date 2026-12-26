//! Tests of how the tasks of a step are placed on the nodes of a job and what it may ask for.

use super::*;

fn nodes(cpus: &[u32]) -> Vec<NodeAlloc> {
    cpus.iter()
        .map(|&cpus| NodeAlloc {
            cpus,
            mem_mb: 1000,
            ..NodeAlloc::default()
        })
        .collect()
}

fn spec() -> StepSpec {
    StepSpec {
        argv: vec!["/bin/x".into()],
        ..StepSpec::default()
    }
}

#[test]
fn a_job_cannot_make_us_hold_steps_without_end() {
    assert_eq!(admit(1, &[], 100), Ok(()));
    let full = vec![100; MAX_WAITING];
    assert_eq!(admit(1, &full[1..], 100), Ok(()));
    assert_eq!(admit(1, &full, 100), Err("Too many job steps are waiting"));
    let heavy = [MAX_WAITING_BYTES / 2; 2];
    assert_eq!(admit(1, &heavy[..1], MAX_WAITING_BYTES / 2), Ok(()));
    assert_eq!(admit(1, &heavy, 1), Err("Too many job steps are waiting"));
    assert_eq!(admit(MAX_STEPS - 1, &[], 1), Ok(()));
    let limit = Err("Step limit reached for this job");
    assert_eq!(admit(MAX_STEPS, &[], 1), limit);
    assert_eq!(admit(MAX_STEPS - 2, &[1, 1], 1), limit);
}

#[test]
fn a_part_of_a_step_is_checked_before_it_is_taken_up() {
    let part = |rank, first_task, tasks| StepNode {
        rank,
        first_task,
        tasks,
        cpus: 1,
    };
    let layout = [part(0, 0, 2), part(1, 2, 2)];
    assert_eq!(part_here(&layout, 2, 1), Some(layout[1]));
    for wrong in [
        vec![part(1, u32::MAX, 2)],
        vec![part(1, 0, MAX_TASKS + 1)],
        vec![part(1, 0, 1), part(7, 1, 1)],
        vec![part(1, 0, 1); 3],
        vec![part(0, 0, 1)],
    ] {
        assert_eq!(part_here(&wrong, 2, 1), None, "{wrong:?}");
    }
}

/// (tasks, cpus) per node.
fn shape(spec: &StepSpec, cpus: &[u32]) -> Result<Vec<(u32, u32)>, &'static str> {
    place(spec, &nodes(cpus), &vec![0; cpus.len()])
        .map(|(layout, _)| layout.iter().map(|n| (n.tasks, n.cpus)).collect())
}

#[test]
fn a_step_without_counts_takes_one_task_and_all_of_each_node() {
    assert_eq!(shape(&spec(), &[4, 8]), Ok(vec![(1, 4), (1, 8)]));
    let (layout, claim) = place(&spec(), &nodes(&[4]), &[0]).unwrap();
    assert_eq!(layout[0].cpus, 4);
    assert_eq!(claim[0].mem_mb, 0, "memory is shared unless asked for");
}

#[test]
fn tasks_are_dealt_out_in_blocks() {
    let mut s = spec();
    s.ntasks = Some(5);
    assert_eq!(shape(&s, &[4, 4]), Ok(vec![(3, 4), (2, 4)]));
    s.cpus_per_task = Some(1);
    assert_eq!(shape(&s, &[4, 4]), Ok(vec![(3, 3), (2, 2)]));
    s.ntasks = Some(1);
    assert_eq!(
        shape(&s, &[4, 4]),
        Ok(vec![(1, 1)]),
        "one task needs one node"
    );
    let (layout, _) = place(
        &StepSpec {
            ntasks: Some(6),
            ntasks_per_node: Some(4),
            ..spec()
        },
        &nodes(&[4, 4, 4]),
        &[0; 3],
    )
    .unwrap();
    let tasks: Vec<_> = layout.iter().map(|n| (n.first_task, n.tasks)).collect();
    assert_eq!(tasks, [(0, 4), (4, 2)]);
}

#[test]
fn a_step_cannot_ask_for_more_than_the_job_has() {
    let mut s = spec();
    s.ntasks = Some(9);
    assert!(shape(&s, &[4, 4]).is_err());
    s.tasks.overcommit = true;
    assert_eq!(shape(&s, &[4, 4]), Ok(vec![(5, 4), (4, 4)]));
    s.tasks.overcommit = false;
    s.ntasks = Some(2);
    s.cpus_per_task = Some(3);
    assert!(shape(&s, &[4]).is_err());
    s.nodes = Some(3);
    assert!(shape(&s, &[4, 4]).is_err());
    let mut s = spec();
    s.mem = Some(MemReq::PerCpu(400));
    assert!(shape(&s, &[4]).is_err(), "1600 MB of 1000");
}

#[test]
fn gpus_are_counted_the_way_they_were_asked_for() {
    let req = |per, count| {
        vec![GresReq {
            kind: "gpu".into(),
            model: None,
            count,
            per,
        }]
    };
    assert_eq!(gpu_demand(None, 4, 2, 0, 3), 3, "all of the job's");
    assert_eq!(gpu_demand(Some(&[]), 4, 2, 0, 3), 0);
    assert_eq!(gpu_demand(Some(&req(Per::Node, 2)), 4, 2, 0, 3), 2);
    assert_eq!(gpu_demand(Some(&req(Per::Task, 1)), 4, 2, 0, 8), 4);
    let job = req(Per::Job, 3);
    assert_eq!([0, 1].map(|i| gpu_demand(Some(&job), 1, 2, i, 8)), [2, 1]);
}
