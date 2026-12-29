use crate::harness::{Cluster, Plan, can_run};

#[test]
fn native_move_resumes_on_the_other_node_and_coalesces_the_first() {
    if !can_run() {
        return;
    }
    let c = Cluster::new(Plan {
        nodes: vec![4, 4],
        own: "Partition=main Compact=yes GraceTime=10\n".into(),
        ..Plan::default()
    });
    let moving = c.sbatch(
        &["--movable", "-c2"],
        r#"
if [ -n "$PURR_RESUME_FROM" ]; then
    test "$(cat "$PURR_RESUME_FROM")" = 77 || exit 98
    echo "$SLURM_JOB_NODELIST" > destination
    exit 0
fi
trap 'echo 77 > shared && purr checkpoint shared; exit 0' TERM
echo "$SLURM_JOB_NODELIST" > source
while :; do sleep 0.05; done
"#,
    );
    c.wait("ready for migration", |c| c.path("source").exists());
    let first = c.read("source");
    let other = if first.trim() == "n0" { "n1" } else { "n0" };
    let blocker = c.sbatch(&["-c2", "-w", other], "touch blocker; sleep 60");
    c.wait("two partial nodes", |c| c.path("blocker").exists());
    let wide = c.sbatch(&["-w", first.trim(), "-c4"], "echo whole > coalesced");
    c.wait_file("coalesced", "whole");
    c.wait_file("destination", other);
    assert_eq!(c.wait_state(moving, &["COMPLETED", "FAILED"]), "COMPLETED");
    assert_eq!(c.wait_state(wide, &["COMPLETED", "FAILED"]), "COMPLETED");
    c.run("scancel", &[&blocker.to_string()]).ok();
}

#[test]
fn an_urgent_job_starts_only_after_the_preempted_script_has_saved_and_exited() {
    if !can_run() {
        return;
    }
    let c = Cluster::new(Plan {
        conf: "PreemptType=preempt/partition_prio\nPreemptMode=REQUEUE\n\
               PartitionName=low Nodes=ALL PriorityTier=1 GraceTime=15\n\
               PartitionName=urgent Nodes=ALL PriorityTier=10 PreemptMode=OFF"
            .into(),
        ..Plan::default()
    });
    let script = r#"
if [ -n "${PURR_RESUME_FROM:-}" ]; then
    test "$PURR_RESUME_FROM" = saved-7 && test -e urgent-finished || exit 4
    echo resumed >> order
    exit 0
fi
trap 'echo saved >> order && purr checkpoint saved-7 && echo leaving >> order; exit 0' TERM
purr progress 7 --checkpoint-every 10 || exit 1
echo ready > ready
while :; do sleep 0.05; done
"#;
    let first = c.sbatch(
        &["-p", "low", "-c4", "--requeue", "--save-and-yield"],
        script,
    );
    c.wait_file("ready", "ready");
    let second = c.sbatch(
        &["-p", "urgent", "-c4"],
        "echo urgent >> order; touch urgent-finished",
    );
    assert_eq!(c.wait_state(second, &["COMPLETED", "FAILED"]), "COMPLETED");
    assert_eq!(c.wait_state(first, &["COMPLETED", "FAILED"]), "COMPLETED");
    assert_eq!(c.read("order"), "saved\nleaving\nurgent\nresumed\n");
    let status = c.run("purr", &["status", &first.to_string()]).ok();
    assert!(
        status.contains(&format!("\"for_job\": {second}")),
        "{status}"
    );
    let replay = c
        .run(
            "purr",
            &["events", "--jobs", &first.to_string(), "--since=0"],
        )
        .ok();
    for item in [
        "\"event\":\"progress\"",
        "\"steps_to_checkpoint\":3",
        "\"event\":\"preempting\"",
        "\"event\":\"checkpoint\"",
    ] {
        assert!(replay.contains(item), "missing {item} from {replay}");
    }
    assert!(!replay.contains("saved-7"));
}

#[test]
fn the_script_saves_before_yielding_and_resumes_from_its_checkpoint() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    let script = r#"
if [ -n "${PURR_RESUME_FROM:-}" ]; then
    test "$PURR_RESUME_FROM" = step-40 && test "$(cat "$PURR_RESUME_FROM")" = saved || exit 1
    echo "resumed $SLURM_RESTART_COUNT" > resumed
    exit 0
fi
trap 'echo saved > step-40 && purr checkpoint step-40; exit 0' TERM
purr progress 40 || exit 2
echo yes > ready
while :; do sleep 0.1; done
"#;
    let job = c.sbatch(&["--save-and-yield", "-o", "out"], script);
    let id = job.to_string();
    c.wait_file("ready", "yes");
    let status = c.run("purr", &["status", &id]).ok();
    assert!(status.contains("\"steps\": 40"), "{status}");
    c.run("purr", &["yield", &id]).ok();
    c.wait_file("resumed", "resumed 1");
    assert_eq!(c.wait_state(job, &["COMPLETED", "FAILED"]), "COMPLETED");
    assert_eq!(c.read("step-40"), "saved\n");
}
