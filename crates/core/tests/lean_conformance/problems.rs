//! Random problems: nodes, partitions, requests, and what happens to the jobs.

use super::*;

fn model_name(names: &'static [&'static str]) -> impl Strategy<Value = Option<String>> {
    prop_oneof![
        3 => Just(None),
        2 => select(names).prop_map(|n| Some(n.to_owned())),
    ]
}

fn node_config() -> impl Strategy<Value = NodeConfig> {
    let count = (select(vec!["lic", "bb"]), model_name(&["a", "b"]), 1..4_u32).prop_map(
        |(kind, model, count)| CountConfig {
            kind: kind.into(),
            model,
            count,
        },
    );
    let device = (0..6_u8, model_name(&["x", "y"])).prop_map(|(class, model)| {
        let (kind, units, shared_as) = match class {
            0 | 1 => ("gpu", 1, None),
            2 | 3 => ("gpu", 4, Some("shard")),
            4 => ("gpu", 4, Some("mps")),
            _ => ("fpga", 1, None),
        };
        DeviceConfig {
            kind: kind.into(),
            model,
            file: None,
            units,
            shared_as: shared_as.map(str::to_owned),
        }
    });
    (
        2..10_u16,
        1..3_u16,
        select(vec![100_u64, 200, 400]),
        1..3_u32,
        vec(count, 0..4),
        vec(device, 0..5),
    )
        .prop_map(|(cores, threads, mem, weight, counts, devices)| {
            let mut cfg = NodeConfig::simple("n", cores, threads, mem);
            cfg.weight = weight;
            cfg.counts = counts;
            cfg.devices = devices;
            cfg
        })
}

/// Few kinds of node, so that large clusters have many alike and ties are common.
fn nodes() -> impl Strategy<Value = Vec<(Option<NodeConfig>, bool)>> {
    let count = prop_oneof![3 => 1..5_usize, 2 => 9..15_usize];
    let kinds = vec(node_config(), 1..4);
    (kinds, count).prop_flat_map(|(kinds, count)| {
        let node = (
            any::<Index>(),
            prop::bool::weighted(0.95),
            prop::bool::weighted(0.92),
        )
            .prop_map(move |(kind, present, usable)| {
                let cfg = present.then(|| kinds[kind.index(kinds.len())].clone());
                (cfg, usable)
            });
        vec(node, count)
    })
}

#[derive(Debug, Clone)]
pub(super) struct PartSpec {
    pub(super) mask: u32,
    pub(super) cfg: PartitionConfig,
}

fn part() -> impl Strategy<Value = PartSpec> {
    let state = prop_oneof![
        17 => Just(PartitionState::Up),
        1 => Just(PartitionState::Drain),
        1 => Just(PartitionState::Down),
        1 => Just(PartitionState::Inactive),
    ];
    let mask = prop_oneof![5 => Just(u32::MAX), 1 => any::<u32>()];
    let max_time = prop_oneof![
        6 => Just(Span::UNLIMITED),
        1 => select(vec![5_i64, 10, 20]).prop_map(Span),
    ];
    let def_mem = prop_oneof![
        5 => Just(None),
        1 => (0..300_u64).prop_map(|m| Some(MemReq::PerNode(m))),
        1 => (0..60_u64).prop_map(|m| Some(MemReq::PerCpu(m))),
        1 => Just(Some(MemReq::WholeNode)),
    ];
    let max_mem = prop_oneof![
        12 => Just(None),
        1 => (0..60_u64).prop_map(|m| Some(MemReq::PerCpu(m))),
        1 => (20..450_u64).prop_map(|m| Some(MemReq::PerNode(m))),
    ];
    let max_nodes = prop_oneof![5 => Just(None), 1 => (1..4_u32).prop_map(Some)];
    let min_nodes = prop_oneof![8 => Just(0_u32), 1 => Just(2)];
    (
        mask,
        state,
        max_time,
        min_nodes,
        max_nodes,
        def_mem,
        max_mem,
        1..4_u16,
        prop::bool::weighted(0.08),
    )
        .prop_map(
            |(mask, state, max_time, min_nodes, max_nodes, def_mem, max_mem, tier, exclusive)| {
                let mut cfg = PartitionConfig::simple("p", Vec::new());
                cfg.state = state;
                cfg.max_time = max_time;
                cfg.min_nodes = min_nodes;
                cfg.max_nodes = max_nodes;
                cfg.def_mem = def_mem;
                cfg.max_mem = max_mem;
                cfg.priority_tier = tier;
                cfg.exclusive = exclusive;
                PartSpec { mask, cfg }
            },
        )
}

