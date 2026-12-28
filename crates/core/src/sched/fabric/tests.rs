use std::sync::Arc;

use proptest::prelude::*;

use super::*;
use crate::cluster::{NodeConfig, Params, SelectBy};
use crate::sched::NodeInput;
use crate::sched::shape::{Layout, SwitchLimit};
use crate::time::{Span, Time};
use crate::topology::Unit;

/// A scheduler of nodes `n0`, `n1`, ... with these weights and this network.
fn scheduler(topology: &Topology, weights: &[u32]) -> Scheduler {
    let nodes: Vec<NodeInput> = weights
        .iter()
        .enumerate()
        .map(|(i, weight)| {
            let mut cfg = NodeConfig::simple(&format!("n{i}"), 8, 1, 1000);
            cfg.weight = *weight;
            NodeInput {
                cfg: Some(Arc::new(cfg)),
                caches: Vec::new(),
                usable: true,
            }
        })
        .collect();
    let gres = |_: &str| None;
    let mut s = Scheduler::new(&nodes, &[], SelectBy::Core, true, 10, &gres, Time(0));
    let order: Vec<NodeIdx> = (0..).map(NodeIdx).take(weights.len()).collect();
    let index = |name: &str| name.strip_prefix('n')?.parse().ok().map(NodeIdx);
    s.set_layout(topology, &order, &index, &Params::default());
    s
}

fn unit(name: String, level: u32, nodes: &[u32], below: Vec<String>) -> Unit {
    Unit {
        name,
        nodes: nodes.iter().map(|n| format!("n{n}")).collect(),
        switches: below,
        level,
        link_speed: 1,
    }
}

/// Leaf switches with these nodes each, and one switch above each pair of them and one above
/// those.
fn tree(leaves: &[Vec<u32>]) -> Topology {
    let mut units: Vec<Unit> = leaves
        .iter()
        .enumerate()
        .map(|(i, nodes)| unit(format!("leaf{i}"), 0, nodes, Vec::new()))
        .collect();
    let mut level: Vec<usize> = (0..units.len()).collect();
    let mut height = 0;
    while level.len() > 1 {
        height += 1;
        let mut above = Vec::new();
        for pair in level.chunks(2) {
            let below: Vec<String> = pair.iter().map(|u| units[*u].name.clone()).collect();
            let nodes: Vec<String> = pair.iter().flat_map(|u| units[*u].nodes.clone()).collect();
            above.push(units.len());
            units.push(Unit {
                name: format!("switch{}", units.len()),
                nodes,
                switches: below,
                level: height,
                link_speed: 1,
            });
        }
        level = above;
    }
    Topology {
        plugin: Plugin::Tree,
        units,
        ..Topology::default()
    }
}

/// Base blocks of two nodes, of which two make up a block of four.
fn blocks(nodes: u32) -> Topology {
    let units = (0..nodes / 2)
        .map(|b| unit(format!("b{b}"), 0, &[2 * b, 2 * b + 1], Vec::new()))
        .collect();
    Topology {
        plugin: Plugin::Block,
        units,
        block_sizes: vec![2, 4],
        ..Topology::default()
    }
}

fn job(min: u32, max: u32, tasks: u32, node_tasks: u32, layout: Layout) -> Shape {
    let mut shape = Shape::vacant();
    (shape.min_nodes, shape.max_nodes) = (min, max.min(tasks).max(min));
    (shape.tasks, shape.node_tasks) = (tasks.max(min), node_tasks);
    shape.layout = layout;
    shape
}

fn limit(most: u32) -> SwitchLimit {
    SwitchLimit {
        most,
        wait: Span(0),
        until: Time::FAR,
    }
}

/// The chosen nodes and their tasks.
fn chosen(s: &Scheduler, shape: &Shape, room: &[(u32, u32)]) -> Option<Vec<(u32, u32)>> {
    let room: Vec<(NodeIdx, u32)> = room.iter().map(|&(n, t)| (NodeIdx(n), t)).collect();
    let found = s.choose(shape, &room)?;
    Some(found.into_iter().map(|(n, t)| (n.0, t)).collect())
}

