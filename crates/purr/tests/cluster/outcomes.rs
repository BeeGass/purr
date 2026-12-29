//! Outcomes: written to the file of `PURR_OUTCOME` or said with `purr outcome`, shown with
//! the job, and waited for with `afterif`.

use crate::harness::{Cluster, can_run};

#[test]
fn a_verified_output_reaches_a_dependent_after_controller_restart() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    let producer = c.sbatch(
        &["-o", "publish-log"],
        r#"
set -e
printf 'one\ntwo' > chunk
purr artifact put chunk chunk > receipt
purr artifact put chunk chunk > again
cmp receipt again
printf three > chunk
if purr artifact put chunk chunk; then exit 8; fi
echo artifact.chunk.rows=9 >> "$PURR_OUTCOME"
touch ready
while [ ! -e finish ]; do sleep 0.05; done
"#,
    );
    c.wait("published", |c| c.path("ready").exists());
    let put = c.read("receipt");
    let hash = put
        .split("\"sha256\":\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    let after = format!(
        "--dependency=afterif:{producer}:artifact.chunk.rows.eq.2:artifact.chunk.bytes.eq.7:artifact.chunk.sha256.eq.{hash}"
    );
    let consumer = c.sbatch(
        &[&after],
        &format!("purr artifact get {producer} chunk copy --expect {hash}"),
    );
    let id = producer.to_string();
    let get = |file: &str| c.run("purr", &["artifact", "get", &id, "chunk", file]);
    assert_ne!(get("early").code, 0);
    c.controller.as_ref().unwrap().restart();
    std::fs::write(c.path("finish"), "").unwrap();
    assert_eq!(
        c.wait_state(consumer, &["COMPLETED", "FAILED", "CANCELLED"]),
        "COMPLETED",
        "{}",
        c.read("publish-log")
    );
    assert_eq!(c.read("copy"), "one\ntwo");
    assert_ne!(get("copy").code, 0);
    let wrong = "0".repeat(64);
    assert_ne!(
        c.run(
            "purr",
            &["artifact", "get", &id, "chunk", "wrong", "--expect", &wrong]
        )
        .code,
        0
    );
    assert!(!c.path("wrong").exists());
    assert!(!c.path("early").exists());
}

#[test]
fn a_job_waits_for_what_another_found() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    let script = "echo loss=0.25 >> \"$PURR_OUTCOME\"\npurr outcome stage=done\n\
                  while [ ! -e go ]; do sleep 0.1; done";
    let first = c.sbatch(&["-J", "train"], script);
    let after = |conditions: &str| format!("--dependency=afterif:{first}:{conditions}");
    let good = c.sbatch(&[&after("loss.lt.0.5:stage.eq.done")], "true");
    let bad = c.sbatch(
        &[&after("loss.gt.0.5"), "--kill-on-invalid-dep=yes"],
        "true",
    );
    let waits = c.run("squeue", &["-h", "-j", &good.to_string(), "-o", "%E"]);
    assert_eq!(
        waits.line(),
        format!("afterif:{first}:loss.lt.0.5:stage.eq.done(unfulfilled)")
    );
    // Said while it runs, it is there while it runs.
    c.wait("the outcome is there", |c| {
        let job = first.to_string();
        let shown = c.run("scontrol", &["show", "job", &job]).out;
        shown.contains("Outcome=stage=done\n")
    });
    std::fs::write(c.path("go"), "").unwrap();
    assert_eq!(c.wait_state(good, &["COMPLETED"]), "COMPLETED");
    assert!(c.wait_state(bad, &["CANCELLED"]).starts_with("CANCELLED"));
    // What the file said came with the end.
    assert_eq!(c.shown(first, "Outcome"), "stage=done,loss=0.25");
    let said = c.run("purr", &["outcome", &format!("--job={first}")]).ok();
    assert_eq!(said, "stage=done\nloss=0.25\n");
    let records = c.run("sacct", &["-j", &first.to_string(), "--json"]).ok();
    assert!(records.contains("\"loss\": \"0.25\""), "{records}");
    let why = c.run("purr", &["why", &bad.to_string()]).ok();
    assert!(why.contains("was cancelled"), "{why}");
    // Once it is over, what it found stands.
    let late = c.run("purr", &["outcome", &format!("--job={first}"), "loss=1"]);
    assert_eq!(late.code, 1, "{late:?}");
}
