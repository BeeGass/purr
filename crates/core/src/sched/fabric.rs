//! Which nodes of a job go together: by the switches or blocks of the network, in one row
//! (`--contiguous`), or as many as there may be (`--spread-job`). Every way ends in the choice
//! of [`Scheduler::choose_flat`] among nodes that suit.

use super::shape::{ANY_SWITCHES, Shape};
use super::together::{counts_suit, take_counted};
use super::{NodeIdx, Scheduler};
use crate::bits::BitSet;
use crate::topology::{Plugin, Topology};

/// The network as the scheduler uses it.
#[derive(Clone, Debug, Default)]
pub(super) struct Fabric {
    plugin: Plugin,
    /// Only for jobs that ask for switches or segments.
    optional: bool,
    /// The place of each node in the configuration, by node index.
    order: Vec<u32>,
    /// The nodes of each switch or base block, in increasing order.
    units: Vec<Vec<NodeIdx>>,
    /// Tree: the level of each switch.
    levels: Vec<u32>,
    /// Tree: the leaf switches below each switch, itself if it is one.
    leaves: Vec<Vec<usize>>,
    /// The leaf switch or base block of each node.
    leaf_of: Vec<Option<usize>>,
    /// `BlockSizes`, and how many base blocks make up a block of each.
    sizes: Vec<(u32, usize)>,
    /// Some nodes cannot be in a job together.
    apart: bool,
}

/// A node that may be chosen, how many tasks it has room for, and how much it is preferred:
/// the lower the better.
type Ranked = (NodeIdx, u32, u32);

/// Nodes, each with the tasks that it has room for or is given.
type Given = Vec<(NodeIdx, u32)>;

/// A way of choosing among nodes by the network.
type Among = fn(&Scheduler, &Shape, &[(NodeIdx, u32)]) -> Option<Given>;

/// How good a row of nodes is: its length, that of the unbroken row it is part of, and where it
/// begins.
type RowScore = (usize, usize, u32);

/// Every set of at most `most` of so many things, the smaller ones first, unless there are too
/// many to try.
fn sets_of(things: usize, most: usize) -> Option<Vec<Vec<usize>>> {
    const TOO_MANY: usize = 4096;
    let mut found: Vec<Vec<usize>> = vec![Vec::new()];
    let mut grown = 0;
    for _ in 0..most.min(things) {
        let last = found.len();
        for i in grown..last {
            let next = found[i].last().map_or(0, |l| l + 1);
            for thing in next..things {
                let mut set = found[i].clone();
                set.push(thing);
                found.push(set);
            }
            if found.len() > TOO_MANY {
                return None;
            }
        }
        grown = last;
    }
    found.remove(0);
    Some(found)
}

/// True if a job could be placed on these nodes as far as their number and their room go.
fn may_hold(shape: &Shape, list: impl IntoIterator<Item = (NodeIdx, u32)>) -> bool {
    let mut required = 0;
    let mut tasks: Vec<u32> = list
        .into_iter()
        .map(|(i, t)| {
            required += usize::from(shape.required.binary_search(&i).is_ok());
            t
        })
        .collect();
    tasks.sort_unstable_by(|a, b| b.cmp(a));
    let most = tasks.iter().take(shape.max_nodes as usize);
    required == shape.required.len()
        && tasks.len() >= shape.min_nodes as usize
        && most.map(|t| u64::from(*t)).sum::<u64>() >= u64::from(shape.tasks)
}

/// How much a node of a list sorted by node is preferred.
fn rank_of(ranked: &[Ranked], node: NodeIdx) -> u32 {
    let at = ranked.binary_search_by_key(&node, |r| r.0);
    at.map_or(u32::MAX, |at| ranked[at].2)
}

impl Fabric {
    /// Every node is interchangeable for the static choice of a first set.
    pub(super) fn flat_choice(&self, shape: &Shape) -> bool {
        self.of(shape) == Plugin::Flat
            && !shape.layout.contiguous
            && !shape.layout.lln
            && !shape.layout.spread
    }

