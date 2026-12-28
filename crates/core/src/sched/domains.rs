//! Compile the intersection into the existing matching-OR mechanism. This
//! makes now, backfill, spare placement and forecasts enforce the same rule.

use super::shape::{Candidates, Shape};
use super::{Impossible, NodeIdx, Scheduler};
use crate::domains::{Bound, width};
use std::collections::BTreeMap;

const ALTERNATIVES: usize = 4096;
const REFERENCES: usize = 1 << 20;

fn too_many() -> Impossible {
    Impossible::Topology(
        "domain intersection too large, narrow the partition or constrain candidate nodes".into(),
    )
}

#[test]
fn all_and_only_admissible_subsets_are_covered() {
    for n in 1usize..=9 {
        for k in 1..=n {
            let mut chosen = std::collections::BTreeSet::new();
            combinations(n, k, |indices| {
                let mask = indices.iter().fold(0usize, |m, &i| m | (1 << i));
                assert!(chosen.insert(mask));
                Ok(())
            })
            .unwrap();
            for request in 0usize..1 << n {
                let covered = chosen.iter().any(|allowed| request & !allowed == 0);
                assert_eq!(covered, request.count_ones() <= k as u32);
            }
        }
    }
}

/// All k-subsets of [0,n), visiting one at a time. Output and work limits
/// apply across the entire request, including discarded intersections.
fn combinations(
    n: usize,
    k: usize,
    mut visit: impl FnMut(&[usize]) -> Result<(), Impossible>,
) -> Result<(), Impossible> {
    if k == 0 || k > n {
        return Ok(());
    }
    let mut indices: Vec<usize> = (0..k).collect();
    loop {
        visit(&indices)?;
        let Some(i) = (0..k).rev().find(|&i| indices[i] < n - k + i) else {
            break;
        };
        indices[i] += 1;
        for j in i + 1..k {
            indices[j] = indices[j - 1] + 1;
        }
    }
    Ok(())
}

impl Scheduler {
    pub(super) fn restrict_domains(
        &self,
        shape: &mut Shape,
        bounds: &[Bound],
    ) -> Result<(), Impossible> {
        if bounds.is_empty() || shape.is_single_node() {
            return Ok(());
        }
        let mut work = 0usize;
        let mut steps = 0usize;
        let mut lists = shape
            .alternatives()
            .map_or_else(|| vec![shape.candidates.clone()], <[Candidates]>::to_vec);
        for bound in bounds {
            let mut next = Vec::new();
            for list in lists {
                let mut groups = BTreeMap::<&str, Vec<NodeIdx>>::new();
                for &i in list.iter() {
                    if let Some(tag) = bound.location(&self.nodes[i.idx()].features) {
                        groups.entry(tag).or_default().push(i);
                    }
                }
                if groups.len() <= bound.max as usize || shape.max_nodes <= bound.max {
                    next.push(list);
                    continue;
                }
                let choices: Vec<_> = groups.into_values().collect();
                let k = width(choices.len(), bound.max);
                combinations(choices.len(), k, |subset| {
                    steps += 1;
                    let size: usize = subset.iter().map(|&i| choices[i].len()).sum();
                    work = work.saturating_add(size);
                    if steps > ALTERNATIVES || work > REFERENCES {
                        return Err(too_many());
                    }
                    if size < shape.min_nodes as usize {
                        return Ok(());
                    }
                    let mut nodes: Vec<_> = subset
                        .iter()
                        .flat_map(|&i| choices[i].iter().copied())
                        .collect();
                    nodes.sort_unstable();
                    if shape
                        .required
                        .iter()
                        .all(|n| nodes.binary_search(n).is_ok())
                    {
                        next.push(Candidates(nodes.into()));
                    }
                    Ok(())
                })?;
            }
            lists = next;
            if lists.is_empty() {
                return Err(Impossible::Topology(format!(
                    "no placement satisfies the {} domain limit",
                    bound.layer
                )));
            }
        }
        shape.set_extras(|e| {
            e.together.get_or_insert_with(Default::default).alternatives = lists.into();
        });
        Ok(())
    }
}
