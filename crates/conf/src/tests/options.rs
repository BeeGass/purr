//! What single settings mean: peer clusters, sharing, history, selection and priority.

use purr_core::acct::ResetPeriod;
use purr_core::cluster::{PriorityWeights, SelectBy, Sharing};
use purr_core::time::Span;

use super::*;

#[test]
fn peer_clusters() {
    let peers = |lines: &str| {
        let conf = "ClusterName=Here\nNodeName=n\n";
        from(&[("slurm.conf", conf), ("purr.conf", lines)]).map(|l| l.daemon.peers)
    };
    let one = |controller: &str| {
        let line = format!("PeerCluster=x Controller={controller} KeyFile=/k");
        peers(&line).map(|p| p[0].controller.clone().unwrap())
    };
    assert_eq!(one("ctl").unwrap(), "ctl:6817");
    assert_eq!(one("ctl:1").unwrap(), "ctl:1");
    assert_eq!(one("192.0.2.1:65535").unwrap(), "192.0.2.1:65535");
    assert_eq!(one("::1").unwrap(), "[::1]:6817");
    assert_eq!(one("[::1]").unwrap(), "[::1]:6817");
    assert_eq!(one("[::1]:7").unwrap(), "[::1]:7");
    for bad in ["ctl:", "ctl:0", "ctl:65536", ":6817", "\"\"", "a:b:c"] {
        assert!(one(bad).is_err(), "{bad}");
    }
    for (lines, what) in [
        ("PeerCluster=here KeyFile=/k", "is this cluster"),
        (
            "PeerCluster=x KeyFile=/k\nPeerCluster=X KeyFile=/j",
            "twice",
        ),
        ("PeerCluster=x Controller=c", "needs a name and a KeyFile"),
        ("PeerCluster=\"\" KeyFile=/k", "needs a name and a KeyFile"),
        ("PeerCluster=../x KeyFile=/k", "not a usable cluster name"),
        ("PeerCluster=a/b KeyFile=/k", "not a usable cluster name"),
    ] {
        let e = peers(lines).unwrap_err();
        assert!(e.text.contains(what), "{lines}: {e}");
    }
}

#[test]
fn partitions_can_share_what_is_idle() {
    let conf = "NodeName=n\nKillWait=7\nPartitionName=a Nodes=n GraceTime=600\n\
                PartitionName=b Nodes=n\nPartitionName=c Nodes=n";
    let read = |own: &str| from(&[("slurm.conf", conf), ("purr.conf", own)]);
    let l = read(
        "Partition=b,c Spare=yes\nPartition=c GraceTime=2m\n\
         Partition=a Lend=yes IdleGpuWarn=30 IdleGpuEnd=2h\nSpareBelow=35%\nSpareMargin=2G\n\
         Partition=c RequireScope=yes\nPartition=b IdleGpuEnd=90s\nLendAfter=10s\n\
         GpuMeter=/opt/meter",
    );
    let l = l.unwrap();
    let about_it = |n: &&Notice| n.place.contains("purr.conf");
    assert_eq!(l.notices.iter().filter(about_it).count(), 0);
    let sharing: Vec<Sharing> = l.cluster.partitions.iter().map(|p| p.sharing).collect();
    let lender = Sharing {
        lend: true,
        grace: Span::from_secs(7),
        idle_warn: Some(Span::from_mins(30)),
        idle_end: Some(Span::from_mins(120)),
        ..Sharing::default()
    };
    let guests = |secs| Sharing {
        spare: true,
        grace: Span::from_secs(secs),
        ..Sharing::default()
    };
    let hasty = Sharing {
        idle_end: Some(Span::from_secs(90)),
        ..guests(7)
    };
    assert_eq!(sharing, [lender, hasty, guests(120)]);
    assert_eq!(l.cluster.params.lend_after, Span::from_secs(10));
    let after = |text: &str| {
        let own = format!("LendAfter={text}");
        read(&own).map(|l| l.cluster.params.lend_after)
    };
    assert_eq!(after("0"), Ok(Span(0)));
    assert_eq!(after("5"), Ok(Span::from_mins(5)), "as for --time");
    assert_eq!(after("infinite"), Ok(Span::UNLIMITED));
    assert!(after("soon").is_err());
    let strict: Vec<bool> = (l.cluster.partitions.iter())
        .map(|p| p.require_scope)
        .collect();
    assert_eq!(strict, [false, false, true]);
    let node = &l.cluster.params.node;
    assert_eq!((node.spare_below, node.spare_margin_mb), (35, 2048));
    assert_eq!(node.gpu_meter.as_deref(), Some("/opt/meter"));

    for (own, what) in [
        ("Partition=d Spare=yes", "no partition \"d\""),
        ("Partition=a Spare=yes Lend=yes", "nothing to lend"),
        (
            "Partition=a Spare=yes\nPartition=a Lend=yes",
            "nothing to lend",
        ),
        (
            "Partition=a IdleGpuEnd=soon",
            "invalid value for IdleGpuEnd",
        ),
        ("SpareBelow=101", "invalid value for SpareBelow"),
        ("SpareMargin=much", "invalid value for SpareMargin"),
    ] {
        let e = read(own).map(drop).unwrap_err();
        assert!(e.text.contains(what), "{own}: {e}");
        assert!(e.file.ends_with("purr.conf"), "{e}");
    }
}