    /// The network of so many nodes, named by `index`, which are configured in the order of
    /// `configured`.
    pub(super) fn new(
        topology: &Topology,
        configured: &[NodeIdx],
        nodes: usize,
        index: &dyn Fn(&str) -> Option<NodeIdx>,
    ) -> Self {
        let mut order = vec![u32::MAX; nodes];
        for (place, node) in (0..).zip(configured) {
            if let Some(slot) = order.get_mut(node.idx()) {
                *slot = place;
            }
        }
        let units: Vec<Vec<NodeIdx>> = topology
            .units
            .iter()
            .map(|u| {
                let mut list: Vec<NodeIdx> = u.nodes.iter().filter_map(|n| index(n)).collect();
                list.sort_unstable();
                list
            })
            .collect();
        let at = |name: &str| topology.units.iter().position(|u| u.name == name);
        let leaves: Vec<Vec<usize>> = (0..topology.units.len())
            .map(|i| {
                let mut found = Vec::new();
                let mut below = vec![i];
                while let Some(u) = below.pop() {
                    match topology.units[u].switches.as_slice() {
                        [] => found.push(u),
                        children => below.extend(children.iter().filter_map(|c| at(c))),
                    }
                }
                found.sort_unstable();
                found.dedup();
                found
            })
            .collect();
        let mut leaf_of = vec![None; nodes];
        let lowest = topology.units.iter().enumerate();
        for (u, _) in lowest.filter(|(_, u)| u.level == 0) {
            for node in &units[u] {
                if let Some(slot) = leaf_of.get_mut(node.idx()) {
                    slot.get_or_insert(u);
                }
            }
        }
        let in_one = |u: &Vec<NodeIdx>| configured.iter().all(|n| u.binary_search(n).is_ok());
        let apart = match topology.plugin {
            Plugin::Flat => false,
            Plugin::Tree => !units.iter().any(in_one),
            Plugin::Block => true,
        };
        let sizes = topology.block_sizes.iter().enumerate();
        Self {
            plugin: topology.plugin,
            optional: topology.optional,
            order,
            levels: topology.units.iter().map(|u| u.level).collect(),
            units,
            leaves,
            leaf_of,
            sizes: sizes.map(|(i, s)| (*s, topology.blocks_in(i))).collect(),
            apart,
        }
    }

    /// The kind of network that decides where the nodes of a shape go.
    fn of(&self, shape: &Shape) -> Plugin {
        let asks = shape.layout.switches.is_some() || shape.layout.segment > 0;
        let off = shape.layout.spread || (self.optional && !asks);
        if off { Plugin::Flat } else { self.plugin }
    }

    /// True if nodes that will do one by one and in number may not do together. Then what a
    /// shape needs has to be tried on the nodes themselves.
    pub(super) fn is_joint(&self, shape: &Shape) -> bool {
        match self.of(shape) {
            Plugin::Flat => shape.layout.contiguous && self.plugin == Plugin::Flat,
            Plugin::Tree => {
                let limit = shape.layout.switches;
                self.apart || limit.is_some_and(|s| s.most != ANY_SWITCHES)
            }
            Plugin::Block => true,
        }
    }

    /// True if single-node placement groups candidates by leaf switch or base block.
    pub(super) fn has_leaves(&self, shape: &Shape) -> bool {
        self.of(shape) != Plugin::Flat && !self.units.is_empty() && !shape.layout.lln
    }

    /// The leaf switch or base block of a node, if single jobs are placed by them.
    pub(super) fn leaf_for(&self, shape: &Shape, node: NodeIdx) -> Option<usize> {
        match self.of(shape) {
            Plugin::Flat => None,
            Plugin::Tree | Plugin::Block => self.leaf_of.get(node.idx()).copied().flatten(),
        }
    }

    pub(super) fn units(&self) -> usize {
        self.units.len()
    }

    /// The largest block size; 0 without blocks.
    pub(super) fn largest_block(&self) -> u32 {
        self.sizes.last().map_or(0, |s| s.0)
    }
}