fn names(found: Option<Vec<(u32, u32)>>) -> Vec<u32> {
    found.map_or_else(Vec::new, |f| f.into_iter().map(|(n, _)| n).collect())
}

/// Every node with room for `tasks`.
fn open(nodes: &[u32], tasks: u32) -> Vec<(u32, u32)> {
    nodes.iter().map(|n| (*n, tasks)).collect()
}

#[test]
fn a_job_takes_the_lowest_switch_that_can_hold_it() {
    let leaves = [vec![0, 1], vec![2, 3], vec![4, 5], vec![6, 7]];
    let s = scheduler(&tree(&leaves), &[1; 8]);
    let flat = |nodes| job(nodes, nodes, nodes, 1, Layout::default());
    let all = open(&[0, 1, 2, 3, 4, 5, 6, 7], 1);
    assert_eq!(names(chosen(&s, &flat(2), &all)), [0, 1]);
    assert_eq!(names(chosen(&s, &flat(3), &all)), [0, 1, 2]);
    // The fuller switch is filled first, to leave whole ones for others.
    let busy = open(&[0, 2, 3, 4, 5, 6, 7], 1);
    assert_eq!(names(chosen(&s, &flat(1), &busy)), [0]);
    assert_eq!(names(chosen(&s, &flat(2), &busy)), [2, 3]);
    assert_eq!(names(chosen(&s, &flat(3), &busy)), [0, 2, 3]);
    assert_eq!(names(chosen(&s, &flat(5), &busy)), [0, 2, 3, 4, 5]);
}

#[test]
fn a_limit_of_switches_takes_as_few_leaves() {
    let leaves = [vec![0], vec![1, 2], vec![3, 4], vec![5, 6]];
    let s = scheduler(&tree(&leaves), &[1; 7]);
    let limited = |nodes, most| {
        let layout = Layout {
            switches: Some(limit(most)),
            ..Layout::default()
        };
        job(nodes, nodes, nodes, 1, layout)
    };
    let room = open(&[0, 1, 3, 5, 6], 1);
    assert_eq!(names(chosen(&s, &limited(2, 1), &room)), [5, 6]);
    assert_eq!(chosen(&s, &limited(3, 1), &room), None);
    assert_eq!(names(chosen(&s, &limited(3, 2), &room)).len(), 3);
}

#[test]
fn a_block_holds_the_job() {
    let s = scheduler(&blocks(8), &[1; 8]);
    let plain = |nodes| job(nodes, nodes, nodes, 1, Layout::default());
    // Half of the first block is busy.
    let room = open(&[1, 2, 3, 4, 5, 6, 7], 1);
    assert_eq!(names(chosen(&s, &plain(1), &room)), [1]);
    assert_eq!(names(chosen(&s, &plain(2), &room)), [2, 3]);
    assert_eq!(names(chosen(&s, &plain(3), &room)), [1, 2, 3]);
    assert_eq!(names(chosen(&s, &plain(4), &room)), [4, 5, 6, 7]);
    // More than a block takes whole ones and the rest where it fits best.
    assert_eq!(names(chosen(&s, &plain(5), &room)), [1, 4, 5, 6, 7]);
    // No two nodes in one base block.
    let split = open(&[1, 3, 4, 7], 1);
    assert_eq!(chosen(&s, &plain(2), &split), None);
    assert_eq!(names(chosen(&s, &plain(1), &split)), [1]);
}

#[test]
fn segments_are_within_blocks_of_their_size() {
    let s = scheduler(&blocks(8), &[1; 8]);
    let segmented = |nodes, segment| {
        let layout = Layout {
            segment,
            ..Layout::default()
        };
        job(nodes, nodes, nodes, 1, layout)
    };
    let room = open(&[0, 2, 3, 4, 5, 6, 7], 1);
    assert_eq!(names(chosen(&s, &segmented(4, 2), &room)), [2, 3, 4, 5]);
    assert_eq!(
        names(chosen(&s, &segmented(6, 2), &room)),
        [2, 3, 4, 5, 6, 7]
    );
    assert_eq!(chosen(&s, &segmented(8, 2), &room), None);
}