fn gres_request() -> impl Strategy<Value = GresReq> {
    let kind = prop_oneof![
        8 => Just("gpu"),
        4 => Just("shard"),
        2 => Just("mps"),
        4 => Just("lic"),
        1 => Just("fpga"),
        1 => Just("bb"),
        1 => Just("zz"),
    ];
    let model = prop_oneof![
        12 => Just(None),
        1 => Just(Some("x")),
        1 => Just(Some("y")),
        1 => Just(Some("a")),
        1 => Just(Some("b")),
    ];
    let count = prop_oneof![1 => Just(0_u32), 8 => 1..3_u32, 1 => 3..6_u32];
    let per = prop_oneof![5 => Just(Per::Node), 2 => Just(Per::Task), 2 => Just(Per::Job)];
    (kind, model, count, per).prop_map(|(kind, model, count, per)| GresReq {
        kind: kind.into(),
        model: model.map(str::to_owned),
        count,
        per,
    })
}

fn node_names() -> impl Strategy<Value = Vec<String>> {
    prop_oneof![
        30 => Just(Vec::new()),
        1 => vec(prop_oneof![8 => 0..2_u32, 2 => 2..10_u32], 1..3)
            .prop_map(|ids| ids.into_iter().map(|i| format!("n{i}")).collect()),
    ]
}

fn request() -> impl Strategy<Value = Resources> {
    let min_nodes = prop_oneof![8 => Just(0_u32), 8 => Just(1), 2 => Just(2), 1 => Just(3)];
    let max_nodes = prop_oneof![5 => Just(None), 3 => Just(Some(1_u32)), 1 => Just(Some(2)), 1 => Just(Some(4))];
    let ntasks =
        prop_oneof![4 => Just(None), 4 => Just(Some(1_u32)), 3 => (2..9_u32).prop_map(Some)];
    let per_node = prop_oneof![8 => Just(None), 2 => (1..4_u32).prop_map(Some)];
    let cpus = prop_oneof![5 => Just(None), 5 => (1..5_u32).prop_map(Some)];
    let mem = prop_oneof![
        4 => Just(None),
        3 => (0..220_u64).prop_map(|m| Some(MemReq::PerNode(m))),
        2 => (0..40_u64).prop_map(|m| Some(MemReq::PerCpu(m))),
        1 => (0..60_u64).prop_map(|m| Some(MemReq::PerGpu(m))),
        1 => Just(Some(MemReq::WholeNode)),
    ];
    let gres = prop_oneof![9 => Just(0..1), 3 => Just(1..2), 1 => Just(2..3)]
        .prop_flat_map(|len: std::ops::Range<usize>| vec(gres_request(), len));
    let shape = (min_nodes, max_nodes, ntasks, per_node, cpus);
    let rest = (
        prop::bool::weighted(0.1),
        mem,
        gres,
        prop::bool::weighted(0.08),
        node_names(),
        node_names(),
    );
    (shape, rest).prop_map(
        |(
            (min_nodes, max_nodes, ntasks, ntasks_per_node, cpus_per_task),
            (one_thread_per_core, mem, gres, exclusive, nodelist, exclude),
        )| Resources {
            min_nodes,
            max_nodes,
            ntasks,
            ntasks_per_node,
            cpus_per_task,
            one_thread_per_core,
            mem,
            gres,
            exclusive,
            constraint: None,
            nodelist,
            exclude,
            reservation: None,
            extras: None,
        },
    )
}

#[derive(Debug, Clone)]
pub(super) struct Job {
    pub(super) priority: u32,
    pub(super) parts: Vec<Index>,
    pub(super) limit: i64,
    pub(super) one_client: bool,
    /// Array and limit of the array.
    pub(super) throttle: Option<(u32, u32)>,
    pub(super) res: Resources,
}

