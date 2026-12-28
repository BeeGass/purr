//! Random networks and placement requests, for the histories and the fuzzer.

use purr_core::spec::Extras;
use purr_core::time::Span;
use purr_core::topology::{Plugin, Topology, Unit};

use crate::rng::Rng;

/// A tree of switches or a set of blocks over these nodes.
pub(crate) fn topology(rng: &mut Rng, names: &[String]) -> Topology {
    let unit = |name: String, level: u32, nodes: &[String], switches: Vec<String>| Unit {
        name,
        nodes: nodes.to_vec(),
        switches,
        level,
        link_speed: 1,
    };
    if rng.percent(60) {
        let width = 1 + rng.below(2) as usize;
        let mut units: Vec<Unit> = names
            .chunks(width)
            .enumerate()
            .map(|(i, nodes)| unit(format!("leaf{i}"), 0, nodes, Vec::new()))
            .collect();
        // Without one above them the leaves are apart.
        if rng.percent(80) && units.len() > 1 {
            let below = units.iter().map(|u| u.name.clone()).collect();
            units.push(unit("top".into(), 1, names, below));
        }
        Topology {
            plugin: Plugin::Tree,
            optional: rng.percent(10),
            units,
            block_sizes: Vec::new(),
        }
    } else {
        let base = if names.len().is_multiple_of(2) && rng.percent(50) {
            2
        } else {
            1
        };
        let units = names
            .chunks(base)
            .enumerate()
            .map(|(i, nodes)| unit(format!("b{i}"), 0, nodes, Vec::new()))
            .collect();
        let base = base as u32;
        let mut block_sizes = vec![base, 2 * base];
        if rng.percent(50) {
            block_sizes.push(4 * base);
        }
        Topology {
            plugin: Plugin::Block,
            optional: rng.percent(10),
            units,
            block_sizes,
        }
    }
}

/// Some of what a job can ask about where its nodes are, now and then.
pub(crate) fn placement(rng: &mut Rng, extras: &mut Extras) {
    if rng.percent(5) {
        let wait = rng.percent(70).then(|| Span::from_secs(rng.range(0, 60)));
        extras.switches = Some((1 + rng.below(2) as u32, wait));
    }
    if rng.percent(4) {
        extras.segment = Some(1 + rng.below(2) as u32);
    }
    extras.contiguous = rng.percent(5);
    extras.spread = rng.percent(5);
}
