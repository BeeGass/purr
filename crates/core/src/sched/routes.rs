//! Soft placement preferences. Each active job contributes its link demand
//! once on each ancestor switch, until the last endpoint there is released.
//! Hard domain budgets are independently checked by the licence ledger.

use std::collections::{BTreeMap, BTreeSet};

use super::{Scheduler, shape::Shape};
use crate::ids::{JobId, NodeIdx};
use crate::job::Alloc;
use crate::pressure::{self, Sample};
use crate::topology::Topology;

#[derive(Clone, Debug, Default)]
struct Path {
    units: Vec<usize>,
    sample: Option<Sample>,
}

#[derive(Clone, Debug, Default)]
struct Switch {
    capacity: u32,
    level: u32,
    reserved: u64,
    measured: u64,
    watts: u64,
    active: BTreeMap<JobId, (u32, u32)>,
}

#[derive(Clone, Debug)]
pub(super) struct Routes {
    paths: Vec<Path>,
    switches: Vec<Switch>,
    charged: BTreeSet<(JobId, NodeIdx)>,
    metered: bool,
}

impl Routes {
    pub(super) fn new(
        topology: &Topology,
        count: usize,
        index: &dyn Fn(&str) -> Option<NodeIdx>,
        metered: bool,
    ) -> Self {
        let mut paths = vec![Path::default(); count];
        let mut switches = Vec::new();
        for unit in &topology.units {
            let i = switches.len();
            switches.push(Switch {
                capacity: unit.link_speed,
                level: unit.level,
                ..Switch::default()
            });
            for name in &unit.nodes {
                if let Some(n) = index(name).and_then(|n| paths.get_mut(n.idx())) {
                    n.units.push(i);
                }
            }
        }
        for p in &mut paths {
            p.units.sort_unstable();
            p.units.dedup();
        }
        Self {
            paths,
            switches,
            charged: BTreeSet::new(),
            metered,
        }
    }

    pub(super) fn add(&mut self, job: JobId, alloc: &Alloc) {
        // Overlapping budget domains reserve the same demand, not separate
        // traffic. Use the largest applicable floor or request on this path.
        let mbps = alloc
            .licenses
            .iter()
            .filter(|(name, _)| {
                name.starts_with(crate::budget::PREFIX) && name.ends_with(".network_mbps")
            })
            .map(|(_, count)| *count)
            .max()
            .unwrap_or(0);
        if mbps == 0 {
            return;
        }
        for a in &alloc.nodes {
            if !self.charged.insert((job, a.node)) {
                continue;
            }
            for &i in &self.paths[a.node.idx()].units {
                let s = &mut self.switches[i];
                let entry = s.active.entry(job).or_insert((0, mbps));
                if entry.0 == 0 {
                    s.reserved += u64::from(mbps);
                }
                entry.0 += 1;
            }
        }
    }

    pub(super) fn release(&mut self, job: JobId, node: NodeIdx) {
        if !self.charged.remove(&(job, node)) {
            return;
        }
        for &i in &self.paths[node.idx()].units {
            let s = &mut self.switches[i];
            if let Some((refs, mbps)) = s.active.get_mut(&job) {
                *refs -= 1;
                if *refs == 0 {
                    s.reserved -= u64::from(*mbps);
                    s.active.remove(&job);
                }
            }
        }
    }

    fn sample(&mut self, node: NodeIdx, new: Option<Sample>) -> bool {
        let Some(p) = self.paths.get_mut(node.idx()) else {
            return false;
        };
        if p.sample == new {
            return false;
        }
        for &i in &p.units {
            let link = &mut self.switches[i];
            if let Some(old) = &p.sample {
                link.measured -= u64::from(old.mbps);
                link.watts -= u64::from(old.watts);
            }
            if let Some(current) = &new {
                link.measured += u64::from(current.mbps);
                link.watts += u64::from(current.watts);
            }
        }
        p.sample = new;
        true
    }
}

impl Scheduler {
    pub(crate) fn placement_sample(&mut self, node: NodeIdx, sample: Option<Sample>) {
        if self.routes.as_mut().is_some_and(|r| r.sample(node, sample)) {
            self.reconsider();
        }
    }

    pub(super) fn route_cost(&self, shape: &Shape, node: NodeIdx) -> u32 {
        let dataset = shape.dataset.as_deref();
        if dataset.is_none() && self.routes.is_none() {
            return 0;
        }
        let mut miss = dataset.is_some_and(|tag| {
            !self.nodes[node.idx()]
                .features
                .iter()
                .any(|f| f.strip_prefix("data_") == Some(tag))
        });
        let Some(routes) = &self.routes else {
            return pressure::cost(miss, 0, 0, None);
        };
        let path = &routes.paths[node.idx()];
        let local = path.sample.as_ref();
        if let (Some(sample), Some(tag)) = (local, dataset) {
            miss &= !sample.datasets.iter().any(|s| s == tag);
        }
        let mut rack = local.map_or(0, |s| u64::from(s.watts));
        let mut busy = 0;
        for &i in &path.units {
            let s = &routes.switches[i];
            busy = busy.max(pressure::per_mille(s.reserved, s.measured, s.capacity));
            if s.level == 0 {
                rack = rack.max(s.watts);
            }
        }
        // Missing sensors must not make a node appear cooler than every
        // measured node. Preserve feasibility when a site meter is offline.
        let unknown = if routes.metered && local.is_none() {
            150_000
        } else {
            0
        };
        pressure::cost(miss, busy, rack, local) + unknown
    }
}
