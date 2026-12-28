//! purr's scheduler, as the controller drives it.

use std::collections::BTreeMap;
use std::sync::Arc;

use purr_core::cluster::{DeviceConfig, NodeConfig, PartitionConfig, SelectBy};
use purr_core::ids::{GresIdx, JobId, NodeIdx, PartIdx};
use purr_core::sched::{NodeInput, Scheduler};
use purr_core::spec::{GresReq, MemReq, Per, Resources};
use purr_core::time::{Span, Time};

use super::{Cluster, Place, Policy, Workload};

pub(super) struct Ours<'a> {
    cluster: &'a Cluster,
    work: &'a Workload,
    sched: Scheduler,
    /// Partition of each group name, after the one with every node.
    parts: Vec<String>,
    held: BTreeMap<usize, Vec<usize>>,
    nodes: usize,
}

fn gres(name: &str) -> Option<GresIdx> {
    match name {
        "gpu" => Some(GresIdx(0)),
        "shard" => Some(GresIdx(1)),
        _ => None,
    }
}

impl<'a> Ours<'a> {
    pub(super) fn new(cluster: &'a Cluster, work: &'a Workload, depth: u32) -> Self {
        let groups = cluster.nodes();
        let nodes: Vec<NodeInput> = (groups.iter().enumerate())
            .map(|(i, g)| {
                let mut cfg = NodeConfig::simple(
                    &format!("n{i}"),
                    g.cores as u16,
                    g.threads as u16,
                    g.mem_mb,
                );
                cfg.devices = (0..g.gpus)
                    .map(|_| DeviceConfig {
                        kind: "gpu".into(),
                        model: None,
                        file: None,
                        units: g.units,
                        shared_as: (g.units > 1).then(|| "shard".into()),
                    })
                    .collect();
                NodeInput {
                    cfg: Some(Arc::new(cfg)),
                    caches: Vec::new(),
                    usable: true,
                }
            })
            .collect();
        let mut parts: Vec<String> = vec![String::new()];
        for g in &cluster.groups {
            if !g.name.is_empty() && !parts.contains(&g.name) {
                parts.push(g.name.clone());
            }
        }
        let configured: Vec<Option<(PartitionConfig, Vec<NodeIdx>)>> = (parts.iter())
            .map(|p| {
                let members: Vec<NodeIdx> = (groups.iter().enumerate())
                    .filter(|(_, g)| p.is_empty() || g.name == *p)
                    .map(|(i, _)| NodeIdx(i as u32))
                    .collect();
                let names = members.iter().map(|n| format!("n{}", n.0)).collect();
                Some((PartitionConfig::simple(p, names), members))
            })
            .collect();
        let sched = Scheduler::new(
            &nodes,
            &configured,
            SelectBy::Core,
            true,
            depth,
            &gres,
            Time(0),
        );
        Self {
            cluster,
            work,
            sched,
            parts,
            held: BTreeMap::new(),
            nodes: groups.len(),
        }
    }
}

fn id(job: usize) -> JobId {
    JobId(job as u32 + 1)
}

impl Policy for Ours<'_> {
    fn submit(&mut self, job: usize, _now: i64) {
        let j = &self.work.jobs[job];
        let mut wanted = Vec::new();
        for (kind, count) in [("gpu", j.gpus), ("shard", j.shards)] {
            if count > 0 {
                wanted.push(GresReq {
                    kind: kind.into(),
                    model: None,
                    count,
                    per: Per::Node,
                });
            }
        }
        let res = Resources {
            min_nodes: j.nodes,
            max_nodes: Some(j.nodes),
            ntasks: Some(j.nodes),
            cpus_per_task: Some(j.cpus),
            mem: Some(MemReq::PerNode(j.mem_mb)),
            gres: wanted,
            ..Resources::default()
        };
        let only = self.cluster.restriction(j).unwrap_or("");
        let part = self.parts.iter().position(|p| p == only).unwrap_or(0);
        let limit = Span(j.limit.saturating_mul(1000));
        self.sched.enqueue(
            id(job),
            1,
            &[PartIdx(part as u16)],
            &res,
            limit,
            false,
            None,
            Time(0),
            &gres,
            &|_| None,
        );
    }

    fn finish(&mut self, job: usize, now: i64) {
        for node in self.held.remove(&job).unwrap_or_default() {
            (self.sched).free_node(id(job), NodeIdx(node as u32), Time(now * 1000));
        }
    }

    fn withdraw(&mut self, job: usize, _now: i64) {
        self.sched.dequeue(id(job));
    }

    fn block(&mut self, blocked: bool, _now: i64) {
        for n in 0..self.nodes {
            self.sched.set_usable(NodeIdx(n as u32), !blocked);
        }
    }

    fn run(&mut self, now: i64) -> Vec<(usize, Vec<Place>)> {
        let (mut starts, mut waiting) = (Vec::new(), Vec::new());
        if self.sched.is_stale() {
            self.sched
                .run(Time(now * 1000), usize::MAX, &mut starts, &mut waiting);
        }
        starts
            .into_iter()
            .map(|s| {
                let job = (s.job.0 - 1) as usize;
                let places: Vec<Place> = (s.alloc.nodes.iter())
                    .map(|n| Place {
                        node: n.node.idx(),
                        cores: n.cores.len() as u32,
                        mem_mb: n.mem_mb,
                        devices: (n.devices.iter())
                            .map(|d| (usize::from(d.device), d.units))
                            .collect(),
                    })
                    .collect();
                self.held
                    .insert(job, places.iter().map(|p| p.node).collect());
                (job, places)
            })
            .collect()
    }

    fn next_timer(&self, _now: i64) -> Option<i64> {
        None
    }
}
