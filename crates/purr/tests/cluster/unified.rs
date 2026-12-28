//! One real controller and two workers read just the designated TOML file.
use crate::harness::{Cluster, Plan, can_run, reserve_port};
use std::fmt::Write as _;
use std::os::unix::fs::MetadataExt;

fn export(c: &Cluster, path: &str) -> purr_conf::Loaded {
    let out = c.run("scontrol", &["write", "config", path]).ok();
    let saved = out
        .trim()
        .strip_prefix("Configuration data saved to ")
        .unwrap();
    assert!(saved.starts_with(&format!("{path}.")));
    let file = c.path(saved);
    assert_eq!(std::fs::metadata(&file).unwrap().mode() & 0o777, 0o600);
    purr_conf::load(&file).unwrap()
}

#[test]
fn write_config_preserves_the_accepted_main_file_and_live_admin_state() {
    use purr_core::cluster::{NodeAdmin, PartitionState};
    if !can_run() {
        return;
    }
    let c = Cluster::prepared(Plan::default(), reserve_port());
    let mut original = c.read("slurm.conf");
    original.push_str("\nInclude extra.conf\n");
    std::fs::write(
        c.path("extra.conf"),
        "PartitionName=gpu Nodes=n0 State=UP\n",
    )
    .unwrap();
    std::fs::write(&c.config, &original).unwrap();
    let c = c.started();
    c.run("scontrol", &["update", "PartitionName=gpu", "State=DOWN"])
        .ok();
    c.run(
        "scontrol",
        &["update", "NodeName=n0", "State=DRAIN", "Reason=check #2"],
    )
    .ok();
    std::fs::write(c.path("extra.conf"), "PartitionName=staged Nodes=n0\n").unwrap();
    let site = export(&c, "new.conf");
    assert!(
        site.cluster
            .partitions
            .iter()
            .any(|p| p.name == "gpu" && p.state == PartitionState::Down)
    );
    assert!(!site.cluster.partitions.iter().any(|p| p.name == "staged"));
    assert_eq!(site.cluster.nodes[0].initial, NodeAdmin::Drain);
    assert_eq!(site.cluster.nodes[0].reason.as_deref(), Some("check #2"));
    assert_eq!(c.read("slurm.conf"), original);
    assert_ne!(c.run("scontrol", &["write", "config", "a", "b"]).code, 0);
}

#[test]
fn invalid_reload_keeps_the_previous_cluster_and_a_fix_is_live() {
    if !can_run() {
        return;
    }
    let controller = reserve_port();
    let port = controller.local_addr().unwrap().port();
    let mut c = Cluster::prepared(
        Plan {
            nodes: vec![2, 2],
            ..Plan::default()
        },
        controller,
    );
    let dir = c.path("");
    let at = dir.display();
    let mut text = format!(
        r#"schema = 1
[cluster]
ClusterName = "alpha"
SlurmctldHost = "control(127.0.0.1)"
SlurmctldPort = {port}
StateSaveLocation = "{at}/state"
SlurmdSpoolDir = "{at}/spool-%n"
ReturnToService = 1
KillWait = 1
SelectTypeParameters = "CR_CPU_Memory"
DefMemPerCPU = 50
[purr]
KeyFile = "cluster.key"
[cgroup]
ConstrainRAMSpace = true
ConstrainSwapSpace = true
AllowedSwapSpace = 0
[[partitions]]
PartitionName = "main"
Nodes = "ALL"
Default = true
"#
    );
    let conf = c.read("slurm.conf");
    for (i, port) in conf
        .split_whitespace()
        .filter_map(|w| w.strip_prefix("Port="))
        .enumerate()
    {
        write!(
            text,
            r#"[[nodes]]
NodeName = "n{i}"
NodeAddr = "127.0.0.1"
Port = {port}
CPUs = 2
RealMemory = 1000
"#
        )
        .unwrap();
    }
    c.config = c.path("site.toml");
    let write = |c: &Cluster, value: &str| std::fs::write(&c.config, value).unwrap();
    write(&c, &text);
    std::fs::write(c.path("purr.conf"), "KeyFile=missing\n").unwrap();
    let c = c.started();
    c.run("purr", &["check", "--config", "site.toml"]).ok();
    let next = format!("{text}\n[[partitions]]\nPartitionName='added'\nNodes='n1'\n");
    write(
        &c,
        &next.replace(
            "RealMemory = 1000",
            "RealMemory = 1000\nMemSpecLimit = 1000",
        ),
    );
    assert_ne!(c.run("purr", &["check", "--config", "site.toml"]).code, 0);
    let failed = c.run("scontrol", &["reconfigure"]);
    assert_ne!(failed.code, 0, "{failed:?}");
    assert!(failed.err.contains("MemSpecLimit"), "{failed:?}");
    let current = export(&c, "accepted");
    assert!(!current.cluster.partitions.iter().any(|p| p.name == "added"));
    let partitions = || c.run("sinfo", &["-h", "-o", "%P"]).ok();
    assert!(!partitions().contains("added"));
    let job = c.sbatch(&["-N2"], "exit 0");
    c.wait_state(job, &["COMPLETED"]);
    write(&c, &next);
    c.run("scontrol", &["reconfigure"]).ok();
    assert!(partitions().contains("added"));
    assert!(
        export(&c, "updated")
            .cluster
            .partitions
            .iter()
            .any(|p| p.name == "added")
    );
    let job = c.sbatch(&["-p", "added"], "exit 0");
    c.wait_state(job, &["COMPLETED"]);
    c.controller.as_ref().unwrap().restart();
    c.wait("the new partition recovered", |c| {
        c.run("sinfo", &["-h", "-o", "%P"]).out.contains("added")
    });
}