/// Leaves that hold the job, as few as greed finds: those with required nodes, then one
/// that can take all that is left, the smallest such, or else the roomiest.
fn few_leaves(
    shape: &Shape,
    leaves: &[Vec<(NodeIdx, u32)>],
    nodes_of: &dyn Fn(&[usize]) -> Vec<Ranked>,
) -> Option<Vec<usize>> {
    let required = |(i, _): &(NodeIdx, u32)| shape.required.binary_search(i).is_ok();
    let needed = |at: &usize| leaves[*at].iter().any(required);
    let mut chosen: Vec<usize> = (0..leaves.len()).filter(needed).collect();
    let mut rest: Vec<usize> = (0..leaves.len()).filter(|at| !needed(at)).collect();
    let holds = |set: &[usize]| {
        let nodes = nodes_of(set);
        may_hold(shape, nodes.iter().map(|n| (n.0, n.1)))
    };
    let size = |at: usize| leaves[at].iter().map(|r| u64::from(r.1)).sum::<u64>();
    while !holds(&chosen) {
        let completes = rest.iter().copied().filter(|at| {
            chosen.push(*at);
            let enough = holds(&chosen);
            chosen.pop();
            enough
        });
        let smallest = completes.min_by_key(|at| (leaves[*at].len(), size(*at), *at));
        let roomiest = || {
            let all = rest.iter().copied();
            all.max_by_key(|at| (size(*at), leaves[*at].len(), usize::MAX - at))
        };
        let next = smallest.or_else(roomiest)?;
        rest.retain(|at| *at != next);
        chosen.push(next);
    }
    Some(chosen)
}

impl Scheduler {
    /// Chooses nodes and spreads the tasks over them, given how many fit on each.
    pub(super) fn choose(
        &self,
        shape: &Shape,
        room: &[(NodeIdx, u32)],
    ) -> Option<Vec<(NodeIdx, u32)>> {
        match self.fabric.of(shape) {
            Plugin::Tree => self.by_weight(shape, room, Self::in_switches),
            Plugin::Block => self.by_weight(shape, room, Self::in_blocks),
            Plugin::Flat if shape.layout.contiguous && self.fabric.plugin == Plugin::Flat => {
                self.choose_in_a_row(shape, room)
            }
            Plugin::Flat if shape.layout.spread => self.choose_spread(shape, room),
            Plugin::Flat => self.choose_flat(shape, room, &|_| 0),
        }
    }

    /// Chooses by the network from the lightest nodes, adding heavier ones until that works.
    fn by_weight(&self, shape: &Shape, room: &[(NodeIdx, u32)], among: Among) -> Option<Given> {
        let weight = |i: &NodeIdx| self.nodes[i.idx()].weight;
        let mut weights: Vec<u32> = room.iter().map(|(i, _)| weight(i)).collect();
        weights.sort_unstable();
        weights.dedup();
        // GUARDRAIL-ALLOW(DA-RS-UNTRUSTED-PREALLOC): owner=ALLOC-AUDIT reason=bounded by room.len()
        let mut lighter = Vec::with_capacity(room.len());
        weights.into_iter().find_map(|most| {
            lighter.clear();
            let taken = |(i, _): &&(NodeIdx, u32)| {
                weight(i) <= most || shape.required.binary_search(i).is_ok()
            };
            lighter.extend(room.iter().filter(taken).copied());
            lighter.sort_unstable_by_key(|(i, _)| *i);
            among(self, shape, &lighter)
        })
    }

    /// Those of some nodes with room that are in a switch or block.
    fn inside(&self, unit: usize, room: &[(NodeIdx, u32)]) -> Vec<(NodeIdx, u32)> {
        let found = self.fabric.units[unit].iter().filter_map(|node| {
            let at = room.binary_search_by_key(node, |r| r.0).ok()?;
            Some(room[at])
        });
        found.collect()
    }

    /// `topology/tree`: the lowest switch that has room, the fullest of those first, and on it
    /// as few leaf switches as will do.
    fn in_switches(&self, shape: &Shape, room: &[(NodeIdx, u32)]) -> Option<Vec<(NodeIdx, u32)>> {
        if !may_hold(shape, room.iter().copied()) {
            return None;
        }
        let most_leaves = shape
            .layout
            .switches
            .map_or(usize::MAX, |s| s.most as usize);
        let mut switches: Vec<_> = (0..self.fabric.units.len())
            .filter_map(|u| {
                let inside = self.inside(u, room);
                let tasks: u64 = inside.iter().map(|r| u64::from(r.1)).sum();
                may_hold(shape, inside.iter().copied())
                    .then(|| (self.fabric.levels[u], inside.len(), tasks, u, inside))
            })
            .collect();
        if self.routes.is_some() || shape.dataset().is_some() {
            switches.sort_by_cached_key(|(level, count, tasks, u, inside)| {
                let total: u64 = inside
                    .iter()
                    .map(|(i, _)| u64::from(self.route_cost(shape, *i)))
                    .sum();
                (*level, total / (*count).max(1) as u64, *count, *tasks, *u)
            });
        } else {
            switches
                .sort_unstable_by_key(|(level, count, tasks, u, _)| (*level, *count, *tasks, *u));
        }
        switches
            .into_iter()
            .find_map(|(.., u, inside)| self.in_leaves(shape, u, &inside, most_leaves))
    }

