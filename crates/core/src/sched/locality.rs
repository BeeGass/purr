//! Which of several devices that would all do a job gets: devices close to each other, with
//! free cores next to them. The same measured locality breaks ties among
//! otherwise equivalent GPU nodes without changing admission.

use std::cmp::Reverse;

use crate::affinity::{Cost, Distance};
use crate::bits::BitSet;

/// Where a device sits.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Spot {
    /// The cores next to it; empty if unknown.
    pub cores: BitSet,
    /// How close each device of the node is, by position: the higher the closer. What is
    /// missing at the end is far away or unknown.
    pub links: Vec<u8>,
    /// Exact PCI paths, in configured device order.
    pub routes: Vec<Distance>,
    /// Route to a usable local RDMA port, when one was identified.
    pub hca: Option<Distance>,
    /// Physical core positions local to the selected RDMA port.
    pub hca_cores: BitSet,
}

/// Health, local CPU capacity, direct links, PCI and RDMA costs, then
/// legacy closeness and the connectivity lost to other jobs.
pub(super) type Quality = (usize, bool, Reverse<u32>, Cost, Cost, Reverse<u32>, u32);

impl Spot {
    fn link(&self, other: usize) -> u32 {
        self.links.get(other).copied().unwrap_or(0).into()
    }
}

/// The devices of a node, to choose from.
pub(super) struct Choice<'a> {
    pub(super) spots: &'a [Spot],
    /// Devices that heat or a power limit slows down.
    pub(super) slowed: &'a [bool],
    pub(super) free_cores: &'a BitSet,
    /// How many cores the job gets.
    pub(super) cores: u32,
}