#[test]
fn contiguous_nodes_are_the_shortest_row_that_will_do() {
    let s = scheduler(&Topology::default(), &[1; 10]);
    let row = |nodes| {
        let layout = Layout {
            contiguous: true,
            ..Layout::default()
        };
        job(nodes, nodes, nodes, 1, layout)
    };
    let room = open(&[0, 1, 2, 3, 5, 6, 8, 9], 1);
    assert_eq!(names(chosen(&s, &row(2), &room)), [5, 6]);
    assert_eq!(names(chosen(&s, &row(3), &room)), [0, 1, 2]);
    assert_eq!(chosen(&s, &row(5), &room), None);
}

#[test]
fn a_spread_job_takes_as_many_nodes_as_it_may() {
    let s = scheduler(&Topology::default(), &[1; 6]);
    let spread = Layout {
        spread: true,
        ..Layout::default()
    };
    let shape = job(1, u32::MAX, 8, 4, spread);
    let room = [(0, 4), (1, 4), (2, 1), (3, 1), (4, 1), (5, 1)];
    let found = chosen(&s, &shape, &room).unwrap();
    assert_eq!(found, [(0, 2), (1, 2), (2, 1), (3, 1), (4, 1), (5, 1)]);
}

#[test]
fn packed_tasks_fill_a_node_first() {
    let s = scheduler(&Topology::default(), &[1; 3]);
    let pack = Layout {
        pack: true,
        ..Layout::default()
    };
    let shape = job(2, 2, 10, 8, pack);
    assert_eq!(
        chosen(&s, &shape, &open(&[0, 1], 8)).unwrap(),
        [(0, 8), (1, 2)]
    );
}

#[test]
fn lighter_nodes_are_taken_before_the_network_is_looked_at() {
    let leaves = [vec![0, 1], vec![2, 3]];
    let s = scheduler(&tree(&leaves), &[5, 1, 1, 9]);
    let two = job(2, 2, 2, 1, Layout::default());
    assert_eq!(names(chosen(&s, &two, &open(&[0, 1, 2, 3], 1))), [1, 2]);
}

/// Whether a set of nodes, a bit each, would be a place for a job: what `choose` has to agree
/// with about there being one.
struct Spec<'a> {
    topology: &'a Topology,
    shape: &'a Shape,
    room: &'a [(u32, u32)],
}

/// How many nodes of a set, a bit each, are in a switch or block.
fn count_in(set: u32, unit: &Unit) -> u32 {
    let has = |n: &String| set & (1 << n[1..].parse::<u32>().unwrap()) != 0;
    unit.nodes.iter().filter(|n| has(n)).count() as u32
}

