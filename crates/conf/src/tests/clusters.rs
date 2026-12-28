//! Whole configurations: the sample sites, what others write, and a machine without any.

use purr_core::cluster::{EnforceLimits, NodeAdmin, PartitionState, PriorityWeights, SelectBy};
use purr_core::time::Span;

use super::*;

#[test]
fn selectors_only_refer_to_the_configured_inventory() {
    let conf = "ClusterName=c\nSlurmctldHost=n\nGresTypes=gpu\n\
        NodeName=r[1-2]n[01,02] Gres=gpu:1 RealMemory=1GiB\n\
        NodeSet=selected Nodes=r1n*,r2n01\n\
        PartitionName=main1 Nodes=selected,r?n01\nPartitionName=main2 Nodes=r2*\n\
        TopologyPlugin=topology/tree";
    let topology = "SwitchName=leaf1 Nodes=r1n??\nSwitchName=leaf2 Nodes=r2n*\n\
        SwitchName=root Switches=leaf?";
    let load = |conf: &str, topology: &str, budget: &str| {
        from(&[
            ("slurm.conf", conf),
            ("topology.conf", topology),
            ("purr.conf", budget),
            ("gres.conf", "NodeName=r1* Name=gpu File=/dev/nvidia7"),
        ])
    };
    let budget = "Budget=local Partitions=main[1,2] Watts=400\nPartition=ma?n* RequireScope=yes";
    let c = load(conf, topology, budget).unwrap().cluster;
    assert_eq!(c.partitions[0].nodes, ["r1n01", "r1n02", "r2n01"]);
    assert_eq!(c.topology.units[2].nodes.len(), 4);
    assert_eq!(c.nodes[1].devices[0].file.as_deref(), Some("/dev/nvidia7"));
    assert_eq!(c.params.budgets[0].partitions, ["main1", "main2"]);
    assert!(c.partitions.iter().all(|p| p.require_scope));
    assert!(load(conf, topology, "Budget=x Partitions=m*,main1 Watts=1").is_err());
    assert!(load(conf, &topology.replace("r2n*", "missing*"), budget).is_err());
    assert!(load(&conf.replace("r1n*", "missing*"), topology, budget).is_err());
    assert!(
        load(
            &format!("{conf}\nDownNodes=r* State=DOWN"),
            topology,
            budget
        )
        .is_err()
    );
}

#[test]
fn a_workstation_with_shards() {
    let l = fixture("workstation");
    let c = &l.cluster;
    assert_eq!(c.name, "desk");
    assert_eq!(c.gres_types, ["gpu", "shard"]);
    let n = &c.nodes[0];
    let size = (n.sockets, n.cores_per_socket, n.threads_per_core, n.mem_mb);
    assert_eq!((c.nodes.len(), size), (1, (1, 8, 2, 30_000)));
    let ends = (
        n.name.as_str(),
        n.hostname.as_str(),
        n.addr.as_str(),
        n.port,
    );
    assert_eq!(ends, ("desk", "desk", "127.0.0.1", 6818));
    assert_eq!(n.devices, [gpu(0, None, 24)]);
    assert_eq!(n.counts, []);

    let p = &c.partitions[0];
    assert_eq!(
        (p.name.as_str(), p.default, p.state),
        ("work", true, PartitionState::Up)
    );
    assert_eq!(p.nodes, ["desk"]);
    assert_eq!(p.def_mem, Some(MemReq::PerCpu(1800)));
    assert_eq!(p.default_time, Some(Span::from_mins(120)));
    assert_eq!(p.max_time, Span::from_mins(2 * 1440));

    let limits = &c.params.node;
    assert!(limits.constrain_cores && limits.constrain_ram);
    assert!(limits.constrain_swap && limits.constrain_devices);
    assert!(limits.allowed_swap_percent.abs() < 1e-6);
    assert_eq!(limits.sample_every, Span::from_secs(15));
    assert_eq!(c.params.return_to_service, 2);
    assert_eq!(c.params.ctld_epilog, ["/usr/local/bin/job-finished.sh"]);
    assert_eq!(c.params.operators, [0]);
    assert_eq!(l.daemon.controller_host, "desk");
    assert_eq!(l.daemon.controller_addr.as_deref(), Some("127.0.0.1"));
    assert_eq!(l.daemon.controller_port, 6817);
    assert_eq!(l.daemon.state_dir, Path::new("/var/spool/slurmctld"));
    assert_eq!(l.files.len(), 3);
    // Nothing in these files asks for something that is not done.
    assert_eq!(severe(&l), BTreeSet::new(), "{:#?}", l.notices);
}