#[test]
fn how_long_history_is_kept() {
    let kept = |own: &str| {
        let slurm = ("slurm.conf", "NodeName=n\nPartitionName=p Nodes=n");
        from(&[slurm, ("purr.conf", own)]).map(|l| l.cluster.params.keep_history)
    };
    let days = |n: i64| Some(Span::from_mins(n * 24 * 60));
    assert_eq!(kept(""), Ok(None));
    assert_eq!(kept("KeepHistory=unlimited"), Ok(None));
    assert_eq!(
        kept("KeepHistory=2"),
        Ok(days(60)),
        "months, as PurgeJobAfter"
    );
    assert_eq!(kept("KeepHistory=12months"), Ok(days(360)));
    assert_eq!(kept("KeepHistory=90Days"), Ok(days(90)));
    assert_eq!(kept("keephistory=48hours"), Ok(days(2)));
    // Minutes and seconds are refused: who means months must not lose their records.
    for wrong in ["0", "12m", "90s", "1d12h", "days", "-1", "forever"] {
        let e = kept(&format!("KeepHistory={wrong}")).unwrap_err();
        assert!(
            e.text.contains("invalid value for KeepHistory"),
            "{wrong}: {e}"
        );
    }
}

#[test]
fn selection_and_priority_types() {
    let params = |lines: &str| minimal(&format!("NodeName=n\n{lines}")).cluster.params;
    let p = params("SelectTypeParameters=CR_CPU");
    assert_eq!((p.select, p.select_memory), (SelectBy::Cpu, false));
    let p = params("SelectTypeParameters=cr_core_memory,CR_ONE_TASK_PER_CORE");
    assert_eq!((p.select, p.select_memory), (SelectBy::Core, true));
    let p = params("PriorityType=priority/basic\nPriorityWeightAge=5");
    assert_eq!(p.weights, PriorityWeights::default());
    let p = params("PriorityWeightAge=5\nPriorityFavorSmall=YES\nDefMemPerNode=UNLIMITED");
    assert_eq!(
        (p.weights.age, p.weights.favor_small, p.def_mem),
        (5, true, None)
    );
}

#[test]
fn a_node_timeout_of_zero_is_none() {
    let shown = |l: &Loaded| {
        let all = describe(&l.cluster, None);
        let timeout = all.into_iter().find(|(name, _)| name == "SlurmdTimeout");
        timeout.unwrap().1
    };
    let never = minimal("NodeName=n\nSlurmdTimeout=0");
    assert_eq!(never.cluster.params.node_timeout, Span::UNLIMITED);
    assert_eq!(shown(&never), "0 sec");
    let some = minimal("NodeName=n\nSlurmdTimeout=30");
    assert_eq!(some.cluster.params.node_timeout, Span::from_secs(30));
    assert_eq!(shown(&some), "30 sec");
}

