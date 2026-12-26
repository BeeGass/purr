//! Owners and guests on the same nodes. In every pass an owner must get its place exactly when
//! it would without guests, and start there once no guest is in its way; and nobody may be
//! given what somebody else holds, unless that is lent.

mod cases;
mod histories;

use super::super::*;
use super::{gpu, gres, node_name};
use crate::cluster::Sharing;
use crate::spec::{GresReq, MemReq, Per};

const NODES: u32 = 2;
const DEVICES: usize = 2;
const MEM_MB: u64 = 48_000;
const UNITS: u32 = 96;
const CORES: usize = 16;

/// The partitions.
const MAIN: PartIdx = PartIdx(0);
const LENDING: PartIdx = PartIdx(1);
const SPARE: PartIdx = PartIdx(2);

/// Two nodes with 16 cores and two GPUs in each of the partitions.
fn cluster(heavy: u32) -> Scheduler {
    let names: Vec<String> = (0..NODES).map(|i| format!("n{i}")).collect();
    let node = |(i, name): (usize, &String)| {
        let mut cfg = NodeConfig::simple(name, CORES as u16, 2, MEM_MB);
        cfg.devices = vec![gpu(UNITS); DEVICES];
        cfg.weight = if i == 0 { 1 } else { heavy };
        NodeInput {
            cfg: Some(Arc::new(cfg)),
            caches: vec![(0..8).collect(), (8..16).collect()],
            usable: true,
        }
    };
    let nodes: Vec<NodeInput> = names.iter().enumerate().map(node).collect();
    let part = |name: &str, lend, spare| {
        let mut p = PartitionConfig::simple(name, names.clone());
        p.sharing = Sharing {
            spare,
            lend,
            ..Sharing::default()
        };
        Some((p, (0..NODES).map(NodeIdx).collect()))
    };
    let parts = [
        part("main", false, false),
        part("lending", true, false),
        part("spare", false, true),
    ];
    Scheduler::new(&nodes, &parts, SelectBy::Core, true, 100, &gres, Time(0))
}

/// Lets the scheduler decide all there is to decide, a little at a time, as the controller does.
fn run(s: &mut Scheduler, now: i64) -> Vec<Start> {
    let mut starts = Vec::new();
    while s.is_stale() {
        s.refill(25);
        s.run(Time(now), usize::MAX, &mut starts, &mut Vec::new());
    }
    starts
}

#[derive(Clone, Copy, Debug)]
struct Wish {
    part: PartIdx,
    nodes: u32,
    cpus: u32,
    mem_gb: u64,
    /// Whole GPUs, or units of one.
    gpus: Result<u32, u32>,
    exclusive: bool,
    limit: i64,
}

impl Wish {
    fn resources(&self) -> Resources {
        let (kind, count) = match self.gpus {
            Ok(n) => ("gpu", n),
            Err(n) => ("shard", n),
        };
        Resources {
            min_nodes: self.nodes,
            max_nodes: Some(self.nodes),
            ntasks: Some(self.nodes),
            cpus_per_task: Some(self.cpus),
            mem: Some(MemReq::PerNode(self.mem_gb * 1000)),
            gres: vec![GresReq {
                kind: kind.into(),
                model: None,
                count,
                per: Per::Node,
            }],
            exclusive: self.exclusive,
            ..Resources::default()
        }
    }
}