#[test]
fn a_research_cluster() {
    let l = fixture("research");
    let c = &l.cluster;
    assert_eq!(c.name, "argon");
    assert_eq!(c.nodes.len(), 240 + 4 + 12 + 1);
    let node = |name: &str| c.nodes.iter().find(|n| n.name == name).unwrap();
    let cn = node("cn001");
    assert_eq!(
        (cn.sockets, cn.cores_per_socket, cn.threads_per_core),
        (2, 32, 2)
    );
    assert_eq!(
        (cn.mem_mb, cn.tmp_mb, cn.port, cn.weight),
        (257_000, 400_000, 7818, 1)
    );
    assert_eq!(cn.features, ["epyc", "ib"]);
    let a100 = node("gpu08");
    assert_eq!(a100.mem_mb, 512_000, "MemSpecLimit is held back");
    let four: Vec<DeviceConfig> = (0..4).map(|i| gpu(i, Some("a100"), 1)).collect();
    assert_eq!(a100.devices, four);
    let h100 = node("gpu09");
    assert_eq!(h100.cores_per_socket, 56, "a later DEFAULT line");
    let eight: Vec<DeviceConfig> = (0..8).map(|i| gpu(i, Some("h100"), 1)).collect();
    assert_eq!(h100.devices, eight);
    let login = node("login1");
    assert_eq!((login.initial, login.cpus()), (NodeAdmin::Down, 16));
    assert_eq!(login.addr, "10.20.1.1");
    assert_eq!(login.reason.as_deref(), Some("kept for interactive use"));
    let drained = node("cn017");
    assert_eq!(drained.initial, NodeAdmin::Drain);
    assert_eq!(drained.reason.as_deref(), Some("memory errors # ticket 12"));

    let names: Vec<&str> = c.partitions.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["debug", "batch", "rack1", "bigmem", "gpu", "whole"]);
    let part = |name: &str| c.partitions.iter().find(|p| p.name == name).unwrap();
    assert!(
        c.partitions
            .iter()
            .all(|p| p.default == (p.name == "batch"))
    );
    let debug = part("debug");
    assert_eq!(
        (debug.max_time, debug.priority_tier),
        (Span::from_mins(30), 10)
    );
    assert_eq!(debug.default_time, Some(Span::from_mins(10)));
    let rack = part("rack1");
    assert!(rack.root_only && rack.hidden && rack.nodes.len() == 40);
    assert_eq!(rack.max_time, Span::from_mins(7 * 1440));
    assert_eq!(part("bigmem").nodes.len(), 4);
    // Nobody, not everybody, when the group does not exist.
    assert_eq!(part("bigmem").allow_gids, [u32::MAX]);
    let gpus = part("gpu");
    assert_eq!(
        (gpus.nodes.len(), gpus.priority_factor, gpus.max_nodes),
        (12, 5000, Some(4))
    );
    assert_eq!(gpus.def_mem, Some(MemReq::PerGpu(60_000)));
    let whole = part("whole");
    assert!(whole.exclusive && whole.nodes.len() == 41);
    assert_eq!((whole.min_nodes, whole.state), (2, PartitionState::Drain));

    let p = &c.params;
    assert_eq!((p.reserve_depth, p.kill_invalid_dep), (750, true));
    assert_eq!((p.select, p.select_memory), (SelectBy::Core, true));
    let weights = PriorityWeights {
        age: 1000,
        job_size: 500,
        partition: 2000,
        max_age: Span::from_mins(7 * 1440),
        favor_small: false,
        fairshare: 10_000,
        ..PriorityWeights::default()
    };
    assert_eq!(p.weights, weights);
    let enforce = p.accounting.enforce;
    assert!(enforce.associations && enforce.limits && enforce.qos && !enforce.safe);
    assert_eq!(p.accounting.half_life, Span::from_mins(14 * 1440));
    assert_eq!(part("gpu").qos.as_deref(), Some("gpu"));
    assert_eq!(
        (p.max_array, p.max_jobs, p.first_job),
        (10_001, 200_000, 1000)
    );
    assert_eq!(p.min_job_age, Span::from_secs(600));
    assert_eq!(
        (p.kill_wait, p.node.kill_wait),
        (Span::from_secs(60), Span::from_secs(60))
    );
    assert_eq!(
        (p.over_time, p.node.over_time),
        (Span::from_mins(5), Span::from_mins(5))
    );
    assert_eq!(p.node.unkillable_after, Span::from_secs(180));
    assert_eq!(
        (p.node_timeout, p.return_to_service),
        (Span::from_secs(600), 1)
    );
    assert_eq!((p.enforce, p.requeue), (EnforceLimits::All, false));
    assert_eq!(p.def_mem, Some(MemReq::PerCpu(2000)));
    assert_eq!(p.max_mem, Some(MemReq::PerCpu(8000)));
    assert_eq!(p.node.prolog, ["/etc/slurm/prolog.d/10-scratch"]);
    assert_eq!(p.node.epilog, ["/etc/slurm/epilog.d/10-scratch"]);
    assert_eq!(
        p.node.task_prolog.as_deref(),
        Some("/etc/slurm/task_prolog.sh")
    );
    assert_eq!(p.ctld_prolog, ["/etc/slurm/notify-start"]);
    assert_eq!(p.node.health_check.as_deref(), Some("/usr/sbin/nhc"));
    assert_eq!(p.node.health_every, Span::from_secs(300));
    assert!(p.node.enforce_shards);
    assert_eq!(p.node.sample_every, Span::from_secs(10));
    assert!((p.node.allowed_ram_percent - 101.5).abs() < 1e-3);
    assert!((p.node.allowed_swap_percent - 5.0).abs() < 1e-3);

    let d = &l.daemon;
    assert_eq!(
        (d.controller_host.as_str(), d.controller_port),
        ("ctl1", 7817)
    );
    assert_eq!(d.spool_dir, Path::new("/var/spool/slurmd.%n"));
    assert_eq!(
        d.node_log.as_deref(),
        Some(Path::new("/var/log/slurm/slurmd.%n.log"))
    );
    assert_eq!(
        d.key_file.as_deref(),
        Some(Path::new("/etc/purr/cluster.key"))
    );
    let peer = |name: &str, controller: Option<&str>| PeerCluster {
        name: name.into(),
        controller: controller.map(str::to_owned),
        key_file: format!("/etc/purr/peers/{name}.key").into(),
    };
    let peers = [
        peer("west", Some("west-ctl.example.org:7000")),
        peer("east", Some("[2001:db8::7]:6817")),
        peer("lab", None),
    ];
    assert_eq!(d.peers, peers);
    assert_eq!(l.files.len(), 6);
    let expected = ["SlurmctldHost", "no-such-group-on-any-machine"];
    assert_eq!(severe(&l), BTreeSet::from(expected), "{:#?}", l.notices);
}

