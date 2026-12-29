//! `topology.conf`: the switches of `topology/tree` and the blocks of `topology/block`.

use std::collections::{HashMap, HashSet};

use purr_core::hostlist;
use purr_core::topology::{Plugin, Unit};

use crate::ConfError;
use crate::grammar;
use crate::load::{Builder, Field, list};
use crate::syntax::{Line, Place};

/// A line of the file that names a switch or a block.
struct Entry {
    place: Place,
    name: String,
    nodes: Vec<String>,
    switches: Vec<String>,
    link_speed: u32,
}

/// `TopologyParam`.
pub(crate) fn params(b: &mut Builder, f: Field<'_>) -> Result<(), ConfError> {
    for item in list(f.text) {
        let name = item
            .split('=')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        match name.as_str() {
            "topooptional" => b.cluster.topology.optional = true,
            "dragonfly" | "routepart" | "routetree" | "blockasnoderank" | "switchasnoderank"
            | "topomaxsizeunroll" => b.notice(f.place, &item, false, "has no effect in purr"),
            _ => return Err(f.wrong()), // exhaustive-ok: matching string parameter names
        }
    }
    Ok(())
}

/// Reads the lines of the file into the cluster, whose nodes are named by `nodes` in order.
pub(crate) fn apply(
    b: &mut Builder,
    nodes: &[String],
    lines: &[Line],
    start: &Place,
) -> Result<(), ConfError> {
    let plugin = b.cluster.topology.plugin;
    let (key, what) = match plugin {
        Plugin::Flat => return Ok(()),
        Plugin::Tree => ("switchname", "switch"),
        Plugin::Block => ("blockname", "block"),
    };
    let order: HashMap<&str, usize> = nodes.iter().map(String::as_str).zip(0..).collect();
    let mut entries = Vec::new();
    for line in lines {
        entries.extend(entry(b, line, key, &order)?);
    }
    if entries.is_empty() {
        return Err(start.error(format!("topology.conf describes no {what}")));
    }
    let switch_names: Vec<_> = entries.iter().map(|e| e.name.clone()).collect();
    let names: Vec<_> = switch_names.iter().map(String::as_str).collect();
    for entry in &mut entries {
        if entry.switches.iter().any(|s| hostlist::magic(s)) {
            entry.switches = hostlist::resolve("switch", &entry.switches, &names)
                .map_err(|why| entry.place.error(why))?;
        }
    }
    let units = match plugin {
        Plugin::Flat => return Ok(()),
        Plugin::Tree => tree(&entries, nodes)?,
        Plugin::Block => blocks(&entries, &b.cluster.topology.block_sizes, start)?,
    };
    let listed: HashSet<&str> = units
        .iter()
        .flat_map(|u| &u.nodes)
        .map(String::as_str)
        .collect();
    let alone: Vec<&str> = nodes
        .iter()
        .map(String::as_str)
        .filter(|n| !listed.contains(n))
        .collect();
    if !alone.is_empty() {
        let why = format!("in no {what}: a job on such a node has no other");
        b.notice(start, &hostlist::compress(&alone), false, &why);
    }
    b.cluster.topology.units = units;
    Ok(())
}

/// One line: a switch, a block, or the sizes of the blocks.
fn entry(
    b: &mut Builder,
    line: &Line,
    key: &str,
    order: &HashMap<&str, usize>,
) -> Result<Option<Entry>, ConfError> {
    let mut e = Entry {
        place: line.place.clone(),
        name: String::new(),
        nodes: Vec::new(),
        switches: Vec::new(),
        link_speed: 1,
    };
    for (name, text) in &line.pairs {
        let place = &line.place;
        let f = Field {
            place,
            key: name,
            text,
        };
        let expand = || hostlist::expand(text).ok_or_else(|| f.wrong());
        let tree = b.cluster.topology.plugin == Plugin::Tree;
        match name.to_ascii_lowercase().as_str() {
            k if k == key => e.name.clone_from(text),
            "nodes" => {
                let mut members = expand()?;
                if hostlist::magic(text) {
                    let inventory: Vec<_> = order.keys().copied().collect();
                    members = hostlist::resolve("node", &members, &inventory)
                        .map_err(|why| place.error(why))?;
                }
                if let Some(unknown) = members.iter().find(|n| !order.contains_key(n.as_str())) {
                    return Err(place.error(format!("there is no node \"{unknown}\"")));
                }
                members.sort_unstable_by_key(|n| order.get(n.as_str()));
                members.dedup();
                e.nodes = members;
            }
            "switches" if tree => e.switches = expand()?,
            "linkspeed" if tree => e.link_speed = f.number()?,
            "blocksizes" if !tree => {
                let items = list(text);
                let sizes = items.iter().map(|s| grammar::scaled(s));
                let sizes: Option<Vec<u32>> = sizes
                    .map(|n| u32::try_from(n?).ok().filter(|n| *n > 0))
                    .collect();
                b.cluster.topology.block_sizes = sizes.ok_or_else(|| f.wrong())?;
            }
            _ => b.notice(place, name, true, "unknown; is it a typo?"),
        }
    }
    if e.name.is_empty() && (!e.nodes.is_empty() || !e.switches.is_empty()) {
        return Err(line.place.error("this line has no name"));
    }
    Ok((!e.name.is_empty()).then_some(e))
}

