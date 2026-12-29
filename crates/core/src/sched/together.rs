//! What the nodes of a job have to be together, beyond what each of them has to be: the counts
//! of `--constraint` and its matching OR.

use super::shape::{Candidates, Shape};
use super::{NodeIdx, Scheduler};

/// Most counts that one constraint can ask for. Choosing nodes looks at every subset of them.
pub(super) const MOST_COUNTS: usize = 8;

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub(super) struct Together {
    /// `[a|b]`: all nodes of a job come from one of these lists. None if it says nothing.
    pub(super) alternatives: std::sync::Arc<[Candidates]>,
    /// `a*2&b*4`: so many nodes of each list at least, none of them counted twice.
    pub(super) counts: Vec<(u32, Candidates)>,
}

/// Which counts the nodes chosen so far can make up, as a maximum matching of nodes to them.
/// By König's theorem it is the least, over all sets of counts, of the number of the others
/// and of the chosen nodes that count for one of the set.
struct Matching {
    /// That value for every set of counts, named by its bits.
    value: Vec<u32>,
    rank: u32,
}

impl Matching {
    fn new(counts: &[u32]) -> Self {
        let value: Vec<u32> = (0..1_u32 << counts.len())
            .map(|set| {
                let others = counts.iter().enumerate();
                let others = others.filter(|(i, _)| set & (1 << i) == 0);
                others.map(|(_, n)| *n).sum()
            })
            .collect();
        let rank = 0;
        Self { value, rank }
    }

    /// True if a node that counts for these would make up one more.
    fn adds(&self, mask: u32) -> bool {
        let mut sets = (0_u32..).zip(&self.value);
        sets.all(|(set, v)| *v > self.rank || set & mask != 0)
    }

    fn add(&mut self, mask: u32) {
        for (set, v) in (0_u32..).zip(&mut self.value) {
            *v += u32::from(set & mask != 0);
        }
        self.rank = self.value.iter().copied().min().unwrap_or(0);
    }
}

/// A node that may be chosen: how many tasks it has room for, and for which counts it counts.
type Offer = (NodeIdx, u32, u32);

/// For which of the counts a node counts, as bits.
fn mask(counts: &[(u32, Candidates)], node: NodeIdx) -> u32 {
    let terms = counts.iter().enumerate();
    let terms = terms.filter(|(_, (_, list))| list.binary_search(&node).is_ok());
    terms.fold(0, |mask, (i, _)| mask | 1 << i)
}

/// The best `size` nodes of those offered, taken in order, that make up all counts. Greedy, which
/// is exact since the sets that contain a matching of all counts are the bases of a matroid.
fn pick(order: &[Offer], size: usize, counts: &[u32], required: &[NodeIdx]) -> Option<Vec<Offer>> {
    let total: u32 = counts.iter().sum();
    let mut spare = size.checked_sub(total as usize)?;
    let mut matching = Matching::new(counts);
    let mut chosen = Vec::with_capacity(size);
    for &offer in order {
        if chosen.len() == size {
            break;
        }
        if matching.rank < total && matching.adds(offer.2) {
            matching.add(offer.2);
        } else if spare > 0 {
            spare -= 1;
        } else if required.binary_search(&offer.0).is_ok() {
            return None;
        } else {
            continue;
        }
        chosen.push(offer);
    }
    (chosen.len() == size && matching.rank == total).then_some(chosen)
}

impl Scheduler {
    /// Chooses nodes as [`Self::choose`] does, for a shape that counts: as few as make up the
    /// counts and hold the tasks.
    pub(super) fn choose_counted(
        &self,
        shape: &Shape,
        counts: &[(u32, Candidates)],
        room: &[(NodeIdx, u32)],
        rank: &dyn Fn(NodeIdx) -> u32,
    ) -> Option<Vec<(NodeIdx, u32)>> {
        let is_required = |i: &NodeIdx| shape.required.binary_search(i).is_ok();
        if room.iter().filter(|(i, _)| is_required(i)).count() < shape.required.len() {
            return None;
        }
        let mask = |node: &NodeIdx| mask(counts, *node);
        let needed: Vec<u32> = counts.iter().map(|c| c.0).collect();
        let lower = (shape.min_nodes as usize)
            .max(needed.iter().sum::<u32>() as usize)
            .max(shape.required.len());
        let has_routes = self.routes.is_some() || shape.dataset().is_some();
        for by_room in [false, true] {
            let mut order: Vec<Offer> = room.iter().map(|&(i, t)| (i, t, mask(&i))).collect();
            order.sort_by_key(|(i, tasks, _)| {
                let preference = if by_room {
                    (0, 0, 0, 0)
                } else {
                    (
                        self.nodes[i.idx()].weight,
                        if has_routes {
                            self.route_cost(shape, *i)
                        } else {
                            0
                        },
                        self.busy(shape, *i),
                        rank(*i),
                    )
                };
                (
                    !is_required(i),
                    preference,
                    u32::MAX - tasks,
                    shape.device_rank(*i),
                    *i,
                )
            });
            let upper = order.len().min(shape.max_nodes as usize);
            let enough = |size: usize| {
                let chosen = pick(&order, size, &needed, &shape.required)?;
                let tasks = chosen.iter().map(|c| u64::from(c.1)).sum::<u64>();
                (tasks >= u64::from(shape.tasks)).then_some(chosen)
            };
            if lower > upper || enough(upper).is_none() {
                continue;
            }
            // The best nodes of a size can only hold more tasks when the size grows.
            let (mut low, mut high) = (lower, upper);
            while low < high {
                let middle = low + (high - low) / 2;
                if enough(middle).is_some() {
                    high = middle;
                } else {
                    low = middle + 1;
                }
            }
            let chosen = enough(low)?;
            let chosen = chosen.into_iter().map(|(i, t, _)| (i, t)).collect();
            return Self::deal(shape, chosen);
        }
        None
    }
}

/// So many of these nodes that make up all counts, taken in the order given.
pub(super) fn take_counted(
    shape: &Shape,
    counts: &[(u32, Candidates)],
    order: &[(NodeIdx, u32)],
    size: usize,
) -> Option<Vec<(NodeIdx, u32)>> {
    let offers: Vec<Offer> = order
        .iter()
        .map(|&(i, t)| (i, t, mask(counts, i)))
        .collect();
    let needed: Vec<u32> = counts.iter().map(|c| c.0).collect();
    let chosen = pick(&offers, size, &needed, &shape.required)?;
    Some(chosen.into_iter().map(|(i, t, _)| (i, t)).collect())
}

/// True if all of these nodes together make up the counts.
pub(super) fn counts_suit(
    shape: &Shape,
    counts: &[(u32, Candidates)],
    nodes: &[(NodeIdx, u32)],
) -> bool {
    take_counted(shape, counts, nodes, nodes.len()).is_some()
}

#[cfg(test)]
mod tests;
