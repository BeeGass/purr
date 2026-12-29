//! The typed and compatibility front ends agree on settings they share.
use super::*;

const SINGLE: &str = r#"
schema = 1
[cluster]
ClusterName = "desk"
SlurmctldHost = "localhost"
GresTypes = ["gpu", "shard"]
TopologyPlugin = "topology/tree"
MpiDefault = "pmi2"
KillOnBadExit = true
MpiParams = "disable_slurm_hydra_bootstrap"
[[nodes]]
NodeName = "n[1-2]"
CPUs = 4
Sockets = 1
CoresPerSocket = 2
ThreadsPerCore = 2
RealMemory = 8192
MemSpecLimit = 512
Gres = ["gpu:a100:2", "shard:32"]
[[gres]]
NodeName = ["n1", "n2"]
Name = "gpu"
Type = "a100"
File = "/dev/nvidia[0-1]"
[[topology]]
SwitchName = "leaf"
Nodes = "n[1-2]"
[[node_sets]]
NodeSet = "compute"
Nodes = ["n1", "n2"]
[[partitions]]
PartitionName = "main"
Nodes = "compute"
Default = true
MinNodes = 1
MaxNodes = 2
MaxTime = "1:00:00"
DefaultTime = "15"
DefMemPerNode = 256
MaxMemPerNode = 4096
[cgroup]
ConstrainCores = true
ConstrainRAMSpace = true
AllowedRAMSpace = 95.5
[purr]
PrivateTmp = true
PlacementMeter = "/run/site/feed"
BalanceFabric = true
LearnPower = true
KeepEvents = true
[container]
Dirs = ["/tmp", "/dev/shm"]
[[sharing]]
Partition = "main"
RequireScope = true
Compact = true
GpuPairing = true
[[budgets]]
Budget = "rack"
Partitions = ["main"]
Watts = 3200
MetadataOps = 1200
NvmeMiB = 5000
[[credits]]
Credits = 1000000
CpuRate = 1
GpuRate = 10
CheapHoursUTC = "1-6"
CheapPercent = 50
[[peers]]
PeerCluster = "other"
KeyFile = "other.key"
[[plugins]]
Plugin = "checks"
Program = "/bin/true"
Hooks = ["submit"]
"#;

#[test]
fn self_contained_typed_tables_and_mpi() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("cluster.toml");
    for file in [
        "purr.conf",
        "slurm.conf",
        "cgroup.conf",
        "topology.conf",
        "gres.conf",
        "job_container.conf",
        "plugstack.conf",
    ] {
        std::fs::write(dir.path().join(file), "required /unknown\n").unwrap();
    }
    std::fs::write(&config, SINGLE).unwrap();
    let c = load(&config).unwrap();
    assert_eq!(c.files, std::slice::from_ref(&config));
    assert_eq!(c.notices, []);
    assert_eq!(c.cluster.name, "desk");
    assert_eq!(c.cluster.nodes.len(), 2);
    for node in &c.cluster.nodes {
        assert_eq!(node.cpus(), 4);
        assert_eq!(node.mem_mb, 7680);
        assert_eq!(
            node.devices,
            [gpu(0, Some("a100"), 16), gpu(1, Some("a100"), 16)]
        );
    }
    assert_eq!(c.cluster.topology.units.len(), 1);
    assert_eq!(c.cluster.partitions[0].nodes, ["n1", "n2"]);
    assert!(c.cluster.partitions[0].require_scope);
    assert!(c.cluster.partitions[0].compact);
    assert!(c.cluster.params.node.gpu_pairing);
    assert!(c.cluster.params.node.learn_power && c.cluster.params.node.balance_fabric);
    assert!(c.cluster.params.keep_events && c.cluster.params.market.is_some());
    assert_eq!(c.cluster.params.budgets[0].limit.metadata_ops, 1200);
    assert!(c.cluster.params.node.constrain_ram);
    assert!(c.cluster.params.node.private_tmp.as_ref().unwrap().shm);
    assert_eq!(c.cluster.params.plugins[0].name, "checks");
    assert_eq!(c.daemon.peers[0].key_file, dir.path().join("other.key"));
    assert!(step_settings(&config).kill_on_bad_exit);
    assert_eq!(
        mpi_settings(&config),
        (
            Some("pmi2".into()),
            Some("disable_slurm_hydra_bootstrap".into())
        )
    );
}

