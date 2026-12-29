//! Site feed, independent budget dimensions and data-local selection.

use crate::harness::{Cluster, Plan, can_run, reserve_port};
use std::os::unix::fs::PermissionsExt;

#[test]
fn simultaneous_domain_filters_survive_restart_and_reject_conflicting_hosts() {
    if !can_run() {
        return;
    }
    let c = Cluster::prepared(
        Plan {
            nodes: vec![2, 2, 2],
            ..Plan::default()
        },
        reserve_port(),
    );
    let mut conf = c.read("slurm.conf");
    for (i, location) in [
        "domain.rack.a,domain.leaf.1",
        "domain.rack.a,domain.leaf.2",
        "domain.rack.a,domain.leaf.2",
    ]
    .iter()
    .enumerate()
    {
        let node = format!("NodeName=n{i} ");
        conf = conf.replace(&node, &format!("{node}Feature={location} TmpDisk=500 "));
    }
    std::fs::write(&c.config, conf).unwrap();
    let c = c.started();
    for restriction in [
        "-w n0,n1",
        "--domains=leaf:1,leaf:1",
        "--domains=bogus:1",
        "--tmp=600M",
    ] {
        let mut args = vec!["-N2", "--domains=rack:1,leaf:1", "--wrap=true"];
        args.extend(restriction.split_ascii_whitespace());
        let result = c.run("sbatch", &args);
        assert_ne!(result.code, 0, "{restriction} {result:?}");
    }
    let job = c.sbatch(
        &["-N2", "--domains=rack:1,leaf:1", "--tmp=400M", "--hold"],
        "echo \"$SLURM_JOB_NODELIST\" > here",
    );
    c.controller.as_ref().unwrap().restart();
    c.run("scontrol", &["release", &job.to_string()]).ok();
    c.wait_state(job, &["COMPLETED"]);
    assert_eq!(c.read("here").trim(), "n[1-2]");
}

#[test]
fn the_site_cache_report_guides_a_live_storage_claim() {
    if !can_run() {
        return;
    }
    let feed = tempfile::tempdir().unwrap();
    for i in 0..2 {
        let path = feed.path().join(format!("n{i}"));
        std::fs::write(
            &path,
            if i == 0 {
                "20 40 50 0 0 other"
            } else {
                "28 55 80 0 0 corpus"
            },
        )
        .unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let c = Cluster::new(Plan {
        nodes: vec![2, 2],
        own: format!(
            "PlacementMeter={}/%N\nBalanceFabric=yes\nBudget=filesystem Partitions=main MetadataOps=500 NvmeMiB=2048\n",
            feed.path().display()
        ),
        ..Plan::default()
    });
    let config = c.run("scontrol", &["show", "config"]).ok();
    assert!(
        config.contains("BalanceFabric") && config.contains("MetadataOps=500"),
        "{config}"
    );
    let id = c.sbatch(
        &[
            "--dataset=corpus",
            "--metadata-ops=0.5kops/s",
            "--nvme-mib=1GiB",
        ],
        "echo \"$SLURM_JOB_NODELIST\" > here; while [ ! -f proceed ]; do sleep 0.05; done",
    );
    c.wait_file("here", "n1");
    let next = c.sbatch(&["--metadata-ops=1"], "touch finish");
    assert_eq!(c.shown(next, "JobState"), "PENDING");
    std::fs::write(c.path("proceed"), "").unwrap();
    assert_eq!(c.wait_state(id, &["COMPLETED", "FAILED"]), "COMPLETED");
    assert_eq!(c.wait_state(next, &["COMPLETED", "FAILED"]), "COMPLETED");
    assert!(c.path("finish").exists());
}
