//! What a seed decides before anything happens: the cluster, its configuration and which
//! kinds of trouble this history gets. Each seed leaves some kinds out, so that the others
//! happen often enough to meet each other.

use purr_core::budget::{Demand, Domain};
use purr_core::cluster::{
    ClusterConfig, CountConfig, DeviceConfig, NodeConfig, Params, PartitionConfig, PriorityWeights,
};
use purr_core::spec::MemReq;
use purr_core::time::{Span, Time};
use purr_core::topology::Topology;

use crate::network;
use crate::rng::Rng;

/// Shards of one GPU.
pub(super) const SHARDS: u32 = 96;

/// The beginning of simulated time.
pub(super) const START: Time = Time(1_000_000);

/// The hardware of one simulated node. Threads per core are always two.
#[derive(Clone, Copy, Debug)]
pub(super) struct Shape {
    pub(super) cores: u16,
    pub(super) mem_mb: u64,
    pub(super) gpus: usize,
    /// Units of the counted resource.
    pub(super) licences: u32,
}

/// Trouble a history may or may not get.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Trouble {
    CtlCrash,
    DaemonCrash,
    Reboot,
    SpoolLoss,
    BreakNodeLink,
    Partition,
    BreakClientLink,
    SlowLog,
    Reconfigure,
    Degrade,
    ClientDies,
    Upgrade,
    Unfit,
}

pub(super) const TROUBLES: [(Trouble, u32); 13] = [
    (Trouble::CtlCrash, 10),
    (Trouble::DaemonCrash, 8),
    (Trouble::Reboot, 6),
    (Trouble::SpoolLoss, 3),
    (Trouble::BreakNodeLink, 14),
    (Trouble::Partition, 6),
    (Trouble::BreakClientLink, 6),
    (Trouble::SlowLog, 4),
    (Trouble::Reconfigure, 6),
    (Trouble::Degrade, 2),
    (Trouble::ClientDies, 4),
    (Trouble::Upgrade, 3),
    (Trouble::Unfit, 2),
];

/// See the module documentation.
#[derive(Clone, Debug)]
// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal flags (guests, scopes, reservations, accounting, networked)
pub(super) struct Setup {
    pub(super) nodes: Vec<Shape>,
    /// Weight of each kind of trouble, zero if this history does without it.
    pub(super) troubles: [u32; TROUBLES.len()],
    /// Mean time between two faults.
    pub(super) fault_every: Span,
    /// Mean time between two arrivals of users.
    pub(super) arrive_every: Span,
    /// How long users keep arriving and things keep breaking.
    pub(super) horizon: Span,
    /// How often a launch goes wrong because of the node or the job, in percent.
    pub(super) bad_launch: u64,
    /// How often processes cannot be killed at first, in percent.
    pub(super) unkillable: u64,
    /// There are partitions whose jobs run as guests on what others leave idle, and ones
    /// whose jobs lend it.
    pub(super) guests: bool,
    /// Programs work in scopes, submit with keys and tie jobs to themselves, and there is a
    /// partition that accepts only jobs of scopes.
    pub(super) scopes: bool,
    /// An operator makes reservations, and users ask for them.
    pub(super) reservations: bool,
    /// The cluster keeps accounts, with limits that change.
    pub(super) accounting: bool,
    /// Licences of the whole cluster, if this history has any.
    pub(super) licenses: Vec<(String, u32)>,
    /// The nodes are on switches or in blocks.
    pub(super) networked: bool,
}

fn shape(rng: &mut Rng) -> Shape {
    Shape {
        cores: *rng.pick(&[16, 16, 8]).unwrap_or(&16),
        mem_mb: *rng.pick(&[49_152, 49_152, 32_768]).unwrap_or(&49_152),
        gpus: rng.weighted(&[3, 5, 2]),
        licences: 2,
    }
}

impl Setup {
    pub(super) fn new(rng: &mut Rng) -> Self {
        let mut troubles = [0; TROUBLES.len()];
        for (w, (_, weight)) in troubles.iter_mut().zip(TROUBLES) {
            if rng.percent(60) {
                *w = weight;
            }
        }
        let networked = rng.percent(30);
        let count = if networked {
            2 + rng.below(4) as usize
        } else {
            1 + rng.weighted(&[3, 4, 2])
        };
        let first = shape(rng);
        let mixed = rng.percent(30);
        let nodes = (0..count)
            .map(|i| if i > 0 && mixed { shape(rng) } else { first })
            .collect();
        Self {
            nodes,
            troubles,
            fault_every: Span(rng.range(3_000, 60_000)),
            arrive_every: Span(rng.range(500, 8_000)),
            horizon: Span(rng.range(120_000, 900_000)),
            bad_launch: rng.below(6),
            unkillable: rng.below(4),
            guests: rng.percent(60),
            scopes: rng.percent(50),
            reservations: rng.percent(45),
            // Decided apart, so that histories without it stay what they were.
            accounting: false,
            licenses: if rng.percent(40) {
                let tools = 1 + rng.below(3) as u32;
                let disks = 1 + rng.below(2) as u32;
                vec![("tool".into(), tools), ("disk".into(), disks)]
            } else {
                Vec::new()
            },
            networked,
        }
    }
}

pub(super) fn node_config(index: usize, shape: Shape) -> NodeConfig {
    let mut n = NodeConfig::simple(&format!("n{index}"), shape.cores, 2, shape.mem_mb);
    let features: &[&str] = match index % 4 {
        0 => &["alpha"],
        1 => &["beta"],
        2 => &["alpha", "beta"],
        _ => &[],
    };
    n.features = features.iter().map(|f| (*f).to_owned()).collect();
    n.devices = (0..shape.gpus)
        .map(|_| DeviceConfig {
            kind: "gpu".into(),
            model: None,
            file: None,
            units: SHARDS,
            shared_as: Some("shard".into()),
        })
        .collect();
    n.counts = vec![CountConfig {
        kind: "lic".into(),
        model: None,
        count: shape.licences,
    }];
    n
}