/// Limits from a small set, so that jobs often end at the same instant.
fn limit() -> impl Strategy<Value = i64> {
    prop_oneof![
        1 => Just(0),
        2 => 1..3_i64,
        6 => select(vec![5_i64, 10, 10, 20]),
        2 => 20..100_i64,
        1 => Just(Span::UNLIMITED.0),
    ]
}

fn job() -> impl Strategy<Value = Job> {
    let parts = prop_oneof![5 => vec(any::<Index>(), 1), 1 => vec(any::<Index>(), 2)];
    let throttle = prop_oneof![8 => Just(None), 1 => (0..2_u32, 0..3_u32).prop_map(Some)];
    (1..4_u32, parts, limit(), any::<bool>(), throttle, request()).prop_map(
        |(priority, parts, limit, one_client, throttle, res)| Job {
            priority,
            parts,
            limit,
            one_client,
            throttle,
            res,
        },
    )
}

#[derive(Debug, Clone)]
pub(super) enum Op {
    Submit(Box<Job>),
    Run(usize),
    /// A running job ends.
    Finish(Index),
    /// One node of a running job is returned.
    FreeNode(Index, Index),
    SetEnd(Index, i64),
    Dequeue(Index),
    Usable(Index, bool),
    Throttle(u32, u32),
    /// A restart, perhaps with a node's service changed.
    Rebuild(Option<(Index, bool)>),
    Estimate(Box<Job>),
    Check(Box<Job>),
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        30 => job().prop_map(|j| Op::Submit(Box::new(j))),
        22 => prop_oneof![1 => Just(1_usize), 1 => Just(2), 5 => Just(1000)].prop_map(Op::Run),
        9 => any::<Index>().prop_map(Op::Finish),
        3 => (any::<Index>(), any::<Index>()).prop_map(|(j, n)| Op::FreeNode(j, n)),
        3 => (any::<Index>(), -20..30_i64).prop_map(|(j, d)| Op::SetEnd(j, d)),
        3 => any::<Index>().prop_map(Op::Dequeue),
        3 => (any::<Index>(), any::<bool>()).prop_map(|(n, u)| Op::Usable(n, u)),
        1 => (0..2_u32, 0..4_u32).prop_map(|(a, m)| Op::Throttle(a, m)),
        1 => proptest::option::of((any::<Index>(), any::<bool>())).prop_map(Op::Rebuild),
        2 => job().prop_map(|j| Op::Estimate(Box::new(j))),
        2 => job().prop_map(|j| Op::Check(Box::new(j))),
    ]
}

#[derive(Debug, Clone)]
pub(super) struct Problem {
    pub(super) select: SelectBy,
    pub(super) select_memory: bool,
    pub(super) depth: u32,
    pub(super) plain: bool,
    pub(super) grace: i64,
    pub(super) nodes: Vec<(Option<NodeConfig>, bool)>,
    /// Cores that share a cache, which decides only which cores are picked.
    pub(super) cache: usize,
    pub(super) parts: Vec<Option<PartSpec>>,
    /// Each operation with the time that passes before it.
    pub(super) ops: Vec<(i64, Op)>,
}

pub(super) fn problem() -> impl Strategy<Value = Problem> {
    let select = prop_oneof![3 => Just(SelectBy::Core), 1 => Just(SelectBy::Cpu)];
    let depth = prop_oneof![2 => Just(1_u32), 2 => 2..5_u32, 1 => Just(100)];
    let grace = prop_oneof![4 => Just(0_i64), 1 => 1..10_i64];
    let parts = vec(proptest::option::weighted(0.98, part()), 1..4);
    let wait = prop_oneof![3 => Just(0_i64), 3 => 1..4_i64, 2 => 4..15_i64];
    let ops = vec((wait, op()), 1..60);
    (
        select,
        prop::bool::weighted(0.85),
        depth,
        prop::bool::weighted(0.15),
        grace,
        nodes(),
        1..5_usize,
        parts,
        ops,
    )
        .prop_map(
            |(select, select_memory, depth, plain, grace, nodes, cache, parts, ops)| Problem {
                select,
                select_memory,
                depth,
                plain,
                grace,
                nodes,
                cache,
                parts,
                ops,
            },
        )
}
