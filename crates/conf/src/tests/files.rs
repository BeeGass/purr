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
fn requeue_exit_codes_are_bounded_sets_and_ranges() {
    let l = minimal("NodeName=n RealMemory=64\nRequeueExit=255,2,3-5,4,0\nrequeueexithold=1,4-6");
    let params = &l.cluster.params;
    assert_eq!(params.requeue_exit, [0, 2, 3, 4, 5, 255]);
    assert_eq!(params.requeue_exit_hold, [1, 4, 5, 6]);
    assert_eq!(severe(&l), BTreeSet::new());
    let listed = describe(&l.cluster, None);
    assert!(listed.contains(&("RequeueExit".into(), "0,2-5,255".into())));
    assert!(listed.contains(&("RequeueExitHold".into(), "1,4-6".into())));
    assert_eq!(exit_codes(&[]), "(null)");
    let all = minimal("NodeName=n\nRequeueExit=0-255");
    assert_eq!(exit_codes(&all.cluster.params.requeue_exit), "0-255");
    for bad in [
        "-1", "+1", "1,", "0,,1", "255-256", "256", "4-3", "1-2-3", "SIGTERM", "2-",
    ] {
        let config = format!("NodeName=n\nRequeueExitHold={bad}");
        let err = from(&[("slurm.conf", &config)]).unwrap_err();
        assert_eq!(err.line, 2, "{bad}");
        assert!(err.to_string().contains("RequeueExitHold"), "{bad}");
    }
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
fn step_failure_defaults_are_validated_and_preserve_include_order() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("slurm.conf");
    std::fs::write(&path, "KillOnBadExit=1\n").unwrap();
    assert!(step_settings(&path).kill_on_bad_exit);
    std::fs::write(&path, "KillOnBadExit=0\nInclude site.conf\n").unwrap();
    std::fs::write(dir.path().join("site.conf"), "killonbadexit=YES\n").unwrap();
    assert!(step_settings(&path).kill_on_bad_exit);
    std::fs::write(&path, "Include site.conf\nKillOnBadExit=false\n").unwrap();
    assert!(!step_settings(&path).kill_on_bad_exit);
    assert!(from(&[("slurm.conf", "NodeName=n\nKillOnBadExit=maybe\n")]).is_err());
}

#[test]
fn mpi_settings_are_read_without_the_rest() {
    let read = |files: &[(&str, &str)]| {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in files {
            std::fs::write(dir.path().join(name), text).unwrap();
        }
        mpi_settings(&dir.path().join("slurm.conf"))
    };
    let both = |a: &str, b: &str| (Some(a.to_owned()), Some(b.to_owned()));
    let text = "ClusterName=c\nmpidefault=pmi2 MpiParams=ports=1-2\n";
    assert_eq!(read(&[("slurm.conf", text)]), both("pmi2", "ports=1-2"));
    let included = [
        ("slurm.conf", "Include site.conf\n"),
        ("site.conf", "MpiDefault=pmix\n"),
    ];
    assert_eq!(read(&included), (Some("pmix".to_owned()), None));
    let commented = [("slurm.conf", "#MpiDefault=pmix\nNodeName=n\n")];
    assert_eq!(read(&commented), (None, None));
    assert_eq!(
        read(&[("slurm.conf", "MpiDefault=pmix \"\n")]),
        (None, None)
    );
    assert_eq!(mpi_settings(Path::new("/no/such/file")), (None, None));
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
    assert_eq!(notice("MpiDefault=PMIx"), []);
    assert_eq!(notice("MpiDefault=cray_shasta"), [(true, false)]);
    assert_eq!(notice("MpiParams=disable_slurm_hydra_bootstrap"), []);
    assert_eq!(notice("MpiParams=ports=12000-12999"), [(false, false)]);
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
    "CommitMode",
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
    "UndoWindow",
    "JobSubmitPlugins",
    "CliFilterPlugins",
    "CliFilterParameters",
    "PlugStackConfig",
    "LuaPlugin",
    "Plugin",
    "Program",
    "Hooks",
    "Timeout",
    "OnFailure",
    "Option",
    "Value",
    "Help",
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
