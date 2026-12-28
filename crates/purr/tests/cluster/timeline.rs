//! Replay the exact retained events using two different site policies.

use crate::harness::{Cluster, Plan, can_run};

#[test]
fn native_replay_observes_dependencies_and_a_partition_without_a_start() {
    if !can_run() {
        return;
    }
    let mut c = Cluster::new(Plan {
        own: "KeepEvents=yes\n".into(),
        ..Plan::default()
    });
    let first = c.sbatch(&["--hold"], "echo first >> happened");
    let second = c.sbatch(
        &[&format!("--dependency=afterok:{first}")],
        "echo second >> happened",
    );
    c.run("scontrol", &["release", &first.to_string()]).ok();
    assert_eq!(c.wait_state(second, &["COMPLETED", "FAILED"]), "COMPLETED");
    c.controller = None;
    let candidate = c.read("slurm.conf").replace("State=UP", "State=DOWN");
    std::fs::write(c.path("blocked.conf"), candidate).unwrap();
    let report = c
        .run(
            "purr",
            &["replay", "--events", "state", "slurm.conf", "blocked.conf"],
        )
        .ok();
    assert!(report.contains("recorded\t2\t2\t2"), "{report}");
    assert!(report.contains("slurm.conf\t2\t"), "{report}");
    assert!(report.contains("blocked.conf\t0\t0\t0"), "{report}");
    assert!(report.contains("CPU_Jain"), "{report}");
    assert_eq!(c.read("happened"), "first\nsecond\n");
}
