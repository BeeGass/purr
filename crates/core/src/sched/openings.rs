//! Until when each node is there for jobs without a reservation, in a table that is quick to go
//! through. In the last hours before all nodes are maintained nothing that is waiting fits, and
//! neither every job nor every node should have to be looked at to say so.

use super::tops::{BLOCK, first_block};
use crate::ids::NodeIdx;
use crate::time::Time;

/// Of a node that is out of service.
pub(super) const NEVER: Time = Time(i64::MIN);

/// See the module documentation.
#[derive(Clone, Debug, Default)]
pub(super) struct Openings {
    nodes: Vec<Time>,
    /// The latest of so many nodes in a row.
    blocks: Vec<Time>,
    /// The latest of all.
    all: Option<Time>,
}

impl Openings {
    /// Takes in until when each node is there.
    pub(super) fn note(&mut self, nodes: impl Iterator<Item = Time>) {
        self.nodes.clear();
        self.nodes.extend(nodes);
        let latest = |some: &[Time]| some.iter().copied().max().unwrap_or(NEVER);
        self.blocks.clear();
        self.blocks.extend(self.nodes.chunks(BLOCK).map(latest));
        self.all = self.blocks.iter().copied().max();
    }

    /// False if no node is there until a time.
    pub(super) fn is_any_open(&self, until: Time) -> bool {
        self.all.is_some_and(|all| all >= until)
    }

    /// Those nodes of a list in increasing order that are there at least until a time. Adds to
    /// `looked` how many entries of the table that takes.
    pub(super) fn open<'a>(
        &'a self,
        list: &'a [NodeIdx],
        until: Time,
        looked: &'a mut usize,
    ) -> impl Iterator<Item = NodeIdx> + 'a {
        let mut here: &[NodeIdx] = &[];
        let mut rest = if self.is_any_open(until) { list } else { &[] };
        std::iter::from_fn(move || {
            loop {
                *looked += 1;
                if let Some((node, more)) = here.split_first() {
                    here = more;
                    if self.nodes.get(node.idx()).is_some_and(|t| *t >= until) {
                        return Some(*node);
                    }
                } else {
                    let (block, these, after) = first_block(rest)?;
                    rest = after;
                    if self.blocks.get(block).is_some_and(|t| *t >= until) {
                        here = these;
                    }
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    proptest! {
        /// The same nodes are found as if each was asked, and few are asked in vain.
        #[test]
        fn blocks_hide_nothing(
            nodes in proptest::collection::vec(
                prop_oneof![5 => Just(NEVER), 1 => (0..9_i64).prop_map(Time)],
                1..400,
            ),
            picked in proptest::collection::btree_set(0..400_u32, 0..300),
            until in 0..9_i64,
        ) {
            let until = Time(until);
            let mut table = Openings::default();
            table.note(nodes.iter().copied());
            let picked = picked.into_iter().filter(|n| (*n as usize) < nodes.len());
            let list: Vec<NodeIdx> = picked.map(NodeIdx).collect();
            let wanted = list.iter().copied().filter(|n| nodes[n.idx()] >= until);
            let wanted: Vec<NodeIdx> = wanted.collect();
            let mut looked = 0;
            let found: Vec<NodeIdx> = table.open(&list, until, &mut looked).collect();
            prop_assert_eq!(&found, &wanted);
            prop_assert!(looked <= list.len() + nodes.len() / BLOCK + 2);
            if nodes.iter().all(|t| *t < until) {
                prop_assert_eq!(looked, 1);
            }
        }
    }
}