#[test]
fn rejects_typos_and_incompatible_declarations() {
    for (original, changed) in [
        ("schema = 1", "schema = 2"),
        ("\"desk\"", "\"../escape\""),
        ("[cluster]", "[cluster]\nSlurmctldPort = 0"),
        (
            "[cluster]",
            "[cluster]\nAuthAltParameters = 'jwt_key=ignored'",
        ),
        ("CPUs = 4", "CPUs = 4\nPort = 0"),
        ("schema = 1", "schema = 1\nmystery = 42"),
        ("[cluster]", "[cluster]\nInclude = \"other\""),
        ("[cluster]", "[cluster]\nPartitionName = \"injected\""),
        ("[cluster]", "[cluster]\nPlugStackConfig = \"/dev/null\""),
        ("[cluster]", "[cluster]\nTopologyPlugins = \"flat\""),
        ("\"desk\"", "\"desk\\nNodeName=b\""),
        ("CPUs = 4", "CPUs = 4\ncpus = 4"),
        ("CPUs = 4", "CPUs = 4\nProcs = 1"),
        ("CPUs = 4", "CPUs = 2"),
        ("CPUs = 4", "CPUs = \"4\""),
        ("CPUs = 4", " CPUs = -1"),
        ("CPUs = 4", "CPUs = 3.14"),
        ("RealMemory = 8192", "RealMemory = 512"),
        ("RealMemory = 8192", "RealMemory = 0"),
        ("MemSpecLimit", "MemSpecLimitt"),
        (
            "NodeSet = \"compute\"",
            "NodeSet = \"compute\"\nFeatre = \"missing\"",
        ),
        ("MinNodes = 1", "MinNodes = 3"),
        ("MaxNodes = 2", "MaxNodes = 0"),
        ("DefaultTime = \"15\"", "DefaultTime = \"120\""),
        ("MaxMemPerNode = 4096", "MaxMemPerNode = 120"),
        ("DefMemPerNode = 256", "DefMemPerNode = 9999"),
        ("Default = true", "Default = \"yes\""),
        ("\"compute\"\nDefault", "\"missing\"\nDefault"),
        ("\"gpu\", \"shard\"", "\"gpu\""),
        ("NodeName = [\"n1\", \"n2\"]", "NodeName = \"n[1-3]\""),
        ("Type = \"a100\"", "Type = \"wrong\""),
        (
            "File = \"/dev/nvidia[0-1]\"",
            "File = [\"/dev/a\", \"/dev/a\"]",
        ),
        ("/dev/nvidia[0-1]", "/dev/nvidia[0-2]"),
        ("/dev/nvidia[0-1]", "/dev/nvidia0"),
        ("PrivateTmp = true", "PrivateTmp = false"),
        ("topology/tree", "topology/flat"),
        ("SwitchName = \"leaf\"", "SwitchName = \"leaf\"\nBogus = 4"),
        ("ConstrainCores", "ConstrainCore"),
        ("AllowedRAMSpace = 95.5", "AllowedRAMSpace = nan"),
        ("Watts = 3200", "Watts = 3200\nDefaultWatts = 3201"),
        (
            "RequireScope = true",
            "RequireScope = true\nLend = true\nSpare = true",
        ),
        ("Hooks = [\"submit\"]", "Hooks = []"),
    ] {
        let modified = SINGLE.replace(original, changed);
        assert_ne!(modified, SINGLE, "{original:?}");
        let fail = from(&[("site.toml", &modified)]).unwrap_err();
        assert!(
            fail.to_string().contains("site.toml"),
            "{original} -> {changed}: {fail}"
        );
    }
}

#[test]
fn all_budget_dimensions_accept_explicit_units_with_conservative_rounding() {
    let config = SINGLE
        .replace(
            "Watts = 3200",
            "Watts = '3.2001kW'\nIoMiBps = '1.5GiB/s'\nNetworkMbps = '1.25Gbps'",
        )
        .replace(
            "NvmeMiB = 5000",
            "NvmeMiB = '1.6GiB'\nDefaultNvmeMiB = '1.001MiB'",
        )
        .replace("MetadataOps = 1200", "MetadataOps = '1.2kops/s'");
    let loaded = from(&[("site.toml", &config)]).unwrap();
    let domain = &loaded.cluster.params.budgets[0];
    assert_eq!(domain.limit.watts, 3200);
    assert_eq!(domain.limit.io_mibps, 1536);
    assert_eq!(domain.limit.network_mbps, 1250);
    assert_eq!(domain.limit.nvme_mib, 1638);
    assert_eq!(domain.floor.nvme_mib, 2);
    assert_eq!(domain.limit.metadata_ops, 1200);
}

#[test]
fn capacity_and_resource_checks_precede_use() {
    for line in [
        "Sockets = 65535\nCoresPerSocket = 65535\nThreadsPerCore = 2",
        "CPUs = 8\nThreadsPerCore = 3",
        "CPUs = 1\nMemSpecLimit = 100",
    ] {
        let text = format!(
            "schema=1\n[cluster]\nClusterName='c'\nSlurmctldHost='h'\n[[nodes]]\nNodeName='n'\nRealMemory=100\n{line}\n[[partitions]]\nPartitionName='p'\nNodes='ALL'"
        );
        assert!(from(&[("site.toml", &text)]).is_err(), "{line}");
    }
    let legacy =
        minimal("NodeName=n RealMemory=128 CPUs=2 ThreadsPerCore=2 CoresPerSocket=2 Sockets=1");
    assert_eq!(legacy.cluster.nodes[0].cpus(), 2);
}

#[test]
fn an_incompatible_field_reports_its_line_and_stops() {
    let text = SINGLE.replace("CPUs = 4", "CPUs = false");
    let failure = from(&[("example.toml", &text)]).unwrap_err();
    assert_eq!(
        failure.line,
        text.lines().position(|s| s == "CPUs = false").unwrap() + 1
    );
    assert!(failure.text.contains("CPUs"), "{failure}");
}
