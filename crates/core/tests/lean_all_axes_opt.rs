//! Stage-1 conformance tests linking `purr-core` broadcast relay, byte-slice framing,
//! and energy interval accounting to `PurrProofs/PipelinedTreeBcastOpt.lean` and
//! `PurrProofs/SharedGpuAndFastBootOpt.lean`.

use std::collections::{BTreeMap, BTreeSet};

use proptest::prelude::*;
use purr_core::ids::JobId;
use purr_core::job::Energy;
use purr_core::step::{FileRelaySpec, FileSpec, Knock, ToStep, partition_relay_targets};
use serde::Serialize;

/// Recursively simulates K-ary relay fan-out using live [`partition_relay_targets`], returning
/// `(visited_nodes_in_delivery_order, max_hop_depth)`.
fn collect_recursive_relay(targets: &[String], treewidth: u16) -> (Vec<String>, usize) {
    let groups = partition_relay_targets(targets, treewidth);
    if groups.is_empty() {
        return (Vec::new(), 0);
    }
    let mut visited = Vec::with_capacity(targets.len());
    let mut max_depth = 1_usize;
    for (child_root, sub_targets) in groups {
        visited.push(child_root);
        let (sub_visited, sub_depth) = collect_recursive_relay(&sub_targets, treewidth);
        visited.extend(sub_visited);
        max_depth = max_depth.max(1 + sub_depth);
    }
    (visited, max_depth)
}

/// Smallest `d` such that `sum_{i=1..=d} width^i >= target_count`.
fn theoretical_relay_depth_bound(target_count: usize, width: usize) -> usize {
    if target_count == 0 {
        return 0;
    }
    if width <= 1 {
        return target_count;
    }
    let mut depth = 0_usize;
    let mut capacity = 0_usize;
    let mut level = 1_usize;
    while capacity < target_count {
        depth += 1;
        level = level.saturating_mul(width);
        capacity = capacity.saturating_add(level);
    }
    depth
}

#[test]
fn kary_relay_partition_conforms_to_pipelined_tree_bcast_theorems() {
    for node_count in 0_usize..=128 {
        let targets: Vec<String> = (0..node_count).map(|idx| format!("n{idx:03}")).collect();
        let expected_set: BTreeSet<String> = targets.iter().cloned().collect();

        for raw_width in [0_u16, 1, 2, 3, 4, 8, 16, 32, 64] {
            let eff_width = usize::from(raw_width.max(1));
            let groups = partition_relay_targets(&targets, raw_width);

            // Theorem `partitionSubtrees_fanout_le`: top-level fan-out never exceeds K.
            assert!(
                groups.len() <= eff_width,
                "fanout={} exceeded eff_width={} for N={}",
                groups.len(),
                eff_width,
                node_count
            );

            // Theorems `partitionSubtrees_member_nodup` & `partitionSubtrees_pairwise_disjoint`:
            // sibling subtrees are pairwise disjoint and no child root appears in its descendants.
            let mut union_members = BTreeSet::new();
            let mut total_members = 0_usize;
            for (child_root, descendants) in &groups {
                assert!(
                    !descendants.contains(child_root),
                    "child_root {child_root} appeared in its own descendants"
                );
                assert!(
                    union_members.insert(child_root.clone()),
                    "duplicate child_root {child_root} across sibling subtrees"
                );
                total_members += 1;
                for desc in descendants {
                    assert!(
                        union_members.insert(desc.clone()),
                        "duplicate descendant {desc} across sibling subtrees"
                    );
                    total_members += 1;
                }
            }
            assert_eq!(total_members, node_count);
            assert_eq!(union_members, expected_set);

            // Theorems `collectRelayedNodes_nodup` & `collectRelayedNodes_single_delivery`:
            // recursive relay delivers to every target node exactly once within logarithmic depth.
            let (delivered, max_depth) = collect_recursive_relay(&targets, raw_width);
            assert_eq!(delivered.len(), node_count);
            let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
            for node in &delivered {
                *counts.entry(node.as_str()).or_default() += 1;
            }
            assert_eq!(counts.len(), node_count);
            assert!(counts.values().all(|&c| c == 1));

            let bound = theoretical_relay_depth_bound(node_count, eff_width);
            assert!(
                max_depth <= bound,
                "max_depth={max_depth} exceeded theoretical bound={bound} for N={node_count}, K={eff_width}"
            );
        }
    }
}