    /// Chooses the leaf switches under a switch. A limit of them that few sets could meet is
    /// tried on each set, the smallest first; otherwise as few as greed finds are taken.
    fn in_leaves(
        &self,
        shape: &Shape,
        switch: usize,
        inside: &[(NodeIdx, u32)],
        most: usize,
    ) -> Option<Vec<(NodeIdx, u32)>> {
        let leaves: Vec<Vec<(NodeIdx, u32)>> = self.fabric.leaves[switch]
            .iter()
            .map(|leaf| self.inside(*leaf, inside))
            .filter(|nodes| !nodes.is_empty())
            .collect();
        // The nodes of a set of leaves, each with the place of its leaf in the set.
        let nodes_of = |set: &[usize]| -> Vec<Ranked> {
            let mut taken = BitSet::new();
            let mut all = Vec::new();
            for (rank, at) in (0..).zip(set) {
                for &(node, tasks) in &leaves[*at] {
                    if !taken.contains(node.idx()) {
                        taken.insert(node.idx());
                        all.push((node, tasks, rank));
                    }
                }
            }
            all
        };
        let holds = |nodes: &[Ranked]| {
            let held: Vec<(NodeIdx, u32)> = nodes.iter().map(|n| (n.0, n.1)).collect();
            let counted = shape.counted();
            counted.is_none_or(|c| counts_suit(shape, c, &held)) && may_hold(shape, held)
        };
        let few = (most < leaves.len()).then(|| sets_of(leaves.len(), most));
        let mut chosen = if let Some(sets) = few.flatten() {
            let fitting = sets
                .iter()
                .map(|set| (set.len(), nodes_of(set)))
                .filter(|(_, nodes)| holds(nodes));
            fitting.min_by_key(|(used, nodes)| (*used, nodes.len()))?.1
        } else {
            let set = few_leaves(shape, &leaves, &nodes_of)?;
            if set.len() > most {
                return None;
            }
            nodes_of(&set)
        };
        chosen.sort_unstable_by_key(|c| c.0);
        let held: Vec<(NodeIdx, u32)> = chosen.iter().map(|c| (c.0, c.1)).collect();
        // Counts may need nodes of other leaves.
        let rank = |i: NodeIdx| rank_of(&chosen, i);
        self.choose_flat(shape, &held, &rank).or_else(|| {
            let found = self.choose_flat(shape, inside, &|_| 0)?;
            let leaf = |(i, _): &(NodeIdx, u32)| self.fabric.leaf_of.get(i.idx()).copied();
            let mut used: Vec<_> = found.iter().map(leaf).collect();
            used.sort_unstable();
            used.dedup();
            (used.len() <= most).then_some(found)
        })
    }

    /// The nodes of the block of a level that begins at a base block, but for those taken,
    /// sorted by node. Those of a base block with fewer nodes are preferred.
    fn in_block(
        &self,
        level: usize,
        first: usize,
        room: &[(NodeIdx, u32)],
        taken: &BitSet,
    ) -> Vec<Ranked> {
        let end = (first + self.fabric.sizes[level].1).min(self.fabric.units.len());
        let free = |u| {
            let mut inside = self.inside(u, room);
            inside.retain(|(i, _)| !taken.contains(i.idx()));
            inside
        };
        let mut bases: Vec<Vec<(NodeIdx, u32)>> = (first..end).map(free).collect();
        bases.sort_by_key(Vec::len);
        let ranked = (0..).zip(bases);
        let mut all: Vec<Ranked> = ranked
            .flat_map(|(rank, nodes)| nodes.into_iter().map(move |(i, t)| (i, t, rank)))
            .collect();
        all.sort_unstable_by_key(|n| n.0);
        all
    }

