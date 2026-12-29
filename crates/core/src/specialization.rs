//! Physical core and logical thread reservations. Abstract CPU numbering
//! is package-major, then core, then sibling. The node maps these positions
//! to kernel IDs after checking its own permitted topology.

use crate::bits::BitSet;
use crate::cluster::{NodeConfig, Params, SelectBy};
use crate::job::NodeAlloc;
use serde::{Deserialize, Serialize};

/// Explicit requests imply an exclusive allocation, including zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Request {
    /// Whole cores and every one of their SMT siblings.
    Cores(u32),
    /// Individual logical processors.
    Threads(u32),
}

impl Request {
    /// Option value without the unit.
    #[must_use]
    pub const fn count(self) -> u32 {
        match self {
            Self::Cores(n) | Self::Threads(n) => n,
        }
    }
    /// Field used for job display and pending changes.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Cores(_) => "CoreSpec",
            Self::Threads(_) => "ThreadSpec",
        }
    }
}

/// Physical core at position `rank` in the default reservation order.
/// Walk across packages at one core depth before moving to the next.
#[must_use]
pub fn core_at(sockets: u16, width: u16, first: bool, rank: u32) -> Option<u32> {
    let (s, w) = (u32::from(sockets), u32::from(width));
    if rank >= s * w {
        return None;
    }
    let id = rank % s * w + rank / s;
    Some(if first { id } else { s * w - 1 - id })
}

/// Application processors and job charge. Core reservations exclude their
/// CPUs from both counts. Thread reservations affect application access and
/// leave billing intact. A site-reserved CPU never increases the job charge.
#[must_use]
pub fn counts(total: u32, threads: u32, site: u32, request: Request) -> Option<(u32, u32)> {
    if threads == 0 || !total.is_multiple_of(threads) {
        return None;
    }
    let regular = total.checked_sub(site.checked_mul(threads)?)?;
    let kept = match request {
        Request::Cores(n) => n.checked_mul(threads)?,
        Request::Threads(n) => n,
    };
    let usable = total.checked_sub(kept)?;
    if regular == 0 || usable == 0 {
        return None;
    }
    let billed = match request {
        Request::Cores(_) => regular.min(usable),
        Request::Threads(_) => regular,
    };
    Some((usable, billed))
}

/// The same resolved policy is supplied to the scheduler and to the node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Policy {
    /// Sockets, cores per socket and threads per core.
    pub geometry: [u16; 3],
    /// Physical core indices in order of preference for system work.
    pub site: Vec<u32>,
    /// Allow explicit job-level specializations.
    pub allow: bool,
    /// Start from low core indices rather than high indices.
    pub first: bool,
}

impl Policy {
    /// None for a machine with no specialized resources and no override.
    #[must_use]
    pub fn for_node(node: &NodeConfig, params: &Params) -> Option<Self> {
        (params.allow_spec_resources_usage || !node.specialized.is_empty()).then(|| Self {
            geometry: [node.sockets, node.cores_per_socket, node.threads_per_core],
            site: node.specialized.clone(),
            allow: params.allow_spec_resources_usage,
            first: params.spec_cores_first,
        })
    }

    fn dimensions(&self) -> Option<(u32, u32, u32)> {
        let [s, w, t] = self.geometry.map(u32::from);
        let cores = s * w;
        let total = cores.checked_mul(t)?;
        if total == 0 || total > 65_536 || self.site.len() >= cores as usize {
            return None;
        }
        Some((cores, t, total))
    }

    /// Physical cores of the ordinary schedulable pool translated to the
    /// units chosen by SelectTypeParameters. Preserve all sparse positions.
    #[must_use]
    pub fn available(&self, select: SelectBy) -> Option<BitSet> {
        let (cores, threads, _) = self.dimensions()?;
        let width = if select == SelectBy::Core { 1 } else { threads };
        let mut set = BitSet::first((cores * width) as usize);
        for &index in &self.site {
            if index >= cores || !set.contains((index * width) as usize) {
                return None;
            }
            for cpu in index * width..(index + 1) * width {
                set.remove(cpu as usize);
            }
        }
        Some(set)
    }

    /// Exact application CPU positions and CPU charge for an explicit
    /// request. Use site-listed cores before adding any further reservation.
    #[must_use]
    pub fn grant(&self, request: Request) -> Option<(BitSet, u32)> {
        if !self.allow {
            return None;
        }
        let (cores, threads, total) = self.dimensions()?;
        let (usable, billed) = counts(total, threads, self.site.len() as u32, request)?;
        let remaining = self.available(SelectBy::Core)?;
        let mut application = BitSet::first(total as usize);
        let mut left = total - usable;
        let [s, w, _] = self.geometry;
        let ordered = (0..cores)
            .filter_map(|rank| core_at(s, w, self.first, rank))
            .filter(|c| remaining.contains(*c as usize));
        // Preserve explicit list order on both sides of the site threshold.
        // Thread requests remove one high sibling per core in each round.
        for tier in [&self.site[..], &ordered.collect::<Vec<_>>()[..]] {
            match request {
                Request::Cores(_) => {
                    for &core in tier {
                        if left == 0 {
                            break;
                        }
                        for cpu in core * threads..(core + 1) * threads {
                            application.remove(cpu as usize);
                        }
                        left -= threads;
                    }
                }
                Request::Threads(_) => {
                    for lane in (0..threads).rev() {
                        if left == 0 {
                            break;
                        }
                        for &core in tier {
                            if left == 0 {
                                break;
                            }
                            application.remove((core * threads + lane) as usize);
                            left -= 1;
                        }
                    }
                }
            }
        }
        (left == 0 && application.len() == usable as usize).then_some((application, billed))
    }

