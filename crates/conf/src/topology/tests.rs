use purr_core::topology::Plugin;

use crate::{ConfError, Loaded, load};

/// Six nodes, and these settings and lines of `topology.conf`.
fn read(settings: &str, topology: &str) -> Result<Loaded, ConfError> {
    let dir = tempfile::tempdir().unwrap();
    let conf = format!(
        "ClusterName=c\nSlurmctldHost=h\n{settings}\nNodeName=n[1-6] CPUs=2\n\
         PartitionName=p Nodes=ALL Default=YES\n"
    );
    std::fs::write(dir.path().join("slurm.conf"), conf).unwrap();
    if !topology.is_empty() {
        std::fs::write(dir.path().join("topology.conf"), topology).unwrap();
    }
    load(&dir.path().join("slurm.conf"))
}

const TREE: &str = "TopologyPlugin=topology/tree";

/// Each switch or block as `name level nodes switches`.
fn units(loaded: &Loaded) -> Vec<String> {
    let each = loaded.cluster.topology.units.iter();
    each.map(|u| {
        let (nodes, below) = (u.nodes.join(","), u.switches.join(","));
        format!("{} {} {nodes} {below}", u.name, u.level)
            .trim_end()
            .to_owned()
    })
    .collect()
}

fn refused(settings: &str, topology: &str) -> String {
    read(settings, topology).map_or_else(|e| e.text, |_| panic!("accepted {topology}"))
}

#[test]
fn switches_hold_the_nodes_of_those_below() {
    let text = "SwitchName=top Switches=s[1-2],s3\nSwitchName=s1 Nodes=n[1-2] LinkSpeed=10\n\
                SwitchName=s2 Nodes=n4,n3\nSwitchName=s3 Nodes=n[5-6]\n";
    let loaded = read(TREE, text).unwrap();
    assert_eq!(loaded.cluster.topology.plugin, Plugin::Tree);
    let expected = [
        "top 1 n1,n2,n3,n4,n5,n6 s1,s2,s3",
        "s1 0 n1,n2",
        "s2 0 n3,n4",
        "s3 0 n5,n6",
    ];
    assert_eq!(units(&loaded), expected);
    assert_eq!(loaded.cluster.topology.units[1].link_speed, 10);
}

#[test]
fn a_tree_that_cannot_be_is_refused() {
    let wrong = [
        ("", "describes no switch"),
        ("SwitchName=a Nodes=n9", "there is no node"),
        (
            "SwitchName=a Nodes=n1\nSwitchName=a Nodes=n2",
            "described twice",
        ),
        (
            "SwitchName=a Nodes=n1 Switches=b",
            "either Nodes or Switches",
        ),
        ("SwitchName=a", "either Nodes or Switches"),
        ("SwitchName=a Switches=b", "there is no switch"),
        ("SwitchName=a Switches=b\nSwitchName=b Switches=a", "loop"),
        ("Nodes=n1", "has no name"),
    ];
    for (topology, why) in wrong {
        let said = refused(TREE, topology);
        assert!(said.contains(why), "{topology}: {said}");
    }
}

#[test]
fn a_node_in_no_switch_is_noted() {
    let loaded = read(TREE, "SwitchName=a Nodes=n[1-4]").unwrap();
    let in_no_switch = loaded
        .notices
        .iter()
        .filter(|n| n.text.contains("in no switch"));
    let said: Vec<_> = in_no_switch.map(|n| n.key.as_str()).collect();
    assert_eq!(said, ["n[5-6]"]);
}

#[test]
fn blocks_are_of_the_sizes_given() {
    let block = "TopologyPlugin=topology/block\nTopologyParam=TopoOptional";
    let text = "BlockName=b1 Nodes=n[1-2]\nBlockName=b2 Nodes=n[3-4]\n\
                BlockName=b3 Nodes=n[5-6]\nBlockSizes=2,4\n";
    let loaded = read(block, text).unwrap();
    let topology = &loaded.cluster.topology;
    assert_eq!((topology.plugin, topology.optional), (Plugin::Block, true));
    assert_eq!(topology.block_sizes, [2, 4]);
    assert_eq!((topology.blocks_in(0), topology.blocks_in(1)), (1, 2));
    assert_eq!(units(&loaded), ["b1 0 n1,n2", "b2 0 n3,n4", "b3 0 n5,n6"]);
    for (text, why) in [
        ("BlockName=b1 Nodes=n[1-2]", "needs BlockSizes"),
        ("BlockName=b1 Nodes=n[1-2]\nBlockSizes=2,6", "power of two"),
        ("BlockName=b1 Nodes=n[1-2]\nBlockSizes=2,2", "power of two"),
        ("BlockName=b1 Nodes=n1\nBlockSizes=2", "at least 2 nodes"),
        (
            "BlockName=a Nodes=n[1-2]\nBlockName=b Nodes=n[2-3]\nBlockSizes=2",
            "in two blocks",
        ),
    ] {
        let said = refused(block, text);
        assert!(said.contains(why), "{text}: {said}");
    }
}

#[test]
fn without_a_plugin_the_file_is_not_read() {
    let loaded = read("TopologyPlugin=topology/flat", "nonsense").unwrap();
    assert_eq!(loaded.cluster.topology.units, []);
    assert!(read("TopologyPlugin=topology/torus3d", "").is_err());
}