impl Choice<'_> {
    fn direct(&self, from: usize, to: &[usize]) -> u32 {
        to.iter()
            .map(|other| self.link(from, *other).saturating_sub(2))
            .sum()
    }

    fn pci(&self, from: usize, to: &[usize]) -> Cost {
        let route = |&other: &usize| {
            self.spots
                .get(from)
                .and_then(|s| s.routes.get(other))
                .copied()
                .unwrap_or_default()
                .cost()
        };
        to.iter()
            .filter(|&&other| other != from)
            .map(route)
            .fold(Cost::default(), Cost::plus)
    }

    fn rdma(&self, index: usize) -> Cost {
        self.spots
            .get(index)
            .and_then(|s| s.hca)
            .unwrap_or_default()
            .cost()
    }
    fn link(&self, a: usize, b: usize) -> u32 {
        self.spots.get(a).map_or(0, |s| s.link(b))
    }

    fn links(&self, from: usize, to: &[usize]) -> u32 {
        to.iter().map(|other| self.link(from, *other)).sum()
    }

    fn is_slowed(&self, device: usize) -> bool {
        self.slowed.get(device).copied().unwrap_or(false)
    }

    /// True if there are not enough free cores next to these devices.
    fn is_crowded(&self, devices: &[usize]) -> bool {
        let mut near = BitSet::new();
        for spot in devices.iter().filter_map(|d| self.spots.get(*d)) {
            near.union_with(&spot.cores);
        }
        near.common(self.free_cores) < self.cores as usize
    }

    /// Chooses `count` of the `free` devices: none that is slowed down if possible, then
    /// some with cores next to them, then the closest ones, and then those that leave close
    /// ones for others. If all are the same, the first.
    pub(super) fn pick(&self, free: &[usize], count: usize) -> Vec<usize> {
        if count >= free.len() || (self.spots.is_empty() && self.slowed.is_empty()) {
            return free.iter().copied().take(count).collect();
        }
        let grown_from = |seed: usize| {
            let mut chosen = vec![seed];
            while chosen.len() < count {
                let rest = free.iter().copied().filter(|d| !chosen.contains(d));
                let next = rest.min_by_key(|d| {
                    (
                        self.is_slowed(*d),
                        Reverse(self.direct(*d, &chosen)),
                        self.pci(*d, &chosen),
                        self.rdma(*d),
                        Reverse(self.links(*d, &chosen)),
                        self.links(*d, free),
                    )
                });
                chosen.extend(next);
            }
            chosen.sort_unstable();
            chosen
        };
        let sets = free.iter().map(|seed| grown_from(*seed));
        sets.min_by_key(|set| self.badness(set, free))
            .unwrap_or_default()
    }

    /// What speaks against choosing some devices, if these are `free`; the smaller the better.
    pub(super) fn badness(&self, chosen: &[usize], free: &[usize]) -> Quality {
        let slowed = chosen.iter().filter(|d| self.is_slowed(**d)).count();
        let within: u32 = chosen.iter().map(|d| self.links(*d, chosen)).sum();
        let to_all: u32 = chosen.iter().map(|d| self.links(*d, free)).sum();
        let left_alone = to_all.saturating_sub(within);
        let direct = chosen.iter().map(|d| self.direct(*d, chosen)).sum();
        let pci = chosen
            .iter()
            .map(|d| self.pci(*d, chosen))
            .fold(Cost::default(), Cost::plus);
        let network = chosen
            .iter()
            .map(|d| self.rdma(*d))
            .fold(Cost::default(), Cost::plus);
        (
            slowed,
            self.is_crowded(chosen),
            Reverse(direct),
            pci,
            network,
            Reverse(within),
            left_alone,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Eight GPUs: pairs with a direct link, four on each of two sockets with 16 cores.
    fn spots() -> Vec<Spot> {
        let link = |a: usize, b: usize| match (a / 2 == b / 2, a / 4 == b / 4) {
            _ if a == b => 0,
            (true, _) => 4,
            (_, true) => 1,
            _ => 0,
        };
        let spot = |d: usize| Spot {
            cores: (d / 4 * 16..(d / 4 + 1) * 16).collect(),
            links: (0..8).map(|o| link(d, o)).collect(),
            ..Spot::default()
        };
        (0..8).map(spot).collect()
    }

    fn pick(free: &[usize], count: usize, cores: u32, used: std::ops::Range<usize>) -> Vec<usize> {
        let spots = spots();
        let mut free_cores = BitSet::first(32);
        free_cores.subtract(&used.collect());
        let choice = Choice {
            spots: &spots,
            slowed: &[],
            free_cores: &free_cores,
            cores,
        };
        choice.pick(free, count)
    }

    const ALL: [usize; 8] = [0, 1, 2, 3, 4, 5, 6, 7];

    #[test]
    fn devices_are_close_to_each_other_and_leave_close_ones() {
        assert_eq!(pick(&ALL, 2, 4, 0..0), [0, 1]);
        assert_eq!(pick(&ALL, 4, 4, 0..0), [0, 1, 2, 3]);
        assert_eq!(pick(&[1, 2, 4, 6, 7], 2, 4, 0..0), [6, 7], "a pair");
        assert_eq!(pick(&[1, 3, 4, 6], 2, 4, 0..0), [1, 3], "one socket");
        assert_eq!(pick(&[0, 1, 3], 1, 4, 0..0), [3], "the pair stays whole");
        assert_eq!(pick(&[0, 1, 3, 4, 5], 3, 4, 0..0), [0, 1, 3]);
        assert_eq!(pick(&[1, 5], 2, 4, 0..0), [1, 5]);
    }

    #[test]
    fn there_should_be_cores_next_to_them() {
        assert_eq!(pick(&ALL, 2, 8, 0..9), [4, 5]);
        assert_eq!(pick(&ALL, 2, 7, 0..9), [0, 1]);
        assert_eq!(pick(&[0, 1, 2, 3, 5], 1, 8, 0..9), [5]);
        assert_eq!(pick(&ALL, 2, 17, 0..0), [0, 1], "there never are");
    }

    #[test]
    fn slowed_devices_come_last() {
        let free_cores = BitSet::first(32);
        let slowed = [false, true, false, false, true, false, false, false];
        let choice = Choice {
            spots: &spots(),
            slowed: &slowed,
            free_cores: &free_cores,
            cores: 1,
        };
        assert_eq!(choice.pick(&ALL, 2), [2, 3]);
        assert_eq!(choice.pick(&ALL, 6), [0, 2, 3, 5, 6, 7]);
        assert_eq!(choice.pick(&ALL, 7), [0, 1, 2, 3, 5, 6, 7]);
    }

    #[test]
    fn without_any_knowledge_the_first_are_taken() {
        let free_cores = BitSet::first(4);
        for spots in [vec![], vec![Spot::default(); 4]] {
            let choice = Choice {
                spots: &spots,
                slowed: &[],
                free_cores: &free_cores,
                cores: 2,
            };
            assert_eq!(choice.pick(&[0, 2, 3], 1), [0]);
            assert_eq!(choice.pick(&[0, 2, 3], 2), [0, 2]);
        }
    }
}
