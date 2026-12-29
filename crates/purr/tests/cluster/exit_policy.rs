//! Exit code policies on private, real batch daemons.

use crate::harness::{Cluster, Plan, can_run};

fn cluster() -> Cluster {
    Cluster::new(Plan {
        nodes: vec![2, 2],
        conf: "RequeueExit=40-42,44\nRequeueExitHold=43-44\nMaxBatchRequeue=2\n".into(),
        ..Plan::default()
    })
}

#[test]
fn a_restart_preserves_the_job_id_and_each_attempt_has_its_own_result() {
    if !can_run() {
        return;
    }
    let c = cluster();
    let config = c.run("scontrol", &["show", "config"]).ok();
    for (key, value) in [("RequeueExit", "40-42,44"), ("RequeueExitHold", "43-44")] {
        assert!(
            config.lines().any(|line| line
                .split_once('=')
                .is_some_and(|(k, v)| k.trim() == key && v.trim() == value)),
            "{config}"
        );
    }
    let script = r#"echo "$SLURM_JOB_ID:${SLURM_RESTART_COUNT:-0}"
if [ "${SLURM_RESTART_COUNT:-0}" -eq 0 ]; then exit 41; fi
exit 0"#;
    let job = c.sbatch(&["-N2", "-o", "attempts", "--open-mode=append"], script);
    c.wait_state(job, &["COMPLETED"]);
    assert_eq!(c.read("attempts"), format!("{job}:0\n{job}:1\n"));
    let id = job.to_string();
    let history = c
        .run(
            "sacct",
            &["-DnPX", "-j", &id, "-o", "State,ExitCode,Restarts"],
        )
        .ok();
    assert_eq!(history, "FAILED|41:0|0\nCOMPLETED|0:0|1\n");
    let strict = c.sbatch(&["--no-requeue"], "exit 41");
    c.wait_state(strict, &["FAILED"]);
    assert_eq!(c.shown(strict, "Restarts"), "0");
}

#[test]
fn special_exit_survives_recovery_and_runs_only_after_release() {
    if !can_run() {
        return;
    }
    let c = cluster();
    let job = c.sbatch(
        &["-N2"],
        r#"if [ -z "$SLURM_RESTART_COUNT" ]; then exit 44; fi
test "$SLURM_RESTART_COUNT" = 1"#,
    );
    let id = job.to_string();
    let held = |c: &Cluster| {
        c.run("squeue", &["-h", "-t", "SE", "-o", "%i|%t|%T"])
            .out
            .trim()
            == format!("{id}|SE|SPECIAL_EXIT")
    };
    c.wait("the exit held the job", held);
    c.controller.as_ref().unwrap().restart();
    c.wait("the held job recovered", held);
    assert_eq!(c.shown(job, "JobState"), "SPECIAL_EXIT");
    assert_eq!(c.shown(job, "ExitCode"), "44:0");
    assert_eq!(c.shown(job, "Restarts"), "1");
    c.run("scontrol", &["release", &id]).ok();
    c.wait_state(job, &["COMPLETED"]);
    assert_eq!(c.shown(job, "Restarts"), "1");
}

#[test]
fn cancelling_a_held_retry_does_not_duplicate_completed_step_records() {
    if !can_run() {
        return;
    }
    let c = cluster();
    let id = c.sbatch(&[], "srun true; exit 43").to_string();
    c.wait("held retry", |c| {
        c.run("squeue", &["-h", "-t", "SE", "-o", "%i"]).out.trim() == id
    });
    c.controller.as_ref().unwrap().restart();
    c.wait("held retry recovered", |c| {
        c.run("squeue", &["-h", "-t", "SE", "-o", "%i"]).out.trim() == id
    });
    c.run("scancel", &[&id]).ok();
    let read = || {
        c.run("sacct", &["-DnP", "-j", &id, "-o", "JobID,State,Restarts"])
            .ok()
    };
    let rows = read();
    assert_eq!(rows.matches(&format!("{id}.batch|")).count(), 1, "{rows}");
    assert_eq!(rows.matches(&format!("{id}.0|")).count(), 1, "{rows}");
    let uid = rustix::process::getuid().as_raw();
    let expected = format!("{id}|CANCELLED by {uid}|1");
    assert_eq!(rows.lines().last(), Some(expected.as_str()), "{rows}");
    c.controller.as_ref().unwrap().restart();
    c.wait("cancelled attempt recovered", |c| {
        c.run("squeue", &["-h"]).code == 0
    });
    assert_eq!(read(), rows);
}

#[test]
fn an_unending_retry_is_held_and_can_be_cancelled() {
    if !can_run() {
        return;
    }
    let c = cluster();
    let job = c.sbatch(&["-o", "loops", "--open-mode=append"], "echo try; exit 42");
    c.wait("the retry limit", |c| {
        c.shown(job, "JobState") == "REQUEUE_HOLD"
    });
    assert_eq!(c.read("loops"), "try\ntry\ntry\n");
    assert_eq!(c.shown(job, "Reason"), "JobHoldMaxRequeue");
    let id = job.to_string();
    c.run("scancel", &[&id]).ok();
    c.wait_state(job, &["CANCELLED"]);
    assert_eq!(c.read("loops"), "try\ntry\ntry\n");
}