    /// The blocks of a level with at least so many nodes, those with fewest first.
    fn blocks_with(
        &self,
        level: usize,
        room: &[(NodeIdx, u32)],
        taken: &BitSet,
        least: u32,
    ) -> Vec<Vec<Ranked>> {
        let width = self.fabric.sizes[level].1;
        let firsts = (0..self.fabric.units.len()).step_by(width);
        let mut found: Vec<Vec<Ranked>> = firsts
            .map(|first| self.in_block(level, first, room, taken))
            .filter(|nodes| !nodes.is_empty() && nodes.len() >= least as usize)
            .collect();
        found.sort_by_key(Vec::len);
        found
    }

    /// The smallest level whose blocks hold so many nodes.
    fn level_of(&self, nodes: u32) -> Option<usize> {
        self.fabric.sizes.iter().position(|s| s.0 >= nodes)
    }

    /// `topology/block`: a job is within one block of the smallest size that holds its nodes,
    /// and each of its segments within one of its own size. A job too large for any block
    /// takes as many whole ones as it needs.
    fn in_blocks(&self, shape: &Shape, room: &[(NodeIdx, u32)]) -> Option<Vec<(NodeIdx, u32)>> {
        if !may_hold(shape, room.iter().copied()) {
            return None;
        }
        let largest = self.fabric.largest_block();
        let fewest = shape.tasks.div_ceil(shape.node_tasks.clamp(1, shape.tasks));
        let fewest = fewest.max(shape.min_nodes);
        let segment = shape.layout.segment;
        if segment == 0 && fewest > largest && shape.counted().is_some() {
            // Larger than any block, and which nodes it needs where is not known beforehand.
            return self.choose_flat(shape, room, &|_| 0);
        }
        if segment == 0 && fewest <= largest {
            let level = self.level_of(fewest)?;
            // No more nodes than a block of that size has.
            let mut within = shape.clone();
            within.max_nodes = within.max_nodes.min(self.fabric.sizes[level].0);
            let blocks = self.blocks_with(level, room, &BitSet::new(), within.min_nodes);
            return blocks.into_iter().find_map(|nodes| {
                let held: Vec<(NodeIdx, u32)> = nodes.iter().map(|n| (n.0, n.1)).collect();
                self.choose_flat(&within, &held, &|i| rank_of(&nodes, i))
            });
        }
        // Several pieces, each in a block of its own size.
        let step = segment.max(1);
        let mut count = fewest.div_ceil(step) * step;
        while count <= shape.max_nodes && count as usize <= room.len() {
            let pieces: Vec<u32> = if segment > 0 {
                vec![segment; (count / segment) as usize]
            } else {
                let whole = std::iter::repeat_n(largest, (count / largest) as usize);
                whole
                    .chain((!count.is_multiple_of(largest)).then(|| count % largest))
                    .collect()
            };
            for by_room in [false, true] {
                // More pieces are no easier to place, only able to hold more tasks.
                let chosen = self.in_pieces(shape, room, &pieces, by_room)?;
                let tasks: u64 = chosen.iter().map(|c| u64::from(c.1)).sum();
                let required = |r: &NodeIdx| chosen.iter().any(|c| c.0 == *r);
                let suits = tasks >= u64::from(shape.tasks) && shape.required.iter().all(required);
                if suits {
                    return Self::deal(shape, chosen);
                }
            }
            count += step;
        }
        None
    }

    /// Gives each piece of a job nodes of one block of the piece's size: the fullest block
    /// that has enough first, or by room the one whose nodes can take the most tasks. None if
    /// some piece finds no block.
    fn in_pieces(
        &self,
        shape: &Shape,
        room: &[(NodeIdx, u32)],
        pieces: &[u32],
        by_room: bool,
    ) -> Option<Vec<(NodeIdx, u32)>> {
        let mut taken = BitSet::new();
        let mut chosen: Vec<(NodeIdx, u32)> = Vec::new();
        let has_routes = self.routes.is_some() || shape.dataset().is_some();
        for &piece in pieces {
            let level = self.level_of(piece)?;
            let mut blocks = self.blocks_with(level, room, &taken, piece);
            for nodes in &mut blocks {
                nodes.sort_by_key(|(i, tasks, rank)| {
                    let required = shape.required.binary_search(i).is_ok();
                    let preference = if by_room {
                        (0, 0, 0)
                    } else {
                        (
                            self.nodes[i.idx()].weight,
                            if has_routes {
                                self.route_cost(shape, *i)
                            } else {
                                0
                            },
                            *rank,
                        )
                    };
                    (!required, preference, u32::MAX - tasks, *i)
                });
                nodes.truncate(piece as usize);
            }
            let has_required = |nodes: &Vec<Ranked>| {
                let mut required = nodes.iter().map(|n| shape.required.binary_search(&n.0));
                required.any(|found| found.is_ok())
            };
            let tasks = |nodes: &Vec<Ranked>| nodes.iter().map(|n| u64::from(n.1)).sum::<u64>();
            let at = (0..blocks.len()).min_by_key(|at| {
                let most = if by_room {
                    u64::MAX - tasks(&blocks[*at])
                } else {
                    0
                };
                (!has_required(&blocks[*at]), most, *at)
            })?;
            for (node, tasks, _) in blocks.swap_remove(at) {
                taken.insert(node.idx());
                chosen.push((node, tasks));
            }
        }
        Some(chosen)
    }

