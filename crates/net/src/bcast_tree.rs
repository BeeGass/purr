//! Deterministic K-ary broadcast tree planner for `sbcast` and `srun --bcast`.
//!
//! Produces level-ordered `(parent, children)` waves rooted at the first node so fan-out
//! depth stays bounded by `ceil(log_K((K - 1) * N + 1))`, every non-root node has exactly
//! one parent, the graph is acyclic, and every unique input node is covered.

use std::collections::BTreeSet;

/// Default Slurm-compatible broadcast fan-out tree width.
pub const DEFAULT_TREEWIDTH: usize = 16;

/// Requested broadcast fan-out mode (`--treewidth=N` or `--treewidth=off`).
// EXHAUSTIVE-CLOSED-DOMAIN: closed 2-mode Slurm treewidth specification (bounded K-ary vs flat)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Treewidth {
    /// Bounded K-ary tree fan-out (clamped to at least `1` when planning).
    Width(usize),
    /// Flat single-wave fan-out from the root to all other nodes (`--treewidth=off`).
    Off,
}

impl Default for Treewidth {
    fn default() -> Self {
        Self::Width(DEFAULT_TREEWIDTH)
    }
}

/// Level-ordered K-ary broadcast tree over a set of unique target node names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BcastTreePlan {
    /// Root node that initiates the fan-out (`None` when the target list is empty).
    pub root: Option<String>,
    /// Effective branching factor used to build the tree (always `>= 1`).
    pub treewidth: usize,
    /// Level-ordered waves of `(parent, children)` forwarding lists.
    pub waves: Vec<Vec<(String, Vec<String>)>>,
    node_count: usize,
}

impl BcastTreePlan {
    /// Builds a deterministic K-ary broadcast tree over `nodes`, clamping `treewidth >= 1`.
    /// Duplicate node names are deduplicated while preserving first-seen order.
    #[must_use]
    pub fn build(nodes: &[String], treewidth: usize) -> Self {
        let unique = deduplicate(nodes);
        let width = treewidth.max(1);
        let Some((first, rest)) = unique.split_first() else {
            return Self {
                root: None,
                treewidth: width,
                waves: Vec::new(),
                node_count: 0,
            };
        };

        let mut waves = Vec::new();
        let mut frontier = vec![first.clone()];
        let mut cursor = 0_usize;
        while cursor < rest.len() {
            let mut wave = Vec::new();
            let mut next_frontier = Vec::new();
            for parent in frontier {
                if cursor >= rest.len() {
                    break;
                }
                let take = width.min(rest.len() - cursor);
                let children: Vec<String> = rest[cursor..cursor + take].to_vec();
                cursor += take;
                next_frontier.extend(children.iter().cloned());
                wave.push((parent, children));
            }
            waves.push(wave);
            frontier = next_frontier;
        }

        Self {
            root: Some(first.clone()),
            treewidth: width,
            waves,
            node_count: unique.len(),
        }
    }

    /// Builds a flat single-wave broadcast plan (`--treewidth=off`).
    #[must_use]
    pub fn build_flat(nodes: &[String]) -> Self {
        let unique = deduplicate(nodes);
        let width = unique.len().saturating_sub(1).max(1);
        Self::build(&unique, width)
    }

    /// Builds a plan according to a [`Treewidth`] mode.
    #[must_use]
    pub fn build_with_mode(nodes: &[String], mode: Treewidth) -> Self {
        match mode {
            Treewidth::Width(k) => Self::build(nodes, k),
            Treewidth::Off => Self::build_flat(nodes),
        }
    }

    /// Number of forwarding waves below the root (`0` for 0 or 1 nodes).
    #[must_use]
    pub fn depth(&self) -> usize {
        self.waves.len()
    }

    /// Total number of unique nodes covered by the plan.
    #[must_use]
    pub const fn node_count(&self) -> usize {
        self.node_count
    }

    /// Returns the ordered delivery waves starting with `[root]` (if non-empty), followed
    /// by each forwarding wave's child nodes.
    #[must_use]
    pub fn wave_targets(&self) -> Vec<Vec<String>> {
        let Some(root) = &self.root else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity((self.waves.len() + 1).min(1 << 16));
        out.push(vec![root.clone()]);
        for wave in &self.waves {
            let targets: Vec<String> = wave
                .iter()
                .flat_map(|(_, children)| children.iter().cloned())
                .collect();
            if !targets.is_empty() {
                out.push(targets);
            }
        }
        out
    }