#[test]
fn a_host_of_no_cluster_has_only_a_purr_conf() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("purr.conf");
    let text = "PeerCluster=Lab Controller=lab.example.org KeyFile=lab.key\n\
                Include more.conf\nKeyFile=own.key\n";
    std::fs::write(&path, text).unwrap();
    let more = "PeerCluster=west Controller=w:7000 KeyFile=/keys/west\n";
    std::fs::write(dir.path().join("more.conf"), more).unwrap();
    assert!(stands_alone(&path));
    let l = load_peers(&path).unwrap();
    let peers = l.daemon.peers.iter().map(|p| {
        let controller = p.controller.as_deref().unwrap_or_default();
        (p.name.as_str(), controller, p.key_file.clone())
    });
    let lab = dir.path().join("lab.key");
    assert_eq!(
        peers.collect::<Vec<_>>(),
        [
            ("lab", "lab.example.org:6817", lab),
            ("west", "w:7000", "/keys/west".into()),
        ]
    );
    assert!(l.cluster.nodes.is_empty() && l.cluster.partitions.is_empty());
    assert_eq!(l.daemon.key_file, None);
    let ignored: Vec<&str> = l.notices.iter().map(|n| n.key.as_str()).collect();
    assert_eq!(ignored, ["KeyFile"]);
    // Beside a slurm.conf it is the file of that cluster.
    std::fs::write(dir.path().join("slurm.conf"), "").unwrap();
    assert!(!stands_alone(&path));
    assert!(!stands_alone(&dir.path().join("slurm.conf")));
}

#[test]
fn a_relative_key_file_is_meant_from_the_files_directory() {
    let dir = tempfile::tempdir().unwrap();
    let conf = dir.path().join("slurm.conf");
    std::fs::write(&conf, "NodeName=n\n").unwrap();
    let own = "KeyFile=cluster.key\nPeerCluster=x KeyFile=peers/x.key\n";
    std::fs::write(dir.path().join("purr.conf"), own).unwrap();
    let daemon = load(&conf).unwrap().daemon;
    assert_eq!(daemon.key_file, Some(dir.path().join("cluster.key")));
    assert_eq!(daemon.peers[0].key_file, dir.path().join("peers/x.key"));
    // A name of no file is none, and not that of the directory.
    std::fs::write(dir.path().join("purr.conf"), "PeerCluster=x KeyFile=\"\"\n").unwrap();
    assert!(load(&conf).is_err());
}

#[test]
fn the_users_purr_conf_is_among_their_configuration_files() {
    let found = |config: &str, home: &str| {
        let set = |dir: &str| Some(OsString::from(dir)).filter(|d| !d.is_empty());
        user_file(set(config), set(home))
    };
    assert_eq!(found("/c", "/h"), Some("/c/purr/purr.conf".into()));
    let usual = Some("/h/.config/purr/purr.conf".into());
    assert_eq!(found("", "/h"), usual);
    assert_eq!(found("relative", "/h"), usual);
    assert_eq!(found("", ""), None);
}

#[test]
fn accounting_and_fair_share() {
    let lines = "AccountingStorageEnforce=safe,wckeys\n\
        PriorityDecayHalfLife=0\nPriorityCalcPeriod=1\n\
        PriorityUsageResetPeriod=Monthly\nPriorityFlags=NO_FAIR_TREE,NO_NORMAL_ALL\n\
        PriorityWeightTRES=CPU=1000,Mem=2000,GRES/gpu=3000\nPriorityWeightQOS=7\n\
        NodeName=n\n\
        PartitionName=p Nodes=n TRESBillingWeights=\"CPU=1.0,Mem=0.25G\" QOS=Gpu \
        AllowAccounts=Physics,math DenyQos=High";
    let loaded = minimal(lines);
    let params = &loaded.cluster.params;
    let policy = &params.accounting;
    let enforce = policy.enforce;
    assert!(enforce.associations && enforce.limits && enforce.safe && !enforce.qos);
    assert_eq!((policy.half_life, params.weights.qos), (Span(0), 7));
    assert_eq!(policy.calc_period, Span::from_mins(1));
    assert_eq!(policy.reset, ResetPeriod::Monthly);
    let flags = policy.flags;
    assert!(flags.classic_fair_share && flags.raw_qos && flags.raw_tres);
    let weight = |name: &str, weight| (name.to_owned(), weight);
    let tres = [("cpu", 1000), ("mem", 2000), ("gres/gpu", 3000)];
    assert_eq!(policy.tres_weights, tres.map(|(n, w)| weight(n, w)));
    let part = &loaded.cluster.partitions[0];
    // A quarter for each GB is a quarter of 1/1024 for each MB.
    let billed = [("cpu".to_owned(), 1 << 32), ("mem".to_owned(), 1 << 20)];
    assert_eq!(part.billing_weights, billed);
    assert_eq!(part.qos.as_deref(), Some("gpu"));
    assert_eq!(part.allow_accounts, ["physics", "math"]);
    assert_eq!(part.deny_qos, ["high"]);
}