#[test]
fn byte_vec_wire_framing_is_bit_identical_to_legacy_postcard_vec()
-> Result<(), Box<dyn std::error::Error>> {
    #[derive(Serialize)]
    struct LegacyVec {
        data: Vec<u8>,
    }

    #[derive(Serialize)]
    struct LegacyTaggedVec {
        tag: u32,
        data: Vec<u8>,
    }

    for len in [0_usize, 1, 15, 127, 128, 255, 4096, 65_536] {
        let payload: Vec<u8> = (0..len)
            .map(|i| (i.wrapping_mul(37) & 0xFF) as u8)
            .collect();

        // Variant 0: `ToStep::Stdin(Vec<u8>)`
        let mut expected_stdin = vec![0_u8];
        expected_stdin.extend(postcard::to_stdvec(&LegacyVec {
            data: payload.clone(),
        })?);
        let fast_stdin = postcard::to_stdvec(&ToStep::Stdin(payload.clone()))?;
        assert_eq!(fast_stdin, expected_stdin);
        assert_eq!(
            postcard::from_bytes::<ToStep>(&fast_stdin)?,
            ToStep::Stdin(payload.clone())
        );

        // Variant 5: `ToStep::StdinFor(u32, Vec<u8>)`
        let mut expected_for = vec![5_u8];
        expected_for.extend(postcard::to_stdvec(&LegacyTaggedVec {
            tag: 7,
            data: payload.clone(),
        })?);
        let fast_for = postcard::to_stdvec(&ToStep::StdinFor(7, payload.clone()))?;
        assert_eq!(fast_for, expected_for);
        assert_eq!(
            postcard::from_bytes::<ToStep>(&fast_for)?,
            ToStep::StdinFor(7, payload.clone())
        );

        // Variant 8: `ToStep::X11Data { channel: u32, data: Vec<u8> }`
        let mut expected_x11 = vec![8_u8];
        expected_x11.extend(postcard::to_stdvec(&LegacyTaggedVec {
            tag: 19,
            data: payload.clone(),
        })?);
        let fast_x11 = postcard::to_stdvec(&ToStep::X11Data {
            channel: 19,
            data: payload.clone(),
        })?;
        assert_eq!(fast_x11, expected_x11);
        assert_eq!(
            postcard::from_bytes::<ToStep>(&fast_x11)?,
            ToStep::X11Data {
                channel: 19,
                data: payload.clone(),
            }
        );

        // Variant 10: `ToStep::StdinLz4 { raw_len: u32, data: Vec<u8> }`
        let raw_len = u32::try_from(len)?;
        let mut expected_lz4 = vec![10_u8];
        expected_lz4.extend(postcard::to_stdvec(&LegacyTaggedVec {
            tag: raw_len,
            data: payload.clone(),
        })?);
        let fast_lz4 = postcard::to_stdvec(&ToStep::StdinLz4 {
            raw_len,
            data: payload.clone(),
        })?;
        assert_eq!(fast_lz4, expected_lz4);
        assert_eq!(
            postcard::from_bytes::<ToStep>(&fast_lz4)?,
            ToStep::StdinLz4 {
                raw_len,
                data: payload,
            }
        );
    }

    let knock = Knock::FileRelay(Box::new(FileRelaySpec {
        spec: FileSpec {
            job: JobId(77),
            path: "/tmp/verified.bin".to_owned(),
            mode: 0o755,
            size: 1_048_576,
            times: Some((1_700_000_000, 1_700_000_123)),
            force: true,
            make_dir: true,
            remove: false,
        },
        treewidth: 16,
        targets: (1..64).map(|i| format!("n{i:03}")).collect(),
    }));
    let encoded = postcard::to_stdvec(&knock)?;
    let decoded: Knock = postcard::from_bytes(&encoded)?;
    assert_eq!(decoded, knock);
    Ok(())
}

