//! What every node has free at most, in a table that is quick to go through. For owners that only
//! shrinks during a pass, so a node with too little need not be looked at. On a full cluster that
//! is nearly all of them, and whole blocks of nodes are passed over at once.

use crate::ids::NodeIdx;
use crate::time::Time;

/// So many nodes in a row are summed up by one entry.
pub(super) const BLOCK: usize = 64;

/// The first block that a list of nodes in increasing order has any of, those that it has, and
/// the rest of the list.
pub(super) fn first_block(list: &[NodeIdx]) -> Option<(usize, &[NodeIdx], &[NodeIdx])> {
    let block = list.first()?.idx() / BLOCK;
    // The list has no more than this many of a block.
    let near = &list[..list.len().min(BLOCK)];
    let (here, after) = list.split_at(near.partition_point(|n| n.idx() / BLOCK == block));
    Some((block, here, after))
}

/// What a node has free now, or what a job takes at least of any node it uses.
#[derive(Clone, Copy, Debug)]
pub(super) struct Top {
    pub(super) cores: u32,
    /// In MB.
    pub(super) mem: u32,
    /// Devices, or counted units, of which nothing is taken.
    pub(super) devices: u32,
    /// Every core of the node.
    pub(super) whole: bool,
    /// The node has no more than this before then.
    pub(super) next: Time,
}

impl Default for Top {
    /// Nothing, for ever.
    fn default() -> Self {
        Self {
            cores: 0,
            mem: 0,
            devices: 0,
            whole: false,
            next: Time::FAR,
        }
    }
}

impl Top {
    fn most(self, other: Self) -> Self {
        Self {
            cores: self.cores.max(other.cores),
            mem: self.mem.max(other.mem),
            devices: self.devices.max(other.devices),
            whole: self.whole || other.whole,
            next: self.next.min(other.next),
        }
    }

    /// False if it does not have as much as `least` at `at` or before.
    fn may_do(&self, least: &Self, at: Time) -> bool {
        self.next <= at
            || self.cores >= least.cores
                && self.mem >= least.mem
                && self.devices >= least.devices
                && (self.whole || !least.whole)
    }
}

/// See the module documentation.
#[derive(Clone, Debug, Default)]
pub(super) struct Tops {
    nodes: Vec<Top>,
    blocks: Vec<Top>,
    /// The most that any node has.
    all: Top,
}

fn most(some: &[Top]) -> Top {
    some.iter().copied().fold(Top::default(), Top::most)
}

impl Tops {
    /// Takes in what each node has free when a pass begins.
    pub(super) fn note(&mut self, nodes: impl Iterator<Item = Top>) {
        self.nodes.clear();
        self.nodes.extend(nodes);
        self.blocks.clear();
        self.blocks.extend(self.nodes.chunks(BLOCK).map(most));
        self.all = most(&self.blocks);
    }

    /// A job has started on a node, which has this much left.
    pub(super) fn lower(&mut self, node: NodeIdx, left: Top) {
        let Some(top) = self.nodes.get_mut(node.idx()) else {
            return;
        };
        *top = left;
        let block = node.idx() / BLOCK;
        let some = self.nodes.chunks(BLOCK).nth(block);
        self.blocks[block] = most(some.unwrap_or_default());
        self.all = most(&self.blocks);
    }

    /// False if no node has this much at `at` or before.
    pub(super) fn may_any(&self, least: &Top, at: Time) -> bool {
        self.all.may_do(least, at)
    }

    /// False if a node does not have this much at `at` or before.
    pub(super) fn may_do(&self, node: NodeIdx, least: &Top, at: Time) -> bool {
        let top = self.nodes.get(node.idx());
        top.is_none_or(|t| t.may_do(least, at))
    }

    /// Until when a node does not have this much; a long time ago if it may have it now.
    pub(super) fn since(&self, node: NodeIdx, least: &Top) -> Time {
        let past = Time(i64::MIN);
        let top = self.nodes.get(node.idx());
        let has = |t: &&Top| !t.may_do(least, past);
        top.filter(has).map_or(past, |t| t.next)
    }

    /// Those that may have this much at `at` or before, of a list of nodes in increasing order.
    pub(super) fn open(&self, list: &[NodeIdx], least: &Top, at: Time) -> Vec<NodeIdx> {
        let mut open = Vec::new();
        let mut rest = list;
        while let Some((block, here, after)) = first_block(rest) {
            if self.blocks.get(block).is_none_or(|b| b.may_do(least, at)) {
                open.extend(here.iter().filter(|n| self.may_do(**n, least, at)));
            }
            rest = after;
        }
        open
    }

    /// How many entries had to be looked at for a list, in place of its nodes.
    pub(super) const fn effort(list: &[NodeIdx]) -> usize {
        list.len() / BLOCK + 1
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn top() -> impl Strategy<Value = Top> {
        (0..4_u32, 0..4_u32, 0..3_u32, any::<bool>(), 0..9_i64).prop_map(
            |(cores, mem, devices, whole, next)| Top {
                cores,
                mem,
                devices,
                whole,
                next: Time(next),
            },
        )
    }

    proptest! {
        /// The same nodes are left as if each was asked.
        #[test]
        fn blocks_hide_nothing(
            mut nodes in proptest::collection::vec(prop_oneof![5 => Just(Top::default()), 1 => top()], 1..400),
            started in proptest::collection::vec((any::<prop::sample::Index>(), top()), 0..5),
            picked in proptest::collection::btree_set(0..400_u32, 0..300),
            least in top(),
            at in -1..4_i64,
        ) {
            let at = Time(at);
            let mut tops = Tops::default();
            tops.note(nodes.iter().copied());
            for (at, left) in started {
                let at = at.index(nodes.len());
                nodes[at] = left;
                tops.lower(NodeIdx(at as u32), left);
            }
            let picked = picked.into_iter().filter(|n| (*n as usize) < nodes.len());
            let list: Vec<NodeIdx> = picked.map(NodeIdx).collect();
            let wanted = list.iter().filter(|n| nodes[n.idx()].may_do(&least, at));
            let wanted: Vec<NodeIdx> = wanted.copied().collect();
            prop_assert_eq!(tops.open(&list, &least, at), wanted);
            let any = nodes.iter().any(|n| n.may_do(&least, at));
            prop_assert!(tops.may_any(&least, at) || !any);
        }
    }
}
