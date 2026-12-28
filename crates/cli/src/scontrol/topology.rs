//! `scontrol show topology`: the switches of a tree, or the blocks and the larger blocks that
//! they make up, as Slurm lists them.

use purr_core::hostlist::compress;
use purr_core::topology::{Plugin, Topology};

use super::Scontrol;
use crate::ctl::Controller;
use crate::json::Json;
use crate::text;

/// A switch or block as it is listed.
struct Listed {
    /// `SwitchName`, `BlockName` or `AggregatedBlock`.
    kind: &'static str,
    name: String,
    /// The level of a switch, or the planned size of a block.
    level: u32,
    index: usize,
    link_speed: u32,
    nodes: Vec<String>,
    switches: Vec<String>,
}

fn listed(topology: &Topology) -> Vec<Listed> {
    let block = topology.plugin == Plugin::Block;
    let size = |level: usize| topology.block_sizes.get(level).copied().unwrap_or(0);
    let mut all: Vec<Listed> = topology
        .units
        .iter()
        .enumerate()
        .map(|(index, unit)| Listed {
            kind: if block { "BlockName" } else { "SwitchName" },
            name: unit.name.clone(),
            level: if block { size(0) } else { unit.level },
            index,
            link_speed: unit.link_speed,
            nodes: unit.nodes.clone(),
            switches: unit.switches.clone(),
        })
        .collect();
    let levels = if block { topology.block_sizes.len() } else { 0 };
    for level in 1..levels {
        for base in topology.units.chunks(topology.blocks_in(level)) {
            let names: Vec<&str> = base.iter().map(|u| u.name.as_str()).collect();
            all.push(Listed {
                kind: "AggregatedBlock",
                name: compress(&names),
                level: size(level),
                index: all.len(),
                link_speed: 1,
                nodes: base.iter().flat_map(|u| u.nodes.clone()).collect(),
                switches: Vec::new(),
            });
        }
    }
    all
}

/// True if an argument asks for this one: `node=n1`, `switch=s1`, `block=b1`, or a name of
/// either kind alone.
fn asked(entry: &Listed, by: &str, names: &[String]) -> bool {
    let node = entry.nodes.iter().any(|n| crate::glob::any(names, n));
    let named = crate::glob::any(names, &entry.name);
    match by {
        "node" => node,
        "switch" | "block" | "unit" => named,
        _ => node || named,
    }
}

fn line(entry: &Listed) -> String {
    let names: Vec<&str> = entry.nodes.iter().map(String::as_str).collect();
    let nodes = compress(&names);
    let name = text::safe(&entry.name);
    let mut out = match entry.kind {
        "SwitchName" => format!(
            "SwitchName={name} Level={} LinkSpeed={} Nodes={nodes}",
            entry.level, entry.link_speed
        ),
        kind => format!(
            "{kind}={name} BlockIndex={} Nodes={nodes} BlockSize={}",
            entry.index, entry.level
        ),
    };
    if !entry.switches.is_empty() {
        let below: Vec<&str> = entry.switches.iter().map(String::as_str).collect();
        out.push_str(" Switches=");
        out.push_str(&compress(&below));
    }
    out.push('\n');
    out
}

impl Scontrol {
    pub(super) fn show_topology(&mut self, argument: Option<&str>) {
        let Some(config) = self.ask("slurm_load_topo", Controller::config) else {
            return;
        };
        let mut all = listed(&config.topology);
        if let Some(argument) = argument.filter(|_| !all.is_empty()) {
            let (by, values) = argument.split_once('=').unwrap_or(("", argument));
            let names = match crate::glob::list(Some(values)) {
                Ok(names) => names,
                Err(why) => return self.fail(why),
            };
            all.retain(|entry| asked(entry, by, &names));
            if all.is_empty() {
                return self.fail(
                    "slurm_load_topo error: Requested topology configuration is not available",
                );
            }
        }
        if self.options.json {
            return crate::emit(&Json::document(|j| {
                j.arr("topology", |j| {
                    for entry in &all {
                        j.obj("", |j| fields(j, entry));
                    }
                });
                j.trailer(&["show"], &config.name);
            }));
        }
        if self.answers_programs() {
            for entry in &all {
                crate::emit(&Json::compact(|j| fields(j, entry)));
            }
            return;
        }
        for entry in &all {
            crate::emit(&line(entry));
        }
    }
}

fn fields(j: &mut Json, entry: &Listed) {
    j.str(entry.kind, &entry.name);
    if entry.kind == "SwitchName" {
        j.raw("Level", entry.level);
        j.raw("LinkSpeed", entry.link_speed);
    } else {
        j.raw("BlockIndex", entry.index);
        j.raw("BlockSize", entry.level);
    }
    j.strs("Nodes", entry.nodes.iter().map(String::as_str));
    if !entry.switches.is_empty() {
        j.strs("Switches", entry.switches.iter().map(String::as_str));
    }
}

#[cfg(test)]
mod tests {
    use purr_core::topology::Unit;

    use super::*;

    fn unit(name: &str, level: u32, nodes: &[&str], below: &[&str]) -> Unit {
        let owned = |list: &[&str]| list.iter().map(|s| (*s).to_owned()).collect();
        Unit {
            name: name.into(),
            nodes: owned(nodes),
            switches: owned(below),
            level,
            link_speed: 1,
        }
    }

    #[test]
    fn switches_and_blocks_are_listed_as_slurm_lists_them() {
        let mut topology = Topology {
            plugin: Plugin::Tree,
            units: vec![
                unit("s1", 0, &["n1", "n2"], &[]),
                unit("s2", 0, &["n3", "n4"], &[]),
                unit("top", 1, &["n1", "n2", "n3", "n4"], &["s1", "s2"]),
            ],
            ..Topology::default()
        };
        let shown = |t: &Topology| listed(t).iter().map(line).collect::<String>();
        assert_eq!(
            shown(&topology),
            "SwitchName=s1 Level=0 LinkSpeed=1 Nodes=n[1-2]\n\
             SwitchName=s2 Level=0 LinkSpeed=1 Nodes=n[3-4]\n\
             SwitchName=top Level=1 LinkSpeed=1 Nodes=n[1-4] Switches=s[1-2]\n"
        );
        topology.plugin = Plugin::Block;
        topology.block_sizes = vec![2, 4];
        topology.units = vec![
            unit("b1", 0, &["n1", "n2"], &[]),
            unit("b2", 0, &["n3", "n4"], &[]),
        ];
        assert_eq!(
            shown(&topology),
            "BlockName=b1 BlockIndex=0 Nodes=n[1-2] BlockSize=2\n\
             BlockName=b2 BlockIndex=1 Nodes=n[3-4] BlockSize=2\n\
             AggregatedBlock=b[1-2] BlockIndex=2 Nodes=n[1-4] BlockSize=4\n"
        );
        let found = |what: &str| {
            let (by, values) = what.split_once('=').unwrap_or(("", what));
            let names = crate::glob::list(Some(values)).unwrap();
            listed(&topology)
                .iter()
                .filter(|e| asked(e, by, &names))
                .count()
        };
        assert_eq!(found("node=n[1,3],n?"), 3);
        assert_eq!(found("block=b[1,2]"), 2);
        assert_eq!(
            (found("node=n3"), found("block=b1"), found("n9")),
            (2, 1, 0)
        );
    }
}