/// The configuration file as it is at the start of a history.
pub(super) fn config(setup: &Setup, rng: &mut Rng) -> ClusterConfig {
    let nodes: Vec<NodeConfig> = setup
        .nodes
        .iter()
        .enumerate()
        .map(|(i, s)| node_config(i, *s))
        .collect();
    let names: Vec<String> = nodes.iter().map(|n| n.name.clone()).collect();
    let mut main = PartitionConfig::simple("main", names.clone());
    main.lln = rng.percent(5);
    main.max_time = Span::from_mins(24 * 60);
    main.default_time = Some(Span::from_mins(2));
    main.def_mem = rng.percent(80).then_some(MemReq::PerCpu(1536));
    let mut debug = PartitionConfig::simple("debug", names[..1].to_vec());
    debug.default = false;
    debug.max_time = Span::from_mins(2);
    debug.priority_tier = 1 + rng.below(2) as u16;

    let mut params = Params {
        min_job_age: Span::from_secs(*rng.pick(&[0, 2, 30, 300]).unwrap_or(&300)),
        kill_wait: Span::from_secs(rng.range(1, 10)),
        node_timeout: Span::from_secs(rng.range(15, 90)),
        return_to_service: rng.weighted(&[2, 3, 3]) as u8,
        requeue: rng.percent(75),
        max_requeue: rng.below(4) as u32,
        reserve_depth: *rng.pick(&[1, 2, 8, 100]).unwrap_or(&100),
        keep_history: rng.percent(35).then(|| Span(rng.range(500, 200_000))),
        kill_invalid_dep: rng.percent(30),
        over_time: Span::from_secs(*rng.pick(&[0, 0, 0, 20]).unwrap_or(&0)),
        ..Params::default()
    };
    params.lln = rng.percent(5);
    params.pack_nodes = rng.percent(10);
    params.one_task_per_core = rng.percent(5);
    params.node.kill_wait = params.kill_wait;
    params.node.over_time = params.over_time;
    if rng.percent(20) {
        params.weights = PriorityWeights {
            age: 1000,
            job_size: if rng.percent(50) { 500 } else { 0 },
            favor_small: rng.percent(50),
            partition: if rng.percent(50) { 300 } else { 0 },
            max_age: Span::from_mins(60),
            ..PriorityWeights::default()
        };
    }

    let mut partitions = vec![main, debug];
    if setup.guests {
        sharing(&mut partitions, rng);
    }
    if setup.scopes {
        let mut agents = partitions[0].clone();
        agents.name = "agents".into();
        agents.default = false;
        agents.require_scope = true;
        partitions.push(agents);
    }
    if setup.reservations && rng.percent(40) {
        let mut kept = partitions[0].clone();
        kept.name = "kept".into();
        kept.default = false;
        kept.require_reservation = true;
        partitions.push(kept);
    }

    params.licenses.clone_from(&setup.licenses);
    params.allow_zero_lic = !setup.licenses.is_empty() && rng.percent(10);

    let topology = if setup.networked {
        network::topology(rng, &names)
    } else {
        Topology::default()
    };
    ClusterConfig {
        name: "sim".into(),
        nodes,
        partitions,
        gres_types: vec!["gpu".into(), "shard".into(), "lic".into()],
        params,
        topology,
    }
}

/// A facility shared by all partitions and an overlapping, narrower budget.
/// On reload the name, membership, capacity and minimum per job can all change.
pub(super) fn budgets(config: &mut ClusterConfig, rng: &mut Rng) {
    let all = config.partitions.iter().map(|p| p.name.clone()).collect();
    let part = rng.pick(&config.partitions).map_or("main", |p| &p.name);
    config.params.budgets = vec![
        Domain {
            name: if rng.percent(50) { "site" } else { "room" }.to_owned(),
            partitions: all,
            limit: Demand {
                watts: 400 + 100 * rng.below(7) as u32,
                io_mibps: 100,
                network_mbps: 500,
                metadata_ops: 600,
                nvme_mib: 4096,
            },
            floor: Demand {
                watts: 50 * rng.below(3) as u32,
                io_mibps: 5 * rng.below(3) as u32,
                network_mbps: 0,
                ..Demand::default()
            },
        },
        Domain {
            name: "rack".to_owned(),
            partitions: vec![part.to_owned()],
            limit: Demand {
                watts: 350,
                network_mbps: 250,
                ..Demand::default()
            },
            floor: Demand {
                watts: 75,
                network_mbps: 25,
                ..Demand::default()
            },
        },
    ];
}

/// Adds a partition whose jobs lend what they do not use and one whose jobs are guests.
fn sharing(partitions: &mut Vec<PartitionConfig>, rng: &mut Rng) {
    let idle = |rng: &mut Rng| rng.percent(15).then(|| Span::from_secs(rng.range(10, 400)));
    let mut lend = partitions[0].clone();
    lend.name = "lend".into();
    lend.default = false;
    lend.sharing.lend = true;
    lend.sharing.idle_end = idle(rng);
    lend.priority_tier = 1 + rng.below(2) as u16;
    let mut spare = partitions[0].clone();
    spare.name = "spare".into();
    spare.default = false;
    spare.sharing.spare = true;
    spare.sharing.grace = Span::from_secs(*rng.pick(&[0, 2, 10, 30]).unwrap_or(&30));
    partitions[0].sharing.lend = rng.percent(30);
    partitions.extend([lend, spare]);
}
