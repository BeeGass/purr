//! Heterogeneous submissions over real private sockets and two node daemons.

use crate::harness::{Cluster, Plan, can_run};

#[test]
fn grouped_components_await_their_peer_across_a_restart() {
    if !can_run() {
        return;
    }
    let c = Cluster::new(Plan {
        nodes: vec![2, 4],
        ..Plan::default()
    });
    let bad = c.run(
        "purr",
        &[
            "group",
            "--wrap=exit 1",
            ":",
            "--partition=missing",
            "--wrap=exit 2",
        ],
    );
    assert_ne!(bad.code, 0);
    assert_eq!(c.run("squeue", &["-h"]).ok(), "");
    let missing = c.run(
        "purr",
        &[
            "group",
            "-p",
            "ma*",
            "--wrap=true",
            ":",
            "-w",
            "unknown*",
            "--wrap=false",
        ],
    );
    assert_ne!(missing.code, 0);
    assert_eq!(c.run("squeue", &["-h"]).ok(), "");
    let a =
        "--wrap=echo $SLURM_HET_JOB_ID/$SLURM_HET_GROUP/$SLURM_HET_SIZE/$PURR_GROUP_JOBS > first";
    let b =
        "--wrap=echo $SLURM_HET_JOB_ID/$SLURM_HET_GROUP/$SLURM_HET_SIZE/$PURR_GROUP_JOBS > second";
    let result = c
        .run(
            "purr",
            &[
                "group", "-p", "ma*", "-w", "n0", "-c2", a, ":", "--hold", "-p", "m?in", "-w",
                "n1", "-c4", b,
            ],
        )
        .ok();
    let ids: Vec<_> = result.split_whitespace().collect();
    assert_eq!(ids, ["1", "2"]);
    assert_eq!(c.shown(1, "JobState"), "PENDING");
    c.controller.as_ref().unwrap().restart();
    assert_eq!(c.shown(1, "JobState"), "PENDING");
    assert!(!c.path("first").exists());
    c.run("scontrol", &["release", "2"]).ok();
    c.wait_state(1, &["COMPLETED"]);
    c.wait_state(2, &["COMPLETED"]);
    assert_eq!(c.read("first"), "1/0/2/1,2\n");
    assert_eq!(c.read("second"), "1/1/2/1,2\n");
    assert_eq!(c.shown(1, "StartTime"), c.shown(2, "StartTime"));
}
