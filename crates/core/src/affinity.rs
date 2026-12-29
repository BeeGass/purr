//! Physical device placement evidence from a node. Unknown distances are
//! distinct from zero distances. PCI identity always uses the complete path,
//! independent of device enumeration or CUDA's remapped indices.

use std::cmp::Reverse;
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::bits::BitSet;

#[cfg(test)]
mod tests;

/// PCI ancestry of a GPU or RDMA adapter.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Endpoint {
    /// Kernel NUMA domain, absent when the kernel reports -1.
    pub numa: Option<u32>,
    /// Host bridge name, for example pci0000:00.
    pub root: Option<String>,
    /// PCI functions from the host bridge to the endpoint, in order.
    pub path: Vec<String>,
    /// Upstream switch ports on the path. Absent if any bridge's PCIe type
    /// could not be established. An empty list means a known direct path.
    pub switches: Option<Vec<String>>,
}

/// Supported RDMA transports on an active port.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Transport {
    /// An active InfiniBand link.
    InfiniBand,
    /// Ethernet with an assigned RoCE GID.
    Roce,
}

impl Transport {
    /// Name for reports and the task environment.
    pub const fn name(self) -> &'static str {
        match self {
            Self::InfiniBand => "infiniband",
            Self::Roce => "roce",
        }
    }
}

/// One usable host-channel adapter port.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hca {
    /// Verbs device name.
    pub name: String,
    /// Port number, starting at one.
    pub port: u16,
    /// Link layer and RDMA transport.
    pub transport: Transport,
    /// Attachment of the adapter.
    pub endpoint: Endpoint,
    /// Physical core positions local to the adapter, if known.
    pub cores: BitSet,
}

impl Hca {
    /// Exact verbs device and port.
    pub fn id(&self) -> String {
        format!("{}:{}", self.name, self.port)
    }
}

/// PCI topology of a node. MIG files point to the physical card's endpoint.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IoTopology {
    /// GPU endpoints keyed by device file.
    pub gpus: BTreeMap<String, Endpoint>,
    /// Active, identified RDMA ports.
    pub ports: Vec<Hca>,
}

/// A route inferred from two known locations in the PCI tree.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Distance {
    /// Whether the endpoints have the same known NUMA node.
    pub same_numa: Option<bool>,
    /// Whether the path goes through a host bridge.
    pub via_host: Option<bool>,
    /// Exact switch count when both paths provide PCIe port types.
    pub switches: Option<u16>,
    /// Number of edges in the kernel PCI tree up to the common ancestor
    /// and down to the other endpoint. Unknown between distinct roots.
    pub edges: Option<u16>,
}

fn common(a: &[String], b: &[String]) -> usize {
    a.iter().zip(b).take_while(|(a, b)| a == b).count()
}

/// Tree distance via the lowest common ancestor. A common switch on the
/// route is traversed once. An identical physical endpoint needs no hop.
pub fn tree_distance(left: usize, right: usize, shared: usize, count_common: bool) -> Option<u16> {
    let unique = left
        .checked_sub(shared)?
        .checked_add(right.checked_sub(shared)?)?;
    let count = unique.checked_add(usize::from(count_common && shared != 0))?;
    count.try_into().ok()
}

impl Endpoint {
    /// A topology observation, without an invented cross-socket hop count.
    pub fn distance(&self, other: &Self) -> Distance {
        let mut d = Distance {
            same_numa: self.numa.zip(other.numa).map(|(a, b)| a == b),
            ..Distance::default()
        };
        if self.path.is_empty()
            || other.path.is_empty()
            || self.root.is_none()
            || other.root.is_none()
        {
            return d;
        }
        if self.root != other.root {
            d.via_host = Some(true);
            return d;
        }
        let shared = common(&self.path, &other.path);
        d.via_host = Some(shared == 0);
        d.edges = tree_distance(self.path.len(), other.path.len(), shared, false);
        d.switches = if self.path == other.path {
            Some(0)
        } else if let (Some(a), Some(b)) = (&self.switches, &other.switches) {
            tree_distance(a.len(), b.len(), common(a, b), true)
        } else {
            None
        };
        d
    }
}

/// Additive lexicographic route cost. Zero values are good. Unsupported
/// fields cannot make a measured path look artificially short.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Cost {
    missing: u32,
    remote: u32,
    unknown_numa: u32,
    host: u32,
    unknown_switches: u32,
    switches: u32,
    unknown_edges: u32,
    edges: u32,
}

impl Distance {
    /// True if at least one comparable physical observation is available.
    pub const fn known(self) -> bool {
        self.same_numa.is_some() || self.via_host.is_some()
    }

    /// Sort by known location, NUMA locality, shared branch, then switches and edges.
    pub fn cost(self) -> Cost {
        Cost {
            missing: u32::from(!self.known()),
            remote: u32::from(self.same_numa == Some(false)),
            unknown_numa: u32::from(self.same_numa.is_none()),
            host: match self.via_host {
                Some(false) => 0,
                Some(true) => 1,
                None => 2,
            },
            unknown_switches: u32::from(self.switches.is_none()),
            switches: u32::from(self.switches.unwrap_or(0)),
            unknown_edges: u32::from(self.edges.is_none()),
            edges: u32::from(self.edges.unwrap_or(0)),
        }
    }
}

impl Cost {
    /// Total cost of all routes under consideration, saturating for very large inputs.
    #[must_use]
    pub const fn plus(self, b: Self) -> Self {
        Self {
            missing: self.missing.saturating_add(b.missing),
            remote: self.remote.saturating_add(b.remote),
            unknown_numa: self.unknown_numa.saturating_add(b.unknown_numa),
            host: self.host.saturating_add(b.host),
            unknown_switches: self.unknown_switches.saturating_add(b.unknown_switches),
            switches: self.switches.saturating_add(b.switches),
            unknown_edges: self.unknown_edges.saturating_add(b.unknown_edges),
            edges: self.edges.saturating_add(b.edges),
        }
    }
}

impl IoTopology {
    /// Among allowed ports, minimize total route cost to the task's selected GPUs.
    /// Break ties by shared CPU count, then stable HCA name and port number.
    /// With no usable GPU evidence, CPU evidence is required to select a port.
    pub fn nearest(
        &self,
        files: &[&str],
        cores: &BitSet,
        allowed: impl Fn(&Hca) -> bool,
    ) -> Option<&Hca> {
        let candidate = |port: &Hca| {
            if !allowed(port) {
                return None;
            }
            let mut known = false;
            let mut cost = Cost::default();
            for file in files {
                let route = self
                    .gpus
                    .get(*file)
                    .map(|gpu| gpu.distance(&port.endpoint))
                    .unwrap_or_default();
                known |= route.known();
                cost = cost.plus(route.cost());
            }
            let common = port.cores.common(cores);
            let cpu_known = !cores.is_empty() && !port.cores.is_empty();
            (known || cpu_known).then_some((cost, !cpu_known, Reverse(common)))
        };
        self.ports
            .iter()
            .filter_map(|p| Some((candidate(p)?, p)))
            .min_by_key(|(cost, p)| (*cost, &p.name, p.port))
            .map(|(_, p)| p)
    }
}
