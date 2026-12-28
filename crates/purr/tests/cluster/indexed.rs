//! Indexed logs live in the test user's private state directory and survive the step.

use crate::harness::{Cluster, Plan, can_run};

#[test]
fn one_stream_per_step_keeps_rank_node_and_channel() {
    if !can_run() {
        return;
    }
    let c = Cluster::new(Plan {
        nodes: vec![2, 2],
        ..Plan::default()
    });
    let script = r#"echo "INFO ready $SLURM_PROCID"; echo "[ERROR] memory $SLURMD_NODENAME" >&2"#;
    let run = c.run(
        "srun",
        &["--indexed-logs", "-N2", "-n2", "sh", "-c", script],
    );
    assert_eq!(run.code, 0, "{run:?}");
    assert_eq!(run.out.lines().count(), 2);
    assert_eq!(run.err.lines().count(), 2);
    let logs = |args: &[&str]| c.run("purr", &[&["logs", "1"], args].concat());
    let errors = logs(&[
        "--rank=1",
        "--node=n1",
        "--severity=error",
        "--step=0",
        "--grep=memory n[0-9]$",
    ]);
    assert_eq!(
        errors.ok(),
        "[step=0 rank=1 node=n1 stderr error] [ERROR] memory n1\n"
    );
    let out = logs(&["--stream=stdout", "--rank", "0", "--raw"]);
    assert_eq!(out.ok(), "INFO ready 0\n");
    assert_eq!(logs(&["--rank=0", "--node=n1"]).ok(), "");
    assert_eq!(logs(&["--indexed", "-e"]).ok().lines().count(), 2);
    assert_eq!(logs(&["--indexed"]).ok().lines().count(), 4);
    for arg in [
        "--rank=-1",
        "--step=bad",
        "--grep=[",
        "--stream=log",
        "--severity=256",
        "--node=",
    ] {
        assert_ne!(logs(&[arg]).code, 0, "{arg}");
    }
    assert_ne!(logs(&["-e", "--stream=stdout"]).code, 0);
    assert_ne!(logs(&["--step=99"]).code, 0);
}

#[test]
fn indexed_steps_inside_a_batch_leave_the_normal_batch_file_alone() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    let job = c.sbatch(
        &["--indexed-logs", "-o", "batch"],
        "set -e\necho banner\nsrun echo alpha\nsrun echo beta",
    );
    let id = job.to_string();
    let both = c.run("purr", &["logs", "--indexed", "--raw", "-f", &id]);
    assert_eq!(both.ok(), "alpha\nbeta\n");
    let second = c.run("purr", &["logs", "--step=1", "--raw", &id]);
    assert_eq!(second.ok(), "beta\n");
    assert_eq!(c.run("purr", &["logs", &id]).ok(), "banner\nalpha\nbeta\n");
}

#[test]
fn follow_waits_for_the_job_and_shows_lines_before_it_finishes() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    let script = "srun sh -c 'echo first; while [ ! -f go ]; do sleep 0.05; done; echo last'";
    let job = c.sbatch(&["-H", "--indexed-logs", "-o", "batch"], script);
    let id = job.to_string();
    let file = std::fs::File::create(c.path("followed")).unwrap();
    let mut reader = c
        .command("purr", &["logs", "-f", "--raw", "--rank=0", &id])
        .stdout(file)
        .spawn()
        .unwrap();
    c.run("scontrol", &["release", &id]).ok();
    c.wait_file("followed", "first\n");
    assert_eq!(c.read("followed"), "first\n");
    assert!(reader.try_wait().unwrap().is_none());
    std::fs::write(c.path("go"), "").unwrap();
    c.wait("the log follower finished", |_| {
        reader.try_wait().unwrap().is_some()
    });
    let done = reader.wait_with_output().unwrap();
    assert!(done.status.success(), "{done:?}");
    assert_eq!(c.read("followed"), "first\nlast\n");
}

#[test]
fn plain_foreground_runs_capture_only_when_asked() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    let request = ["run", "-c1", "-m50M", "-t2m"];
    let plain = [&request[..], &["echo", "plain"]].concat();
    assert_eq!(c.run("purr", &plain).ok(), "plain\n");
    assert!(!c.path("home/purr/steps").exists());
    let args = [
        &request[..],
        &[
            "--indexed-logs",
            "sh",
            "-c",
            "printf 'ok'; printf 'bad' >&2",
        ],
    ]
    .concat();
    let said = c.run("purr", &args);
    assert_eq!(
        (said.code, said.out.as_str(), said.err.as_str()),
        (0, "ok", "bad")
    );
    let query = ["logs", "--raw", "--stream=stderr", "2"];
    assert_eq!(c.run("purr", &query).ok(), "bad");
    for option in ["--pty", "--output=file", "--error=file"] {
        let bad = c.run("srun", &["--indexed-logs", option, "true"]);
        assert_ne!(bad.code, 0);
        assert!(bad.err.contains("indexed logs require"), "{bad:?}");
    }
}
