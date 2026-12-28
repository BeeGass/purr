//! The choice of counted nodes against trying every set of nodes.

use proptest::prelude::*;

use super::*;

const NODES: u32 = 7;

/// Whether these nodes can make up all counts, none of them twice.
fn makes_up(nodes: &[u32], masks: &[u32], counts: &[u32]) -> bool {
    let Some((first, rest)) = nodes.split_first() else {
        return counts.iter().all(|n| *n == 0);
    };
    // The first node counts for one of its counts, or for none.
    let used = (0..counts.len()).any(|i| {
        let mask = masks[*first as usize];
        if mask & (1 << i) == 0 || counts[i] == 0 {
            return false;
        }
        let mut less = counts.to_vec();
        less[i] -= 1;
        makes_up(rest, masks, &less)
    });
    used || makes_up(rest, masks, counts)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4000))]

    #[test]
    fn the_greedy_choice_is_the_first_set_that_makes_up_the_counts(
        masks in proptest::collection::vec(0..8_u32, NODES as usize),
        counts in proptest::collection::vec(1..3_u32, 1..4),
        size in 0..=NODES as usize,
        required in proptest::collection::btree_set(0..NODES, 0..2),
    ) {
        let order: Vec<Offer> = (0..NODES)
            .map(|i| (NodeIdx(i), 1, masks[i as usize] & ((1 << counts.len()) - 1)))
            .collect();
        let required: Vec<NodeIdx> = required.into_iter().map(NodeIdx).collect();
        let mut sorted = order.clone();
        sorted.sort_by_key(|o| (required.binary_search(&o.0).is_err(), o.0));
        let chosen = pick(&sorted, size, &counts, &required);
        let masks: Vec<u32> = order.iter().map(|o| o.2).collect();
        // Of every set of this size with the required nodes, the first in the order they are
        // offered in.
        let at = |node: u32| sorted.iter().position(|o| o.0.0 == node);
        let best = (0..1_u32 << NODES)
            .filter_map(|set| {
                let nodes: Vec<u32> = (sorted.iter().map(|o| o.0.0))
                    .filter(|i| set & (1 << i) != 0)
                    .collect();
                let has_required = required.iter().all(|r| set & (1 << r.0) != 0);
                (nodes.len() == size && has_required && makes_up(&nodes, &masks, &counts))
                    .then_some(nodes)
            })
            .min_by_key(|nodes| nodes.iter().map(|i| at(*i)).collect::<Vec<_>>());
        let chosen = chosen.map(|c| c.iter().map(|o| o.0.0).collect::<Vec<_>>());
        prop_assert_eq!(chosen, best);
    }
}