#[test]
fn an_old_configuration_loads_with_warnings() {
    let l = fixture("legacy");
    let c = &l.cluster;
    assert_eq!(c.nodes.len(), 8);
    assert_eq!((c.nodes[0].cpus(), c.nodes[0].threads_per_core), (8, 1));
    assert_eq!(c.nodes[0].devices, [gpu(0, None, 1), gpu(1, None, 1)]);
    assert_eq!(c.gres_types, ["gpu"]);
    let batch = &c.partitions[0];
    assert_eq!((batch.priority_tier, batch.priority_factor), (10, 10));
    assert_eq!(batch.max_time, Span::UNLIMITED);
    assert_eq!(c.partitions[1].state, PartitionState::Drain);
    assert_eq!(l.daemon.controller_host, "head");
    assert_eq!(l.daemon.controller_addr.as_deref(), Some("192.0.2.10"));
    let expected = ["BackupController", "SelectType", "Shared"];
    assert_eq!(severe(&l), BTreeSet::from(expected), "{:#?}", l.notices);
    // Settings that once existed are not typos.
    let typos: Vec<_> = l
        .notices
        .iter()
        .filter(|n| n.text.contains("typo"))
        .collect();
    assert!(typos.is_empty(), "{typos:?}");
}

#[test]
fn a_machine_without_a_configuration() {
    let l = single_node("box", 8, 2, 32_000, 2);
    let n = &l.cluster.nodes[0];
    assert_eq!((n.cpus(), n.mem_mb, n.devices.len()), (16, 32_000, 2));
    assert_eq!(n.devices, [gpu(0, None, 1), gpu(1, None, 1)]);
    assert_eq!(l.cluster.partitions[0].def_mem, Some(MemReq::PerCpu(2000)));
    assert_eq!(l.cluster.gres_types, ["gpu"]);
    assert!(l.cluster.params.node.constrain_ram);
    assert_eq!(
        l.cluster.params.return_to_service, 2,
        "nobody has to resume it"
    );
    assert_eq!(
        single_node("box", 0, 0, 0, 0).cluster.gres_types,
        Vec::<String>::new()
    );
}

