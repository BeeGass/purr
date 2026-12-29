//! What a job asks for and what it holds: counts, memory, generic resources and the TRES
//! strings that name them.

use std::collections::BTreeMap;

use purr_core::ids::GresIdx;
use purr_core::job::{Alloc, Job};
use purr_core::license;
use purr_core::spec::{MemReq, Per};

use super::Facts;
use crate::text;

/// Socket, core or thread minimum for text job listings.
#[must_use]
pub fn dimension(n: u16) -> String {
    if n == 0 { "*".into() } else { n.to_string() }
}

/// The three configured topology minima separated as in `squeue -o %z`.
#[must_use]
pub fn topology(job: &Job) -> String {
    let m = job.spec.res.node_minimum();
    format!(
        "{}:{}:{}",
        dimension(m.sockets),
        dimension(m.cores),
        dimension(m.threads)
    )
}

/// `gres/gpu:1,gres/shard:4`: what was asked for per node, task or job.
#[must_use]
pub fn gres_per(job: &Job, per: Per) -> String {
    let sockets = job
        .spec
        .res
        .socket_placement()
        .is_some_and(|s| s.gpu_sockets > 0);
    let asked = job
        .spec
        .res
        .gres
        .iter()
        .filter(|g| g.per == per && !(sockets && per == Per::Node && g.kind == "gpu"));
    let each = asked.map(|g| match &g.model {
        Some(model) => format!("gres/{}:{model}:{}", g.kind, g.count),
        None => format!("gres/{}:{}", g.kind, g.count),
    });
    each.collect::<Vec<_>>().join(",")
}

/// `TresPerTask`: CPUs and generic resources given for each task.
#[must_use]
pub fn tres_per_task(job: &Job) -> String {
    let cpus = job.spec.res.cpus_per_task.map(|n| format!("cpu={n}"));
    let gres = Some(gres_per(job, Per::Task)).filter(|g| !g.is_empty());
    cpus.into_iter().chain(gres).collect::<Vec<_>>().join(",")
}

/// What a job asked for, with what it will get where it gave no figure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Asked {
    /// Nodes, at least.
    pub nodes: u32,
    /// Tasks.
    pub tasks: u32,
    /// Hardware threads for each task.
    pub cpus_per_task: u32,
    /// Hardware threads in all.
    pub cpus: u32,
    /// The fewest of them on one node.
    pub node_cpus: u32,
    /// Memory per node or per CPU, after defaults.
    pub mem: Option<MemReq>,
}

/// Trackable resources, as Slurm's TRES strings name them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tres {
    /// Hardware threads.
    pub cpu: u64,
    /// Memory in MB.
    pub mem_mb: u64,
    /// Nodes.
    pub node: u64,
    /// `gres/...` and `license/...` entries.
    pub gres: BTreeMap<String, u64>,
}

impl Tres {
    /// The entries that are not zero, in the order of Slurm's TRES numbers. Billing counts
    /// CPUs, the default weighting.
    #[must_use]
    pub fn entries(&self, node: bool, billing: bool) -> Vec<(&str, u64)> {
        let mut list = vec![("cpu", self.cpu), ("mem", self.mem_mb)];
        if node {
            list.push(("node", self.node));
        }
        if billing {
            list.push(("billing", self.cpu));
        }
        list.extend(self.gres.iter().map(|(k, v)| (k.as_str(), *v)));
        list.retain(|(_, v)| *v > 0);
        list
    }

    fn join(list: &[(&str, u64)], mem: impl Fn(u64) -> String) -> String {
        let each = list.iter().map(|(name, v)| match *name {
            "mem" => format!("mem={}", mem(*v)),
            name => format!("{name}={v}"),
        });
        each.collect::<Vec<_>>().join(",")
    }

    /// `cpu=8,mem=8G,node=1,billing=8,gres/gpu=1`, as scontrol and squeue print it.
    #[must_use]
    pub fn listing(&self, node: bool, billing: bool) -> String {
        Self::join(&self.entries(node, billing), text::mem)
    }

    /// The same sorted by name, which is sacct's order, with memory written by `mem`.
    #[must_use]
    pub fn sorted(&self, billing: bool, mem: impl Fn(u64) -> String) -> String {
        let mut list = self.entries(true, billing);
        list.sort_unstable_by_key(|(name, _)| *name);
        Self::join(&list, mem)
    }
}

/// Adds `license/...` for what a job asks for.
fn add_licenses(tres: &mut BTreeMap<String, u64>, job: &Job) {
    let asked = job.spec.res.licenses().and_then(license::parse);
    for (name, n) in asked.iter().flat_map(|l| &l.items) {
        *tres.entry(format!("license/{name}")).or_default() += u64::from(*n);
    }
}

/// Resources of this kind are shares of a device, so their number is a sum of shares.
fn is_share(name: &str) -> bool {
    matches!(name, "shard" | "mps")
}

impl<'a> Facts<'a> {
    /// The memory a job gets if it does not say.
    fn default_memory(&self, job: &Job) -> Option<MemReq> {
        let config = self.config?;
        let name = self.view.names.partitions.get(job.parts.first()?.idx())?;
        let partition = config.partitions.iter().find(|p| p.name == *name);
        partition.and_then(|p| p.def_mem).or(config.params.def_mem)
    }

