//! Where the nodes of a start are: under one switch or in one block, on no more leaf switches
//! than the job still waits for, and in a row with `--contiguous`.

use std::collections::BTreeSet;

use purr_core::job::{Alloc, Job};
use purr_core::machine::Core;
use purr_core::time::Time;
use purr_core::topology::{Plugin, Unit};

/// A start that the network and the job's options allow.
pub(super) fn placed(core: &Core, job: &Job, alloc: &Alloc, now: Time) -> Result<(), String> {
    let (id, res) = (job.id, &job.spec.res);
    let names: Vec<&str> = alloc
        .nodes
        .iter()
        .filter_map(|n| core.state().node_names.get(n.node.idx()))
        .map(String::as_str)
        .collect();
    let topology = &core.config().topology;
    let count = |unit: &Unit| {
        let inside = names.iter().filter(|n| unit.nodes.iter().any(|m| m == *n));
        inside.count() as u32
    };
    let asked = res.switches().is_some() || res.segment().is_some();
    let ignored = res.spread() || (topology.optional && !asked);
    if names.len() <= 1 {
        return Ok(());
    }
    let wrong = |why: &str| Err(format!("job {id} on {names:?} {why}"));
    match topology.plugin {
        Plugin::Flat if res.contiguous() => {
            let all = core.config().nodes.iter();
            let mut places: Vec<usize> = all
                .enumerate()
                .filter(|(_, n)| names.contains(&n.name.as_str()))
                .map(|(i, _)| i)
                .collect();
            places.sort_unstable();
            if places.windows(2).any(|w| w[1] != w[0] + 1) {
                return wrong("is not in a row");
            }
        }
        Plugin::Tree if !ignored => {
            if !topology
                .units
                .iter()
                .any(|u| count(u) == names.len() as u32)
            {
                return wrong("spans switches that do not meet");
            }
            let longest = core.config().params.max_switch_wait;
            let since = core.state().jobs.get(id).map_or(now, |j| j.eligible);
            if let Some((most, wait)) = res.switches()
                && now < since + wait.map_or(longest, |w| w.min(longest))
            {
                let leaves = topology.units.iter().filter(|u| u.level == 0);
                let used = leaves.filter(|u| count(u) > 0).count();
                if used > most as usize {
                    return wrong(&format!("is on {used} switches, more than {most}"));
                }
            }
        }
        Plugin::Block if !ignored => {
            let level = |size: u32| topology.block_sizes.iter().position(|s| *s >= size);
            let blocks = |level: usize| {
                let width = topology.blocks_in(level);
                let units = topology.units.chunks(width);
                units.map(|b| b.iter().map(&count).sum::<u32>())
            };
            if let Some(segment) = res.segment() {
                let Some(level) = level(segment) else {
                    return wrong("has segments larger than any block");
                };
                if blocks(level).any(|n| !n.is_multiple_of(segment)) {
                    return wrong("splits a segment");
                }
            } else if let Some(level) = level(names.len() as u32) {
                let used: BTreeSet<u32> = blocks(level).filter(|n| *n > 0).collect();
                if used.len() != 1 || !used.contains(&(names.len() as u32)) {
                    return wrong("is not within one block");
                }
            }
        }
        _ => {}
    }
    Ok(())
}
