//! How files are read: their syntax, what is wrong with them, what is not used, and junk.

use proptest::prelude::*;
use purr_core::cluster::NodeAdmin;

use super::*;

#[test]
fn syntax() {
    let l = minimal(
        "  nodename=n1 \\\n   REALMEMORY = 100 \\  # comment\n\
         features=\"a,b\" reason=\"no # comment\"\n\n\
         NodeName=n2 Reason=\\#1 State=drain Feature=x,\\\n    y # RealMemory=5\n",
    );
    let [n1, n2] = &l.cluster.nodes[..] else {
        panic!("two nodes: {:?}", l.cluster.nodes)
    };
    assert_eq!((n1.mem_mb, n1.features.len()), (100, 2));
    assert_eq!(n1.reason.as_deref(), Some("no # comment"));
    assert_eq!((n2.reason.as_deref(), n2.mem_mb), (Some("#1"), 1));
    assert_eq!(n2.initial, NodeAdmin::Drain);
    assert_eq!(n2.features, ["x", "y"], "a list continued after a comma");
}

#[test]
fn mistakes_name_the_file_and_line() {
    let cases = [
        (
            "NodeName=n RealMemory=lots",
            1,
            "invalid value for RealMemory: lots",
        ),
        (
            "ClusterName=x\n\nKillWait=soon",
            3,
            "invalid value for KillWait",
        ),
        ("ClusterName=x\nReason=\"open", 2, "unterminated quote"),
        (
            "ClusterName=x\n \\\nnot a setting",
            2,
            "expected Key=Value, found \"not\"",
        ),
        ("\nInclude missing.conf", 2, "cannot include"),
        ("Include slurm.conf", 1, "nested too deeply"),
        ("ClusterName=x", 0, "no node is configured"),
        (
            "DefMemPerCPU=1\nDefMemPerNode=2\nNodeName=n",
            2,
            "only one of",
        ),
        ("NodeName=n[1-", 1, "invalid value for NodeName"),
        (
            "NodeName=n[1-3] NodeHostname=h[1-2]",
            1,
            "invalid value for NodeHostname",
        ),
        ("NodeName=n CPUs=0", 1, "invalid value for CPUs"),
        ("NodeName=n CPUs=99999999", 1, "processor counts"),
        ("NodeName=n State=sleeping", 1, "invalid value for State"),
        ("NodeName=n\nPartitionName=p Nodes=m", 2, "no node \"m\""),
        (
            "NodeName=n\nPartitionName=p MaxTime=1x",
            2,
            "invalid value for MaxTime",
        ),
        (
            "JobRequeue=maybe\nNodeName=n",
            1,
            "invalid value for JobRequeue",
        ),
    ];
    for (text, line, what) in cases {
        let e = from(&[("slurm.conf", text)]).map(drop).unwrap_err();
        assert_eq!(e.line, line, "{text:?}: {e}");
        assert!(e.to_string().contains(what), "{text:?}: {e}");
        assert!(e.file.ends_with("slurm.conf"), "{e}");
    }
    let missing = load(Path::new("/nonexistent/slurm.conf")).unwrap_err();
    assert_eq!(missing.line, 0);
}

#[test]
fn what_is_not_used_is_said() {
    let notice = |line: &str| {
        let l = minimal(&format!("NodeName=n RealMemory=1\n{line}"));
        let found = l
            .notices
            .iter()
            .map(|n| (n.severe, n.text.contains("typo")));
        found.collect::<Vec<_>>()
    };
    assert_eq!(notice("MpiDefault=none"), []);
    assert_eq!(notice("MpiDefault=pmix"), [(true, false)]);
    assert_eq!(notice("TaskPlugin=task/affinity,task/cgroup"), []);
    assert_eq!(notice("TreeWidth=16"), [(false, false)]);
    assert_eq!(notice("treewidth=16"), [(false, false)]);
    assert_eq!(notice("JobSubmitPlugins=lua"), [(true, false)]);
    assert_eq!(notice("Frobnicate=1"), [(true, true)]);
    assert_eq!(notice("AuthType=auth/munge"), [(false, false)]);
    assert_eq!(notice("AuthType=auth/none"), [(true, false)]);
    let scheduler = notice("SchedulerParameters=defer,bf_interval=60,bf_max_jobtest=1");
    assert_eq!(scheduler, [(false, false), (false, false), (false, true)]);
}

/// Keys that reach every corner of the parser.
const KEYS: &[&str] = &[
    "ClusterName",
    "SlurmctldHost",
    "SlurmUser",
    "Include",
    "DownNodes",
    "NodeSet",
    "NodeName",
    "PartitionName",
    "Nodes",
    "Gres",
    "CPUs",
    "Boards",
    "Sockets",
    "CoresPerSocket",
    "ThreadsPerCore",
    "RealMemory",
    "NodeAddr",
    "NodeHostname",
    "Port",
    "State",
    "Feature",
    "MaxTime",
    "DefaultTime",
    "AllowGroups",
    "OverSubscribe",
    "DefMemPerCPU",
    "SchedulerParameters",
    "SelectTypeParameters",
    "JobAcctGatherFrequency",
    "OverTimeLimit",
    "Name",
    "Type",
    "File",
    "Count",
    "Flags",
    "AutoDetect",
    "PeerCluster",
    "Controller",
    "KeyFile",
    "AllowedRAMSpace",
    "ConstrainCores",
    "Partition",
    "Spare",
    "Lend",
    "GraceTime",
    "IdleGpuEnd",
    "RequireScope",
    "LendAfter",
    "SpareBelow",
    "SpareMargin",
    "KeepHistory",
];

fn junk_line() -> impl Strategy<Value = String> {
    let value = prop_oneof![
        "[-0-9A-Za-z_,:=/\\[\\]().*\"'%#\\\\]{0,16}",
        "(n|gpu|ALL|DEFAULT|shard|YES|UNLIMITED)?\\[?[0-9]{0,8}(-[0-9]{0,8})?\\]?(:[0-9]{0,6}[KMG]?)?",
    ];
    let pair = (proptest::sample::select(KEYS), value).prop_map(|(k, v)| format!("{k}={v}"));
    prop_oneof![
        1 => any::<String>(),
        9 => proptest::collection::vec(pair, 1..5).prop_map(|p| p.join(" ")),
    ]
}

fn junk_file() -> impl Strategy<Value = String> {
    proptest::collection::vec(junk_line(), 0..6).prop_map(|l| l.join("\n"))
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// Whatever the files say, the answer is a configuration or an error.
    #[test]
    fn no_file_brings_the_reader_down(
        (main, gres) in (junk_file(), junk_file()),
        (cgroup, own) in (junk_file(), junk_file()),
        with_node: bool,
    ) {
        let node = if with_node { "NodeName=n[1-2] Gres=gpu:2,shard:8\n" } else { "" };
        let main = format!("{node}{main}");
        let _ = from(&[
            ("slurm.conf", &main),
            ("gres.conf", &gres),
            ("cgroup.conf", &cgroup),
            ("purr.conf", &own),
        ]);
    }
}