/// Evaluates the proportional stranger-discounted GPU energy formula proven in
/// `SharedGpuAndFastBootOpt.lean` on top of live [`Energy::between`] interval validation.
fn proportional_shared_energy(
    before_mj: u64,
    after_mj: u64,
    elapsed_us: u64,
    observations: &[(Option<u32>, u64, bool)],
) -> BTreeMap<u32, u64> {
    let mut attributed = BTreeMap::new();
    let Some(interval) = Energy::between(before_mj, after_mj, elapsed_us) else {
        return attributed;
    };
    let total_weight: u128 = observations
        .iter()
        .fold(0_u128, |acc, &(_, w, _)| acc.saturating_add(u128::from(w)));
    if total_weight == 0 {
        return attributed;
    }
    let mut eligible_runs = BTreeSet::new();
    for &(owner, _, full_interval) in observations {
        if let Some(run_id) = owner
            && full_interval
        {
            eligible_runs.insert(run_id);
        }
    }
    for run_id in eligible_runs {
        let run_weight: u128 = observations
            .iter()
            .filter(|&&(owner, _, full)| owner == Some(run_id) && full)
            .fold(0_u128, |acc, &(_, w, _)| acc.saturating_add(u128::from(w)));
        let share = (u128::from(interval.mj) * run_weight) / total_weight;
        let mj = u64::try_from(share).unwrap_or(interval.mj);
        attributed.insert(run_id, mj);
    }
    attributed
}

#[test]
fn shared_gpu_energy_conservation_and_stranger_discount_lockstep() {
    // Counter reset (`after < before`), zero elapsed, and stale gap (`> 5_000_000` us) return zero.
    let sample_obs = vec![(Some(1_u32), 40_u64, true), (None, 60_u64, true)];
    assert_eq!(Energy::between(500, 400, 1_000_000), None);
    assert_eq!(Energy::between(500, 600, 0), None);
    assert_eq!(Energy::between(500, 600, 5_000_001), None);
    assert!(proportional_shared_energy(500, 400, 1_000_000, &sample_obs).is_empty());
    assert!(proportional_shared_energy(500, 600, 0, &sample_obs).is_empty());
    assert!(proportional_shared_energy(500, 600, 5_000_001, &sample_obs).is_empty());

    // Exact match with the concrete Lean `decide` witness in `SharedGpuAndFastBootOpt.lean`:
    // runs 1 (w=30, full), 2 (w=20, full), stranger (w=50, full), run 3 (w=10, mid-interval);
    // totalWeight = 110, deltaMj = 110 -> run 1 gets 30 mJ, run 2 gets 20 mJ, run 3 gets 0 mJ.
    let lean_witness = vec![
        (Some(1_u32), 30_u64, true),
        (Some(2_u32), 20_u64, true),
        (None, 50_u64, true),
        (Some(3_u32), 10_u64, false),
    ];
    let out = proportional_shared_energy(1_000, 1_110, 1_000_000, &lean_witness);
    assert_eq!(out.get(&1).copied(), Some(30));
    assert_eq!(out.get(&2).copied(), Some(20));
    assert_eq!(out.get(&3).copied(), None);

    // Sole full-interval owner receives exact `delta_mj`.
    let sole = vec![(Some(9_u32), 48_u64, true)];
    let sole_out = proportional_shared_energy(2_000, 2_825, 500_000, &sole);
    assert_eq!(sole_out.get(&9).copied(), Some(825));
}

proptest! {
    #[test]
    fn proptest_shared_energy_never_overbills_and_discounts_strangers(
        before_mj in 0_u64..10_000_000,
        delta_mj in 0_u64..5_000_000,
        elapsed_us in 1_u64..=5_000_000,
        obs in proptest::collection::vec(
            (prop::option::of(1_u32..=6), 1_u64..=100, any::<bool>()),
            1..=16,
        ),
    ) {
        let after_mj = before_mj + delta_mj;
        let out = proportional_shared_energy(before_mj, after_mj, elapsed_us, &obs);
        let sum_attributed: u128 = out.values().fold(0_u128, |acc, &v| acc + u128::from(v));

        // Theorem `proportional_energy_conserved`: sum <= delta_mj.
        prop_assert!(sum_attributed <= u128::from(delta_mj));

        // Theorem `stranger_discount_bound`: sum <= delta_mj * (total - stranger) / total.
        let total_w: u128 = obs.iter().fold(0_u128, |acc, &(_, w, _)| acc + u128::from(w));
        let stranger_w: u128 = obs
            .iter()
            .filter(|&&(owner, _, _)| owner.is_none())
            .fold(0_u128, |acc, &(_, w, _)| acc + u128::from(w));
        let cap = (u128::from(delta_mj) * (total_w - stranger_w)) / total_w;
        prop_assert!(sum_attributed <= cap);
    }
}