    /// Verify the scheduler's footprint and application mask independently
    /// from the transmitted allocation, including the ordinary site default.
    #[must_use]
    pub fn accepts(&self, select: SelectBy, request: Option<Request>, node: &NodeAlloc) -> bool {
        let Some(available) = self.available(select) else {
            return false;
        };
        if let Some(request) = request {
            return available == node.cores
                && self.grant(request).is_some_and(|(mask, billed)| {
                    node.application.as_ref() == Some(&mask) && node.cpus == billed
                });
        }
        let per = if select == SelectBy::Core {
            usize::from(self.geometry[2])
        } else {
            1
        };
        node.application.is_none()
            && !node.cores.is_empty()
            && node.cores.common(&available) == node.cores.len()
            && node.cpus as usize == node.cores.len() * per
    }

    /// Demand, including CPU and per-GPU floors, must fit the application
    /// rather than the larger allocation held for exclusivity.
    pub(crate) fn fits(
        &self,
        request: Request,
        tasks: u32,
        per_task: u32,
        floor: u32,
        one: bool,
        physical: bool,
    ) -> bool {
        let Some((_, threads, total)) = self.dimensions() else {
            return false;
        };
        let Some((usable, _)) = counts(total, threads, self.site.len() as u32, request) else {
            return false;
        };
        if !self.allow
            || u64::from(tasks) * u64::from(per_task) > u64::from(usable)
            || floor > usable
        {
            return false;
        }
        if !one && !physical {
            return true;
        }
        let Some((available, _)) = self.grant(request) else {
            return false;
        };
        let mut counts = vec![0u32; (total / threads) as usize];
        for position in available.iter() {
            counts[position / threads as usize] += 1;
        }
        if one {
            let different = counts.iter().filter(|&&n| n > 0).count() as u32;
            return different >= floor.max(tasks.saturating_mul(per_task));
        }
        // Only whole cores can be promised to distinct tasks by this policy.
        counts.iter().filter(|&&n| n == threads).count() as u32
            >= tasks.saturating_mul(per_task.div_ceil(threads))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn specialization_orders_every_core_once_and_counts_every_small_override() {
        for s in 1..=3 {
            for w in 1..=5 {
                for t in 1..=4 {
                    for first in [false, true] {
                        let cores = u32::from(s) * u32::from(w);
                        let threads = u32::from(t);
                        let total = cores * threads;
                        let mut order = Vec::new();
                        for depth in 0..u32::from(w) {
                            for socket in 0..u32::from(s) {
                                let id = socket * u32::from(w) + depth;
                                order.push(if first { id } else { cores - 1 - id });
                            }
                        }
                        assert!(core_at(s, w, first, cores).is_none());
                        for (rank, id) in order.iter().enumerate() {
                            assert_eq!(core_at(s, w, first, rank as u32), Some(*id));
                        }
                        for reserved in 0..cores {
                            let policy = Policy {
                                geometry: [s, w, t],
                                site: order[..reserved as usize].to_vec(),
                                allow: true,
                                first,
                            };
                            for n in 0..=total + 1 {
                                for request in [Request::Cores(n), Request::Threads(n)] {
                                    let excluded = match request {
                                        Request::Cores(c) => c * threads,
                                        Request::Threads(c) => c,
                                    };
                                    let actual = policy.grant(request);
                                    assert_eq!(actual.is_some(), excluded < total);
                                    let Some((mask, billed)) = actual else {
                                        continue;
                                    };
                                    assert_eq!(mask.len() as u32, total - excluded);
                                    assert!(mask.iter().all(|i| i < total as usize));
                                    let site_usable = (cores - reserved) * threads;
                                    let expected = if matches!(request, Request::Threads(_)) {
                                        site_usable
                                    } else {
                                        site_usable.min(total - excluded)
                                    };
                                    assert_eq!(billed, expected);
                                    if matches!(request, Request::Cores(_)) {
                                        let covered = order
                                            .iter()
                                            .take(n as usize)
                                            .flat_map(|c| c * threads..(c + 1) * threads);
                                        assert!(
                                            covered.into_iter().all(|i| !mask.contains(i as usize))
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
