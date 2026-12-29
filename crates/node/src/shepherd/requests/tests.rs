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
    anywhere(spec, &nodes(cpus), &vec![0; cpus.len()])
        .map(|(layout, _)| layout.iter().map(|n| (n.tasks, n.cpus)).collect())
}

#[test]
fn a_step_takes_its_cpu_floor_per_gpu_on_every_node() {
    let mut request = StepSpec {
        env: b"SLURM_CPUS_PER_GPU=5\0".to_vec(),
        mem: Some(MemReq::PerGpu(200)),
        ntasks: Some(12),
        ntasks_per_node: Some(6),
        nodes: Some(2),
        gres: Some(vec![GresReq {
            kind: "gpu".into(),
            model: None,
            per: Per::Node,
            count: 2,
        }]),
        ..spec()
    };
    let (layout, claims) = anywhere(&request, &nodes(&[16, 24]), &[2, 3]).unwrap();
    assert_eq!((layout[0].tasks, layout[1].first_task), (6, 6));
    assert_eq!((claims[0].cpus, claims[1].cpus), (10, 10));
    assert_eq!((claims[0].mem_mb, claims[1].mem_mb), (400, 400));
    assert!(anywhere(&request, &nodes(&[8, 16]), &[2, 2]).is_err());
    assert!(anywhere(&request, &nodes(&[16, 16]), &[2, 1]).is_err());
    // Step ranks 0 and 1 select allocation ranks 1 and 3.
    let selected = nodes(&[1, 16, 1, 24]);
    let (layout, _) = place(&request, &selected, &[0, 2, 0, 2], &[1, 3], 2, false).unwrap();
    assert_eq!((layout[0].rank, layout[1].rank), (1, 3));
    assert!(place(&request, &selected, &[2, 2, 2, 1], &[1, 3], 2, false).is_err());
    request.env = b"SLURM_CPUS_PER_GPU=4294967295\0".to_vec();
    assert!(anywhere(&request, &nodes(&[16, 16]), &[2, 2]).is_err());
}

#[test]
fn joined_nodes_rebuild_the_same_claim_including_gpu_and_memory_floors() {
    let allocation = nodes(&[1, 16, 1, 24]);
    for memory in [
        MemReq::PerNode(740),
        MemReq::PerCpu(13),
        MemReq::PerGpu(100),
    ] {
        let spec = StepSpec {
            env: b"SLURM_CPUS_PER_GPU=4\0".to_vec(),
            ntasks: Some(4),
            nodes: Some(2),
            mem: Some(memory),
            gres: Some(vec![GresReq {
                kind: "gpu".into(),
                model: None,
                per: Per::Job,
                count: 3,
            }]),
            ..spec()
        };
        let (layout, claims) = place(&spec, &allocation, &[0, 2, 0, 1], &[1, 3], 2, false).unwrap();
        let demand = Demand::new(&spec, 2).unwrap();
        for (index, here) in layout.iter().copied().enumerate() {
            let have = &allocation[here.rank as usize];
            let whole = 2 - index as u32;
            let claimed = demand.joined(have, here, index as u32, whole).unwrap();
            assert_eq!(claims[index], claimed);
            assert!(claimed.mem_mb > 0);
            assert!(demand.joined(have, here, index as u32, 0).is_err());
            let excess = StepNode {
                cpus: here.cpus + 1,
                ..here
            };
            assert!(demand.joined(have, excess, index as u32, whole).is_err());
        }
    }
}

#[test]
fn a_step_without_counts_takes_one_task_and_all_of_each_node() {
    assert_eq!(shape(&spec(), &[4, 8]), Ok(vec![(1, 4), (1, 8)]));
    let (layout, claim) = anywhere(&spec(), &nodes(&[4]), &[0]).unwrap();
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
    let (layout, _) = anywhere(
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

/// The placement of a step that may use every node.
fn anywhere(
    spec: &StepSpec,
    nodes: &[NodeAlloc],
    gpus: &[u32],
) -> Result<(Vec<StepNode>, Vec<Claim>), &'static str> {
    let order: Vec<u32> = (0..nodes.len() as u32).collect();
    place(spec, nodes, gpus, &order, 0, false)
}

/// (position in the job, tasks) of a step with these choices on a job of four nodes.
fn chosen(spec: &StepSpec, choice: &NodeChoice) -> Result<Vec<(u32, u32)>, &'static str> {
    let names = ["a", "b", "c", "d"];
    let (order, required) = candidates(choice, &names)?;
    let (layout, claim) = place(spec, &nodes(&[2; 4]), &[0; 4], &order, required, false)?;
    let claimed: Vec<u32> = claim.iter().map(|c| c.rank).collect();
    let placed: Vec<u32> = layout.iter().map(|n| n.rank).collect();
    assert_eq!(claimed, placed);
    Ok(layout.iter().map(|n| (n.rank, n.tasks)).collect())
}

#[test]
fn nodes_are_chosen_as_named() {
    let choice = |relative, only: &[&str], without: &[&str]| NodeChoice {
        relative,
        only: only.iter().map(|n| (*n).to_owned()).collect(),
        without: without.iter().map(|n| (*n).to_owned()).collect(),
    };
    let named = choice(0, &["d", "b"], &[]);
    // In the order of the job, whatever order they are named in.
    assert_eq!(chosen(&spec(), &named), Ok(vec![(1, 1), (3, 1)]));
    let mut more = spec();
    more.nodes = Some(3);
    assert_eq!(chosen(&more, &named), Ok(vec![(0, 1), (1, 1), (3, 1)]));
    more.nodes = Some(1);
    assert_eq!(chosen(&more, &named), Err(NO_NODES), "fewer than named");
    let mut one = spec();
    one.ntasks = Some(1);
    assert_eq!(chosen(&one, &named), Ok(vec![(1, 1)]));
    let mut many = spec();
    many.ntasks = Some(5);
    assert_eq!(
        chosen(&many, &choice(0, &["c"], &[])),
        Err("More processors requested than permitted")
    );
    let without = choice(0, &[], &["a", "z"]);
    assert_eq!(chosen(&spec(), &without), Ok(vec![(1, 1), (2, 1), (3, 1)]));
    assert_eq!(
        chosen(&spec(), &choice(2, &[], &[])),
        Ok(vec![(2, 1), (3, 1)])
    );
    assert_eq!(chosen(&spec(), &choice(4, &[], &[])), Err(NO_NODES));
    assert_eq!(chosen(&spec(), &choice(0, &["e"], &[])), Err(NO_NODES));
    assert_eq!(chosen(&spec(), &choice(0, &["a"], &["a"])), Err(NO_NODES));
}

#[test]
fn socket_steps_retain_unequal_nonconsecutive_node_grants() {
    let mut allocation = nodes(&[2, 1, 2, 3]);
    allocation[1].tasks = 1;
    allocation[3].tasks = 3;
    let request = StepSpec {
        ntasks: Some(4),
        nodes: Some(2),
        ..spec()
    };
    let (layout, _) = place(&request, &allocation, &[0; 4], &[1, 3], 2, true).unwrap();
    assert_eq!(
        (layout[0].tasks, layout[1].first_task, layout[1].tasks),
        (1, 1, 3)
    );
}