impl Spec<'_> {
    fn suits(&self, set: u32) -> bool {
        let shape = self.shape;
        let of = |n: &(u32, u32)| set & (1 << n.0) != 0;
        let nodes = set.count_ones();
        let tasks: u32 = self.room.iter().filter(|n| of(n)).map(|n| n.1).sum();
        if nodes < shape.min_nodes || nodes > shape.max_nodes || tasks < shape.tasks {
            return false;
        }
        match self.topology.plugin {
            _ if shape.layout.spread => {
                let most = (self.room.len() as u32).min(shape.max_nodes);
                nodes == most
            }
            Plugin::Flat => {
                let low = set >> set.trailing_zeros();
                !shape.layout.contiguous || (low & (low + 1)) == 0
            }
            Plugin::Tree => {
                let switches = self.topology.units.iter();
                let under = nodes == 1 || switches.clone().any(|u| count_in(set, u) == nodes);
                let leaves = switches.filter(|u| u.level == 0 && count_in(set, u) > 0);
                let most = shape.layout.switches.map_or(u32::MAX, |l| l.most);
                under && leaves.count() as u32 <= most
            }
            Plugin::Block => {
                let segment = shape.layout.segment;
                if segment > 0 {
                    // Each block of the segment's size holds whole segments of the set.
                    let level = self.topology.block_sizes.iter().position(|s| *s >= segment);
                    let width = self.topology.blocks_in(level.unwrap());
                    let mut in_blocks = self
                        .topology
                        .units
                        .chunks(width)
                        .map(|block| block.iter().map(|u| count_in(set, u)).sum::<u32>());
                    return nodes.is_multiple_of(segment)
                        && in_blocks.all(|n| n.is_multiple_of(segment));
                }
                let fewest = shape.tasks.div_ceil(shape.node_tasks.min(shape.tasks));
                let fewest = fewest.max(shape.min_nodes);
                let Some(level) = self.topology.block_sizes.iter().position(|s| *s >= fewest)
                else {
                    return true;
                };
                let size = self.topology.block_sizes[level];
                let width = self.topology.blocks_in(level);
                nodes <= size
                    && self
                        .topology
                        .units
                        .chunks(width)
                        .any(|block| block.iter().map(|u| count_in(set, u)).sum::<u32>() == nodes)
            }
        }
    }

    fn exists(&self) -> bool {
        let all: u32 = self.room.iter().fold(0, |set, n| set | 1 << n.0);
        // Every subset of the nodes with room.
        let mut set = all;
        while set > 0 {
            if self.suits(set) {
                return true;
            }
            set = (set - 1) & all;
        }
        false
    }
}

fn kind() -> impl Strategy<Value = u8> {
    0..5_u8
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(3000))]

    #[test]
    fn choosing_finds_a_place_exactly_if_there_is_one(
        kind in kind(),
        rooms in proptest::collection::vec(0..4_u32, 8),
        weights in proptest::collection::vec(1..3_u32, 8),
        leaves in 1..4_usize,
        min in 1..5_u32,
        extra in 0..4_u32,
        tasks in 1..14_u32,
        most in 1..3_u32,
        segment in 0..3_u32,
    ) {
        let groups: Vec<Vec<u32>> = (0..8_u32)
            .collect::<Vec<_>>()
            .chunks(leaves)
            .map(<[u32]>::to_vec)
            .collect();
        let topology = match kind {
            1 | 2 => tree(&groups),
            3 => blocks(8),
            _ => Topology::default(),
        };
        let layout = Layout {
            contiguous: kind == 0,
            spread: kind == 4,
            switches: (kind == 2).then(|| limit(most)),
            segment: if kind == 3 { segment } else { 0 },
            ..Layout::default()
        };
        let room: Vec<(u32, u32)> = (0..).zip(&rooms).filter(|(_, t)| **t > 0).map(|(n, t)| (n, *t)).collect();
        let node_tasks = 3;
        let min = if layout.segment > 0 { min * layout.segment } else { min };
        let shape = job(min, min + extra, tasks, node_tasks, layout);
        let s = scheduler(&topology, &weights);
        let found = chosen(&s, &shape, &room);
        let spec = Spec { topology: &topology, shape: &shape, room: &room };
        let large = kind == 3 && layout.segment == 0 && shape.min_nodes.max(tasks.div_ceil(3)) > 4;
        match &found {
            Some(places) => {
                let set = places.iter().fold(0, |set, (n, _)| set | 1 << n);
                prop_assert!(large || spec.suits(set), "{places:?} will not do");
                prop_assert_eq!(places.iter().map(|p| p.1).sum::<u32>(), shape.tasks);
                for (node, given) in places {
                    let free = room.iter().find(|r| r.0 == *node).unwrap().1;
                    prop_assert!(*given >= 1 && *given <= free, "{node} has {given} of {free}");
                }
            }
            None => prop_assert!(large || !spec.exists(), "there is a place"),
        }
        // More room never takes a place away: a plan made with less stays good.
        let mut roomier = room.clone();
        for node in 0..8 {
            match roomier.iter_mut().find(|r| r.0 == node) {
                Some(r) => r.1 = 3,
                None => roomier.push((node, 3)),
            }
        }
        roomier.sort_unstable();
        prop_assert!(found.is_none() || chosen(&s, &shape, &roomier).is_some());
    }
}