#[test]
fn private_tmp_is_opt_in_and_unsupported_namespace_options_are_errors() {
    let load_tmp = |plugin: &str, own: &str, tmp: &str| {
        let main = format!(
            "ClusterName=c\nSlurmctldHost=h\nNodeName=n CPUs=2\nPartitionName=p Nodes=n\n{plugin}\n"
        );
        from(&[
            ("slurm.conf", &main),
            ("purr.conf", own),
            ("job_container.conf", tmp),
        ])
    };
    assert!(
        load_tmp("", "", "Dirs=/home")
            .unwrap()
            .cluster
            .params
            .node
            .private_tmp
            .is_none()
    );
    let native = load_tmp("", "PrivateTmp=yes", "").unwrap();
    assert_eq!(
        native.cluster.params.node.private_tmp,
        Some(purr_core::cluster::PrivateTmp::default())
    );
    let plugin = "NamespaceType=namespace/tmpfs\nPrologFlags=Contain";
    let config = "BasePath=/var/lib/purr/scratch AutoBasePath=true Dirs=/tmp,/var/tmp";
    let l = load_tmp(plugin, "", config).unwrap();
    let policy = l.cluster.params.node.private_tmp.as_ref().unwrap();
    assert!(policy.auto_base && policy.var_tmp && !policy.shm);
    assert_eq!(policy.base.as_deref(), Some("/var/lib/purr/scratch"));
    assert!(
        describe(&l.cluster, None)
            .contains(&("NamespaceType".to_owned(), "namespace/tmpfs".to_owned()))
    );
    for bad in [
        "BasePath=/tmp",
        "BasePath=/tmp/inside",
        "BasePath=/dev",
        "BasePath=relative",
        "Dirs=/tmp,/etc",
        "Dirs=/var/tmp",
        "Shared=yes",
        "InitScript=/bin/false",
        "NodeName=n",
        "Dirs=",
    ] {
        assert!(load_tmp(plugin, "", bad).is_err(), "{bad}");
    }
    assert!(load_tmp("NamespaceType=mystery", "", "").is_err());
    assert!(load_tmp("NamespaceType=", "", "").is_err());
    assert!(load_tmp("", "PrivateTmp=", "").is_err());
    assert!(
        load_tmp(
            "NamespaceType=namespace/tmpfs\nJobContainerType=none",
            "",
            ""
        )
        .is_err()
    );
    assert!(load_tmp(plugin, "PrivateTmp=no", "").is_err());
    assert!(
        load_tmp("JobContainerType=job_container/tmpfs", "", "")
            .unwrap()
            .cluster
            .params
            .node
            .private_tmp
            .is_some()
    );
}

