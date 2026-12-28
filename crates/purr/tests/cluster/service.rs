//! Daemons run actual supervised commands. The checkpoint is a shared file.

use crate::harness::{Cluster, Plan, can_run};

fn status(c: &Cluster) -> String {
    c.run("purr", &["service", "status", "1"]).ok()
}

fn generation(c: &Cluster) -> String {
    status(c)
        .split_once("\"generation\":")
        .unwrap()
        .1
        .split(',')
        .next()
        .unwrap()
        .to_owned()
}

#[test]
fn a_warm_member_recovers_a_checkpoint_and_the_set_resizes_across_restart() {
    if !can_run() {
        return;
    }
    let c = Cluster::new(Plan {
        nodes: vec![2, 2, 2],
        ..Plan::default()
    });
    let script = r#"
set -e
if [ "$PURR_RANK" = 0 ] && [ -z "$PURR_RESUME_FROM" ]; then
    echo 7001 > checkpoint
    purr service save 42 checkpoint
fi
if [ -n "$PURR_RESUME_FROM" ]; then
    [ "$(cat "$PURR_RESUME_FROM")" = 7001 ] && [ "$PURR_SAVE_SEQUENCE" = 42 ] || exit 9
    echo "$SLURM_JOB_ID" > "restored.$PURR_WORLD_SIZE.$PURR_RANK"
fi
echo "$SLURM_JOB_ID" > "leader.$PURR_GENERATION.$PURR_RANK"
while :; do
    if [ -f fail ] && [ "$PURR_RANK" = 0 ] && mv fail done 2>/dev/null; then exit 7; fi
    sleep 0.05
done"#;
    let result = c
        .run(
            "purr",
            &[
                "service",
                "start",
                "--elastic",
                "--replicas=1",
                "--spares=1",
                "--max-replicas=2",
                "--warmup=touch warm.$SLURM_JOB_ID",
                "--",
                "sh",
                "-c",
                script,
            ],
        )
        .ok();
    assert_eq!(result.trim(), "1");
    c.wait("warm standby and a checkpoint", |c| {
        let s = status(c);
        s.matches("\"attempt\":").count() == 2 && s.contains("\"checkpoint\":\"checkpoint\"")
    });
    let first = generation(&c);
    let leader = format!("leader.{first}.0");
    c.wait("first leader", |c| c.path(&leader).exists());
    let old = c.read(&leader);
    assert!(c.path("warm.1").exists() && c.path("warm.2").exists());
    std::fs::write(c.path("fail"), "").unwrap();
    c.wait("spare restored the file", |c| {
        c.path("restored.1.0").exists()
    });
    assert_ne!(old, c.read("restored.1.0"));
    assert_ne!(
        c.run("purr", &["service", "check", "1", &first, old.trim(), "0"])
            .code,
        0
    );
    let second = generation(&c);
    assert_ne!(first, second);
    c.controller.as_ref().unwrap().restart();
    assert_eq!(generation(&c), second);
    assert_ne!(
        c.run("purr", &["service", "scale", "1", &first, "2"]).code,
        0
    );
    c.run("purr", &["service", "scale", "1", &second, "2"]).ok();
    c.wait("both ranks restored", |c| {
        c.path("restored.2.0").exists() && c.path("restored.2.1").exists()
    });
    assert_ne!(c.read("restored.2.0"), c.read("restored.2.1"));
    let expanded = generation(&c);
    c.run("purr", &["service", "scale", "1", &expanded, "1"])
        .ok();
    c.wait("single authorized rank", |c| {
        status(c).matches("\"authorized\":true").count() == 1
    });
    c.run("purr", &["service", "stop", "1"]).ok();
    c.wait("stopped service", |c| {
        c.run("squeue", &["-h"]).ok().trim().is_empty()
    });
}

#[test]
fn elastic_batch_plan_changes_the_rank_order_only_on_apply() {
    if !can_run() {
        return;
    }
    let c = Cluster::new(Plan {
        nodes: vec![2, 2],
        ..Plan::default()
    });
    let script = r#"
set -e
if [ -z "$PURR_RESUME_FROM" ]; then
    test -z "$PURR_LOCAL_BATCH$PURR_GLOBAL_BATCH"
    echo "$SLURM_JOB_ID" > "worker.$PURR_RANK"
    sleep 0.3
    if [ "$PURR_RANK" = 0 ]; then
        purr progress 1
        purr service save 1 ready
    else
        purr progress 1000
    fi
    touch "rate.$PURR_RANK"
else
    test "$PURR_GLOBAL_BATCH" = 64
    test "$PURR_PROGRESS_OFFSET" -gt 0
    echo "$SLURM_JOB_ID $PURR_LOCAL_BATCH" > "new.$PURR_RANK"
fi
exec sleep 60"#;
    c.run(
        "purr",
        &[
            "service",
            "start",
            "--elastic",
            "--replicas=2",
            "--",
            "sh",
            "-c",
            script,
        ],
    )
    .ok();
    c.wait("two progress rates and a checkpoint", |c| {
        c.path("rate.0").exists() && c.path("rate.1").exists()
    });
    let g = generation(&c);
    let args = ["service", "balance", "1", &g, "64"];
    let hint = c.run("purr", &args).ok();
    assert!(hint.contains("\"proposed\":"));
    assert_eq!(generation(&c), g);
    assert!(!c.path("new.0").exists());
    let mut apply = args.to_vec();
    apply.push("--apply");
    assert!(c.run("purr", &apply).ok().contains("\"balance\":"));
    assert_ne!(c.run("purr", &apply).code, 0);
    c.wait("new rank assignments", |c| {
        c.path("new.0").exists() && c.path("new.1").exists()
    });
    for (rank, items) in [(0, 63), (1, 1)] {
        let expected = c.read(&format!("worker.{}", 1 - rank));
        assert_eq!(
            c.read(&format!("new.{rank}")).trim(),
            format!("{} {items}", expected.trim())
        );
    }
    c.run("purr", &["service", "stop", "1"]).ok();
    c.wait("retired", |c| {
        c.run("squeue", &["-h"]).ok().trim().is_empty()
    });
}

#[test]
fn failed_warmup_cannot_become_a_rank() {
    if !can_run() {
        return;
    }
    let c = Cluster::new(Plan::default());
    c.run(
        "purr",
        &[
            "service",
            "start",
            "--warmup=touch checked; exit 2",
            "--",
            "touch",
            "incorrect",
        ],
    )
    .ok();
    c.wait("warmup ran", |c| c.path("checked").exists());
    assert!(status(&c).contains("\"workers\":[]"));
    c.run("purr", &["service", "stop", "1"]).ok();
    c.wait("cancelled", |c| {
        c.run("squeue", &["-h"]).ok().trim().is_empty()
    });
    assert!(!c.path("incorrect").exists());
}
