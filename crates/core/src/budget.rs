//! Shared admission budgets for declared power and data rates. A job consumes
//! its total request once in each applicable domain. Several domains can cover
//! the same partition, for example a rack, its row and the facility.

use serde::{Deserialize, Serialize};

/// Reserved pool namespace. A command cannot directly modify these charges.
pub const PREFIX: &str = "purr.budget.";

const DIMENSIONS: [&str; 5] = [
    "watts",
    "io_mibps",
    "network_mbps",
    "metadata_ops",
    "nvme_mib",
];

/// Resource rates for the allocation as a whole. Zero means unspecified.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Demand {
    /// Declared power in watts.
    pub watts: u32,
    /// Shared storage bandwidth in MiB per second.
    pub io_mibps: u32,
    /// Network bandwidth in megabits per second.
    pub network_mbps: u32,
    /// Reserved metadata operations per second.
    #[serde(
        deserialize_with = "crate::format::since_4",
        skip_serializing_if = "crate::format::before_4"
    )]
    pub metadata_ops: u32,
    /// Reserved scratch storage, in MiB.
    #[serde(
        deserialize_with = "crate::format::since_4",
        skip_serializing_if = "crate::format::before_4"
    )]
    pub nvme_mib: u32,
}

impl Demand {
    const fn rates(self) -> [u32; DIMENSIONS.len()] {
        [
            self.watts,
            self.io_mibps,
            self.network_mbps,
            self.metadata_ops,
            self.nvme_mib,
        ]
    }
}

/// A set of partitions competing for the same finite resources.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Domain {
    /// Site name, stable through configuration reloads.
    pub name: String,
    /// Partitions sharing these limits.
    pub partitions: Vec<String>,
    /// Aggregate capacity. Zero leaves that dimension outside this domain.
    pub limit: Demand,
    /// Minimum charge, even when the request omits the dimension.
    pub floor: Demand,
}

impl Domain {
    /// One line of operator output. Floors have the same units as their limits.
    #[must_use]
    pub fn describe(&self) -> String {
        let mut text = format!("{} Partitions={}", self.name, self.partitions.join(","));
        for (i, key) in ["Watts", "IoMiBps", "NetworkMbps", "MetadataOps", "NvmeMiB"]
            .into_iter()
            .enumerate()
        {
            use std::fmt::Write as _;
            let limit = self.limit.rates()[i];
            if limit > 0 {
                let floor = self.floor.rates()[i];
                let _ = write!(text, " {key}={limit} Default{key}={floor}");
            }
        }
        text
    }

    fn key(&self, index: usize) -> String {
        format!("{PREFIX}{}.{}", self.name, DIMENSIONS[index])
    }

    /// Capacities used by the scheduler and operator queries, in the same order.
    pub fn capacities(&self) -> impl Iterator<Item = (String, u32)> + '_ {
        self.limit
            .rates()
            .into_iter()
            .enumerate()
            .filter(|(_, n)| *n != 0)
            .map(|(i, n)| (self.key(i), n))
    }
}

/// Minimum viable charge for a single dimension under this site's floor.
/// See `PurrProofs.Budget`. The planner separately checks other jobs over time.
#[must_use]
pub fn charge(limit: u32, floor: u32, requested: u32) -> Option<u32> {
    let amount = floor.max(requested);
    (amount <= limit).then_some(amount)
}

/// Reprice surviving allocations before rebuilding the scheduler. Preserve
/// software licences. Debt from a lowered limit prevents further admission.
pub(crate) fn rebind(
    domains: &[Domain],
    partition: &str,
    demand: Demand,
    held: &[(String, u32)],
) -> Vec<(String, u32)> {
    let mut rebound: Vec<_> = held
        .iter()
        .filter(|(name, _)| !name.starts_with(PREFIX) || crate::equipment::pooled(name))
        .cloned()
        .collect();
    for d in domains
        .iter()
        .filter(|d| d.partitions.iter().any(|p| p == partition))
    {
        for (i, cap) in d.limit.rates().into_iter().enumerate() {
            let amount = demand.rates()[i].max(d.floor.rates()[i]);
            if cap != 0 && amount != 0 {
                rebound.push((d.key(i), amount));
            }
        }
    }
    rebound
}

/// Every requested dimension must be bounded somewhere in this partition.
/// Reject a request that cannot fit on its own even if ordinary licences are
/// allowed to wait for a future configuration.
pub(crate) fn charges(
    domains: &[Domain],
    partition: &str,
    demand: Demand,
) -> Result<Vec<(String, u32)>, String> {
    let mut charged = Vec::new();
    let mut covered = [false; DIMENSIONS.len()];
    let ask = demand.rates();
    for d in domains
        .iter()
        .filter(|d| d.partitions.iter().any(|p| p == partition))
    {
        for (i, limit) in d.limit.rates().into_iter().enumerate() {
            if limit == 0 {
                continue;
            }
            covered[i] = true;
            let floor = d.floor.rates()[i];
            let Some(charge) = charge(limit, floor, ask[i]) else {
                return Err(format!(
                    "{} exceeds the {} budget of {} in {}",
                    ask[i].max(floor),
                    DIMENSIONS[i],
                    limit,
                    d.name
                ));
            };
            if charge > 0 {
                charged.push((d.key(i), charge));
            }
        }
    }
    for (i, rate) in ask.into_iter().enumerate() {
        if rate != 0 && !covered[i] {
            return Err(format!(
                "no {} budget covers partition {partition}",
                DIMENSIONS[i]
            ));
        }
    }
    Ok(charged)
}