#[test]
fn show_config() {
    let l = fixture("workstation");
    let all = describe(&l.cluster, Some(&l.daemon));
    let get = |name: &str| {
        let found = all.iter().find(|(n, _)| n == name);
        found.map(|(_, v)| v.as_str())
    };
    for (name, value) in [
        ("ClusterName", "desk"),
        ("JobAcctGatherType", "jobacct_gather/linux"),
        ("SelectTypeParameters", "CR_CORE_MEMORY"),
        ("DefMemPerNode", "UNLIMITED"),
        ("SlurmctldHost[0]", "desk(127.0.0.1)"),
        ("KillWait", "30 sec"),
        ("PriorityMaxAge", "7-00:00:00"),
        ("SlurmUser", "root(0)"),
        ("GresTypes", "gpu,shard"),
        ("ConstrainDevices", "yes"),
        ("AllowedRAMSpace", "100.0%"),
    ] {
        assert_eq!(get(name), Some(value), "{name}");
    }
    let split = all
        .iter()
        .position(|(n, _)| n == "AllowedRAMSpace")
        .unwrap();
    let names = |part: &[(String, String)]| -> Vec<String> {
        part.iter().map(|(n, _)| n.to_lowercase()).collect()
    };
    let main = names(&all[..split]);
    assert!(main.is_sorted(), "{main:?}");
    let daemon_only = describe(&l.cluster, None);
    assert!(daemon_only.iter().all(|(n, _)| !n.starts_with("Slurmctld")));
}
/// Prints what the configuration of this machine, or of `$SLURM_CONF`, is taken to mean.
#[test]
#[ignore = "reads the files of the machine it runs on; run by hand"]
fn show_the_configuration_of_this_machine() {
    let Some(path) = find() else {
        return;
    };
    let l = load(&path).unwrap_or_else(|e| panic!("{e}"));
    eprintln!("{:#?}\n{:#?}", l.cluster, l.daemon);
    for n in &l.notices {
        let weight = if n.severe { "SEVERE" } else { "note" };
        eprintln!("{weight:6} {n}");
    }
    for (name, value) in describe(&l.cluster, Some(&l.daemon)) {
        eprintln!("{name:24}= {value}");
    }
}

#[test]
fn what_other_sites_write() {
    let dir = tempfile::tempdir().unwrap();
    let conf = dir.path().join("slurm.conf");
    // A byte-order mark, a comment in Latin-1, Windows line ends and an empty value.
    let mut bytes = b"\xef\xbb\xbfClusterName=Site\r\n# M\xfcnchen\r\nProlog=\r\n".to_vec();
    bytes.extend_from_slice(
        b"SlurmctldHost=h\r\nGresTypes=gpu,nic\r\nNodeName=n[1-3] RealMemory=9 Gres=gpu:1,nic:2\r\n\
          NodeSet=a Nodes=n[1-2]\r\nNodeSet=b Nodes=n[2-3]\r\nPartitionName=p Nodes=a,b,n1\r\n",
    );
    std::fs::write(&conf, bytes).unwrap();
    let gres = "Name=nic Count=2 File=/dev/nic[0-1] Flags=CountOnly,nvidia_gpu_env\n\
                Name=gpu File=/dev/nvidia[0-1]\n";
    std::fs::write(dir.path().join("gres.conf"), gres).unwrap();
    let l = load(&conf).unwrap();
    assert_eq!(l.cluster.name, "site");
    assert_eq!(l.cluster.params.node.prolog, Vec::<String>::new());
    assert_eq!(l.cluster.partitions[0].nodes, ["n1", "n2", "n3"]);
    let node = &l.cluster.nodes[0];
    assert_eq!(
        node.devices.len(),
        1,
        "a counted resource has no device files"
    );
    assert_eq!(node.counts[0].count, 2);
    // One notice about the second GPU, not one for each node.
    let spare: Vec<_> = l.notices.iter().filter(|n| n.key == "gpu").collect();
    assert_eq!(spare.len(), 1, "{:#?}", l.notices);
    assert!(spare[0].severe && spare[0].text.contains("more files"));
    let empty = l.notices.iter().find(|n| n.key == "Prolog").unwrap();
    assert!(!empty.severe && empty.text.contains("no value"));
}