    /// `--contiguous`: nodes that are next to each other in the configuration, as few as will
    /// do, out of the shortest row that has enough. With `--spread-job`, as many as it may have.
    fn choose_in_a_row(
        &self,
        shape: &Shape,
        room: &[(NodeIdx, u32)],
    ) -> Option<Vec<(NodeIdx, u32)>> {
        let place = |i: NodeIdx| self.fabric.order.get(i.idx()).copied().unwrap_or(u32::MAX);
        let mut sorted = room.to_vec();
        sorted.sort_unstable_by_key(|(i, _)| place(*i));
        let rows = sorted.chunk_by(|a, b| place(b.0) == place(a.0).saturating_add(1));
        let required = |i: &NodeIdx| shape.required.binary_search(i).is_ok();
        let fits = |window: &[(NodeIdx, u32)], tasks: u64, named: usize| {
            window.len() >= shape.min_nodes as usize
                && tasks >= u64::from(shape.tasks)
                && named == shape.required.len()
                && shape
                    .counted()
                    .is_none_or(|c| counts_suit(shape, c, window))
        };
        let mut best: Option<(RowScore, &[(NodeIdx, u32)])> = None;
        for row in rows {
            let (mut start, mut tasks, mut named) = (0, 0_u64, 0);
            for end in 0..row.len() {
                tasks += u64::from(row[end].1);
                named += usize::from(required(&row[end].0));
                // Leave out from the front what the job can do without.
                while start < end {
                    let less = tasks - u64::from(row[start].1);
                    let fewer = named - usize::from(required(&row[start].0));
                    let window = &row[start + 1..=end];
                    let keep = shape.layout.spread || !fits(window, less, fewer);
                    if end + 1 - start <= shape.max_nodes as usize && keep {
                        break;
                    }
                    (tasks, named, start) = (less, fewer, start + 1);
                }
                let window = &row[start..=end];
                let length = if shape.layout.spread {
                    usize::MAX - window.len()
                } else {
                    window.len()
                };
                let score = (length, row.len(), place(window[0].0));
                if window.len() <= shape.max_nodes as usize
                    && fits(window, tasks, named)
                    && best.is_none_or(|(least, _)| score < least)
                {
                    best = Some((score, window));
                }
            }
        }
        Self::deal(shape, best?.1.to_vec())
    }

    /// `--spread-job`: as many nodes as the job may have, the tasks evenly over them.
    fn choose_spread(&self, shape: &Shape, room: &[(NodeIdx, u32)]) -> Option<Vec<(NodeIdx, u32)>> {
        let required = |i: &NodeIdx| shape.required.binary_search(i).is_ok();
        if room.iter().filter(|(i, _)| required(i)).count() < shape.required.len() {
            return None;
        }
        [false, true].into_iter().find_map(|by_room| {
            let mut order = room.to_vec();
            order.sort_by_key(|(i, tasks)| {
                let weight = if by_room {
                    0
                } else {
                    self.nodes[i.idx()].weight
                };
                (!required(i), weight, u32::MAX - tasks, *i)
            });
            let most = order.len().min(shape.max_nodes as usize);
            let order = match shape.counted() {
                Some(counts) => take_counted(shape, counts, &order, most)?,
                None => order[..most].to_vec(),
            };
            let tasks: u64 = order.iter().map(|c| u64::from(c.1)).sum();
            let fits = order.len() >= shape.min_nodes as usize && tasks >= u64::from(shape.tasks);
            fits.then(|| Self::deal(shape, order)).flatten()
        })
    }
}

#[cfg(test)]
mod tests;