/// The switches, with the level of each and all the nodes below it.
fn tree(entries: &[Entry], nodes: &[String]) -> Result<Vec<Unit>, ConfError> {
    let mut named = HashMap::new();
    for (i, e) in entries.iter().enumerate() {
        if named.insert(e.name.as_str(), i).is_some() {
            return Err(e
                .place
                .error(format!("switch \"{}\" is described twice", e.name)));
        }
        if e.nodes.is_empty() == e.switches.is_empty() {
            return Err(e.place.error("a switch has either Nodes or Switches"));
        }
    }
    // GUARDRAIL-ALLOW(DA-RS-UNTRUSTED-PREALLOC): owner=ALLOC-AUDIT reason=entries has at most one item per topology.conf line bounded by MAX_FILE (16 MiB)
    let mut below: Vec<Vec<usize>> = Vec::with_capacity(entries.len());
    for e in entries {
        let found = e.switches.iter().map(|s| {
            let unknown = || e.place.error(format!("there is no switch \"{s}\""));
            named.get(s.as_str()).copied().ok_or_else(unknown)
        });
        below.push(found.collect::<Result<_, _>>()?);
    }
    // A level is one more than the highest below, so each round settles some of them.
    let mut level: Vec<Option<u32>> = entries
        .iter()
        .map(|e| e.switches.is_empty().then_some(0))
        .collect();
    let mut under: Vec<HashSet<&str>> = entries
        .iter()
        .map(|e| e.nodes.iter().map(String::as_str).collect())
        .collect();
    loop {
        let ready = |i: usize| level[i].is_none() && below[i].iter().all(|c| level[*c].is_some());
        let Some(i) = (0..entries.len()).find(|i| ready(*i)) else {
            break;
        };
        level[i] = below[i]
            .iter()
            .filter_map(|c| level[*c])
            .max()
            .map(|l| l + 1);
        let all: HashSet<&str> = below[i].iter().flat_map(|c| under[*c].clone()).collect();
        under[i] = all;
    }
    entries
        .iter()
        .zip(level)
        .zip(under)
        .map(|((e, level), under)| {
            let loops = || e.place.error("the switches below form a loop");
            let in_order = nodes.iter().filter(|n| under.contains(n.as_str()));
            Ok(Unit {
                name: e.name.clone(),
                nodes: in_order.cloned().collect(),
                switches: e.switches.clone(),
                level: level.ok_or_else(loops)?,
                link_speed: e.link_speed,
            })
        })
        .collect()
}

/// The base blocks, in the order of the file.
fn blocks(entries: &[Entry], sizes: &[u32], start: &Place) -> Result<Vec<Unit>, ConfError> {
    let Some(base) = sizes.first().copied() else {
        return Err(start.error("topology/block needs BlockSizes in topology.conf"));
    };
    let doubles = |pair: &[u32]| {
        pair[1] > pair[0]
            && pair[1].is_multiple_of(pair[0])
            && (pair[1] / pair[0]).is_power_of_two()
    };
    if !sizes.windows(2).all(doubles) {
        let why = "each of BlockSizes is to be the one before times a power of two";
        return Err(start.error(why));
    }
    let mut names = HashSet::new();
    let mut taken = HashSet::new();
    entries
        .iter()
        .map(|e| {
            if !names.insert(e.name.as_str()) {
                return Err(e
                    .place
                    .error(format!("block \"{}\" is described twice", e.name)));
            }
            if let Some(twice) = e.nodes.iter().find(|n| !taken.insert(n.as_str())) {
                return Err(e.place.error(format!("node \"{twice}\" is in two blocks")));
            }
            if e.nodes.len() < base as usize {
                let why = format!("a block has at least {base} nodes, the first of BlockSizes");
                return Err(e.place.error(why));
            }
            Ok(Unit {
                name: e.name.clone(),
                nodes: e.nodes.clone(),
                switches: Vec::new(),
                level: 0,
                link_speed: 1,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests;