    /// What a job asked for.
    #[must_use]
    pub fn asked(&self, job: &Job) -> Asked {
        let res = &job.spec.res;
        let cpus_per_task = res.cpus_per_task.unwrap_or(1).max(1);
        let least = res.min_nodes.max(1);
        let each = res.ntasks_per_node.unwrap_or(1).max(1);
        let tasks = res
            .ntasks
            .unwrap_or_else(|| least.saturating_mul(each))
            .max(1);
        let nodes = match res.ntasks_per_node {
            Some(n) if n > 0 => least.max(tasks.div_ceil(n)),
            _ => least,
        };
        let gpu_cpus = res.gpu_cpus(u64::from(nodes), u64::from(tasks));
        let cpus = tasks
            .saturating_mul(cpus_per_task)
            .max(nodes)
            .max(nodes.saturating_mul(res.min_cpus()))
            .max(u32::try_from(gpu_cpus).unwrap_or(u32::MAX));
        let node_cpus = res
            .ntasks_per_node
            .unwrap_or(1)
            .max(1)
            .saturating_mul(cpus_per_task)
            .max(res.min_cpus())
            .max(u32::try_from(gpu_cpus.div_ceil(u64::from(nodes))).unwrap_or(u32::MAX));
        Asked {
            nodes,
            tasks,
            cpus_per_task,
            cpus,
            node_cpus,
            mem: res.mem.or_else(|| self.default_memory(job)),
        }
    }

    /// Hardware threads a job holds, or asks for.
    #[must_use]
    pub fn cpus(&self, job: &Job) -> u32 {
        job.alloc
            .as_ref()
            .map_or_else(|| self.asked(job).cpus, |a| a.cpus())
    }

    /// Nodes a job holds, or asks for.
    #[must_use]
    pub fn nodes(&self, job: &Job) -> u32 {
        let held = job.alloc.as_ref().map(|a| a.nodes.len() as u32);
        held.unwrap_or_else(|| self.asked(job).nodes)
    }

    /// Tasks of a job.
    #[must_use]
    pub fn tasks(&self, job: &Job) -> u32 {
        job.alloc
            .as_ref()
            .map_or_else(|| self.asked(job).tasks, |a| a.tasks())
    }

    /// `MinMemoryCPU` (true) or `MinMemoryNode` in MB; zero stands for all of a node.
    #[must_use]
    pub fn min_memory(&self, job: &Job) -> (bool, u64) {
        match self.asked(job).mem {
            Some(MemReq::PerCpu(m)) => (true, m),
            Some(MemReq::PerNode(m) | MemReq::PerGpu(m)) => (false, m),
            Some(MemReq::WholeNode) => (false, 0),
            None => {
                let held = job.alloc.as_ref().and_then(|a| a.nodes.first());
                (false, held.map_or(0, |n| n.mem_mb))
            }
        }
    }

    fn gres_name(&self, kind: GresIdx) -> &'a str {
        let names = &self.view.names.gres;
        names
            .get(usize::from(kind.0))
            .map_or("unknown", String::as_str)
    }

    /// What an allocation holds.
    #[must_use]
    pub fn held(&self, alloc: &Alloc) -> Tres {
        let mut tres = Tres {
            cpu: alloc.cpus().into(),
            mem_mb: alloc.mem_mb(),
            node: alloc.nodes.len() as u64,
            gres: BTreeMap::new(),
        };
        let mut add = |name: &str, n: u32| {
            *tres.gres.entry(format!("gres/{name}")).or_default() += u64::from(n);
        };
        for node in &alloc.nodes {
            for device in &node.devices {
                let name = self.gres_name(device.kind);
                add(name, if is_share(name) { device.units } else { 1 });
            }
            for c in &node.counts {
                add(self.gres_name(c.kind), c.units);
            }
        }
        for (name, n) in &alloc.licenses {
            *tres.gres.entry(format!("license/{name}")).or_default() += u64::from(*n);
        }
        tres
    }

    /// `ReqTRES`: what was asked for. Once a job holds resources the memory and generic
    /// resources are what it was given.
    #[must_use]
    pub fn requested(&self, job: &Job) -> Tres {
        let asked = self.asked(job);
        if let Some(alloc) = &job.alloc {
            let cpu = asked.cpus.into();
            let mut tres = Tres {
                cpu,
                ..self.held(alloc)
            };
            // All that was asked for, also where one of several would do.
            tres.gres.retain(|name, _| !name.starts_with("license/"));
            add_licenses(&mut tres.gres, job);
            return tres;
        }
        let mut gres = BTreeMap::new();
        for g in &job.spec.res.gres {
            let times = match g.per {
                Per::Node => asked.nodes,
                Per::Task => asked.tasks,
                Per::Job => 1,
            };
            let count = u64::from(g.count) * u64::from(times);
            *gres.entry(format!("gres/{}", g.kind)).or_default() += count;
            if let Some(model) = &g.model {
                *gres.entry(format!("gres/{}:{model}", g.kind)).or_default() += count;
            }
        }
        add_licenses(&mut gres, job);
        let devices = gres.get("gres/gpu").copied().unwrap_or(1);
        let node_mem = || {
            let nodes = self.config.map(|c| &c.nodes[..]).unwrap_or_default();
            nodes.iter().map(|n| n.mem_mb).min().unwrap_or(0)
        };
        let (each, times) = match asked.mem {
            Some(MemReq::PerNode(m)) => (m, asked.nodes.into()),
            Some(MemReq::PerCpu(m)) => (m, asked.cpus.into()),
            Some(MemReq::PerGpu(m)) => (m, devices),
            Some(MemReq::WholeNode) | None => (node_mem(), asked.nodes.into()),
        };
        Tres {
            cpu: asked.cpus.into(),
            mem_mb: each.saturating_mul(times),
            node: asked.nodes.into(),
            gres,
        }
    }
}