    /// Exact integer upper bound `ceil(log_K((K - 1) * N + 1))` for `K >= 2`, or
    /// `N.saturating_sub(1)` for the degenerate chain case `K <= 1`.
    #[must_use]
    pub fn max_theoretical_depth(node_count: usize, treewidth: usize) -> usize {
        if node_count <= 1 {
            return 0;
        }
        let k = treewidth.max(1);
        if k == 1 {
            return node_count - 1;
        }
        let target = u128::try_from(k - 1)
            .unwrap_or(u128::MAX)
            .saturating_mul(u128::try_from(node_count).unwrap_or(u128::MAX))
            .saturating_add(1);
        let base = u128::try_from(k).unwrap_or(u128::MAX);
        let mut power = 1_u128;
        let mut depth = 0_usize;
        while power < target {
            power = power.saturating_mul(base);
            depth += 1;
        }
        depth
    }

    /// Verifies single-parent acyclicity, valid parent ordering across waves, and exact
    /// coverage of all unique nodes.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        let Some(root) = &self.root else {
            return self.waves.is_empty() && self.node_count == 0;
        };
        let mut seen = BTreeSet::new();
        seen.insert(root.as_str());
        let mut expected_parents = BTreeSet::new();
        expected_parents.insert(root.as_str());
        for wave in &self.waves {
            let mut next_parents = BTreeSet::new();
            for (parent, children) in wave {
                if !expected_parents.contains(parent.as_str()) {
                    return false;
                }
                if children.len() > self.treewidth {
                    return false;
                }
                for child in children {
                    if !seen.insert(child.as_str()) {
                        return false;
                    }
                    next_parents.insert(child.as_str());
                }
            }
            expected_parents = next_parents;
        }
        seen.len() == self.node_count
    }
}

fn deduplicate(nodes: &[String]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(nodes.len().min(1 << 16));
    for node in nodes {
        if seen.insert(node.as_str()) {
            out.push(node.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(count: usize) -> Vec<String> {
        (0..count).map(|i| format!("n{i}")).collect()
    }

    #[test]
    fn kary_plan_satisfies_depth_acyclicity_and_coverage() {
        let empty = BcastTreePlan::build(&[], 4);
        assert_eq!(empty.root, None);
        assert_eq!(empty.depth(), 0);
        assert!(empty.is_valid());

        let single = BcastTreePlan::build(&names(1), 4);
        assert_eq!(single.root.as_deref(), Some("n0"));
        assert_eq!(single.depth(), 0);
        assert!(single.is_valid());

        // Zero treewidth clamps to 1 (chain).
        let chain = BcastTreePlan::build(&names(4), 0);
        assert_eq!(chain.treewidth, 1);
        assert_eq!(chain.depth(), 3);
        assert!(chain.is_valid());

        // 7 nodes, K=2: n0 -> [n1, n2], then n1 -> [n3, n4], n2 -> [n5, n6].
        let binary = BcastTreePlan::build(&names(7), 2);
        assert_eq!(binary.depth(), 2);
        assert!(binary.is_valid());
        assert_eq!(
            binary.waves,
            vec![
                vec![("n0".into(), vec!["n1".into(), "n2".into()])],
                vec![
                    ("n1".into(), vec!["n3".into(), "n4".into()]),
                    ("n2".into(), vec!["n5".into(), "n6".into()]),
                ],
            ]
        );
        assert_eq!(
            binary.wave_targets(),
            vec![
                vec!["n0".to_owned()],
                vec!["n1".to_owned(), "n2".to_owned()],
                vec![
                    "n3".to_owned(),
                    "n4".to_owned(),
                    "n5".to_owned(),
                    "n6".to_owned()
                ],
            ]
        );

        // Broad sweep over N and K checking theoretical depth bound, acyclicity, coverage.
        for k in [1, 2, 3, 5, DEFAULT_TREEWIDTH, 64] {
            for n in [0, 1, 2, 7, 16, 17, 50, 128] {
                let plan = BcastTreePlan::build(&names(n), k);
                assert!(plan.is_valid(), "n={n} k={k}");
                assert_eq!(plan.node_count(), n);
                assert!(
                    plan.depth() <= BcastTreePlan::max_theoretical_depth(n, k),
                    "n={n} k={k} depth={} bound={}",
                    plan.depth(),
                    BcastTreePlan::max_theoretical_depth(n, k)
                );
            }
        }

        // Flat fan-out (`--treewidth=off`) completes in a single forwarding wave.
        let flat = BcastTreePlan::build_with_mode(&names(30), Treewidth::Off);
        assert_eq!(flat.depth(), 1);
        assert!(flat.is_valid());
        assert_eq!(flat.waves[0][0].1.len(), 29);

        // Duplicates are deduplicated while keeping single-parent acyclicity.
        let dupes = vec![
            "a".to_owned(),
            "b".to_owned(),
            "a".to_owned(),
            "c".to_owned(),
            "b".to_owned(),
        ];
        let dedup_plan = BcastTreePlan::build(&dupes, 2);
        assert_eq!(dedup_plan.node_count(), 3);
        assert!(dedup_plan.is_valid());
    }
}
