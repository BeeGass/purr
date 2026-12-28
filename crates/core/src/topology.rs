//! The network of a cluster, as `topology.conf` describes it.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// `TopologyPlugin`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Plugin {
    /// `topology/flat`: the nodes are one row.
    #[default]
    Flat,
    /// `topology/tree`: switches above switches.
    Tree,
    /// `topology/block`: blocks of nodes that make up larger blocks.
    Block,
}

/// A switch of `topology/tree`, or a base block of `topology/block`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unit {
    /// `SwitchName` or `BlockName`.
    pub name: String,
    /// The nodes below it by name, those below its switches included.
    pub nodes: Vec<String>,
    /// The switches right below it.
    pub switches: Vec<String>,
    /// 0 for a leaf switch or a base block.
    pub level: u32,
    /// `LinkSpeed`, in Mbit/s for optional fabric balancing. Zero is unmetered.
    pub link_speed: u32,
}

/// The network of a cluster.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Topology {
    /// Which kind of network it is.
    pub plugin: Plugin,
    /// `TopologyParam=TopoOptional`: only jobs that ask for switches or segments are placed by
    /// the network.
    pub optional: bool,
    /// Switches, or base blocks in the order of the file.
    pub units: Vec<Unit>,
    /// `BlockSizes`: the planned size of a base block and of each larger block.
    pub block_sizes: Vec<u32>,
}

impl Topology {
    /// For each node, the switches or the block that it is on, from the top down, and the kinds
    /// that go with their names: what `SLURM_TOPOLOGY_ADDR` and `SLURM_TOPOLOGY_ADDR_PATTERN`
    /// have before the node.
    #[must_use]
    pub fn addresses(&self) -> BTreeMap<String, (String, String)> {
        let kind = match self.plugin {
            Plugin::Flat => return BTreeMap::new(),
            Plugin::Tree => "switch.",
            Plugin::Block => "block.",
        };
        let above: BTreeMap<&str, &Unit> = self
            .units
            .iter()
            .flat_map(|u| u.switches.iter().map(move |s| (s.as_str(), u)))
            .collect();
        let mut found = BTreeMap::new();
        for leaf in self.units.iter().filter(|u| u.level == 0) {
            let mut names = vec![leaf.name.as_str()];
            // Each step goes up a level at least, so this ends.
            while let Some(unit) = above.get(names[names.len() - 1]) {
                names.push(&unit.name);
            }
            let mut address = String::new();
            for name in names.iter().rev() {
                address.push_str(name);
                address.push('.');
            }
            let kinds = kind.repeat(names.len());
            for node in &leaf.nodes {
                let entry = found.entry(node.clone());
                entry.or_insert_with(|| (address.clone(), kinds.clone()));
            }
        }
        found
    }

    /// How many base blocks make up a block of this level.
    #[must_use]
    pub fn blocks_in(&self, level: usize) -> usize {
        let base = self.block_sizes.first().copied().unwrap_or(1).max(1);
        let size = self.block_sizes.get(level).copied().unwrap_or(base);
        (size / base).max(1) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn switch(name: &str, level: u32, nodes: &[&str], below: &[&str]) -> Unit {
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
    fn a_node_is_named_by_the_switches_above_it() {
        let mut topology = Topology {
            plugin: Plugin::Tree,
            units: vec![
                switch("s1", 0, &["n1", "n2"], &[]),
                switch("s2", 0, &["n3"], &[]),
                switch("top", 1, &["n1", "n2", "n3"], &["s1", "s2"]),
            ],
            ..Topology::default()
        };
        let named = |t: &Topology, node: &str| t.addresses().remove(node).unwrap_or_default();
        assert_eq!(
            named(&topology, "n3"),
            ("top.s2.".into(), "switch.switch.".into())
        );
        assert_eq!(named(&topology, "n9"), (String::new(), String::new()));
        topology.plugin = Plugin::Block;
        topology.units.pop();
        assert_eq!(named(&topology, "n2"), ("s1.".into(), "block.".into()));
        topology.plugin = Plugin::Flat;
        assert_eq!(named(&topology, "n2"), (String::new(), String::new()));
    }
}
