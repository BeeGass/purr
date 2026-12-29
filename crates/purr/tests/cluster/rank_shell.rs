//! Rank selection, authorization through the controller, binding inheritance,
//! and both directions of lifetime isolation.
use std::os::unix::fs::PermissionsExt;

use crate::harness::{Cluster, Plan, can_run, reserve_port};

fn gone(c: &Cluster, file: &str) -> bool {
    let pid = c.read(file).trim().parse::<u32>().unwrap();
    !std::path::Path::new(&format!("/proc/{pid}")).exists()
}

#[test]
fn a_terminal_and_the_original_scope_are_both_preserved() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    let job = c.sbatch(
        &[],
        "echo ready > ready; until [ -e finish ]; do sleep 0.05; done",
    );
    c.wait_file("ready", "ready");
    let id = job.to_string();
    let terminal = crate::top::Terminal::new();
    let command = c.command(
        "purr",
        &[
            "shell",
            "--rank=0",
            "--step=batch",
            &id,
            "sh",
            "-c",
            "test -t 0 && test -t 1 && echo terminal-for-$PURR_TARGET_STEP",
        ],
    );
    let output = terminal.run(command);
    assert!(output.contains("terminal-for-batch"), "{output}");
    c.run("purr", &["agent", "start", "separate", "--json"])
        .ok();
    let mut outside = c.command("purr", &["shell", "--rank=0", &id, "touch", "outside"]);
    outside.env("PURR_SCOPE", "separate");
    let denied = c.finish(outside, "");
    assert_ne!(denied.code, 0, "{denied:?}");
    let debug = ["--exact", &id, "touch", "outside"];
    for (name, value) in [("PURR_SCOPE", "separate"), ("SLURM_JWT", "unverified")] {
        let mut outside = c.command("sdebug", &debug);
        outside.env(name, value);
        let denied = c.finish(outside, "");
        assert!(
            denied.code != 0 && denied.err.contains("unscoped Unix owner"),
            "{denied:?}"
        );
    }
    let unavailable = c.run("sdebug", &debug);
    assert_ne!(unavailable.code, 0, "{unavailable:?}");
    assert!(
        unavailable.err.contains("system node daemon"),
        "{unavailable:?}"
    );
    assert!(!c.path("outside").exists());
    std::fs::write(c.path("finish"), "").unwrap();
    c.wait_state(job, &["COMPLETED"]);
}

#[test]
fn expiry_between_lookup_and_launch_never_attaches_to_a_replacement_rank() {
    use purr_core::ids::{JobId, Run};
    use purr_core::job::StepId;
    use purr_core::step::{Extras, FromStep, Knock, NodeChoice, StepRequest, StepSpec};
    use purr_net::{Conn, paths};
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    let id = c.sbatch(
        &["--mem=128M"],
        r"srun -n1 sh -c 'touch one; until test -e next; do sleep 0.05; done'
srun -n1 sh -c 'touch two; until test -e finish; do sleep 0.05; done'",
    );
    let run = Run {
        job: JobId(id),
        attempt: 0,
    };
    let ask = |request: &Knock| {
        let mut conn = Conn::connect(&paths::node(&c.from)).unwrap();
        conn.stream()
            .set_read_timeout(Some(std::time::Duration::from_secs(3)))
            .unwrap();
        conn.send(request).unwrap();
        conn.recv::<FromStep>().unwrap().unwrap()
    };
    c.wait("first rank started", |c| c.path("one").exists());
    let FromStep::RankSlots(slots) = ask(&Knock::RankSlots(run, 0)) else {
        panic!("no rank lookup")
    };
    let slot = slots
        .into_iter()
        .find(|s| s.step == StepId::Num(0))
        .unwrap();
    std::fs::write(c.path("next"), "").unwrap();
    c.wait("the replacement rank started", |c| c.path("two").exists());
    assert_eq!(at(&c, id, 0, "echo $PURR_TARGET_STEP"), "1\n");
    let request = StepRequest {
        job: run.job,
        immediate: true,
        spec: StepSpec {
            name: "stale".into(),
            argv: vec!["/bin/true".into()],
            ntasks: Some(1),
            nodes: Some(1),
            cpus_per_task: Some(1),
            overlap: true,
            ..StepSpec::default()
        },
    };
    let extras = Extras {
        nodes: NodeChoice {
            only: vec!["n0".into()],
            ..NodeChoice::default()
        },
        ..Extras::default()
    };
    let rejected = ask(&Knock::RankShell(Box::new(request), Box::new(extras), slot));
    assert!(
        matches!(rejected,FromStep::Refused(ref why) if why.contains("ended")),
        "{rejected:?}"
    );
    std::fs::write(c.path("finish"), "").unwrap();
    c.wait_state(id, &["COMPLETED"]);
}

#[test]
fn an_old_shepherd_cannot_downgrade_a_rank_shell_to_a_regular_step() {
    let Some(binary) = std::env::var_os("PURR_V3_VERSION") else {
        eprintln!("skipped: requires PURR_V3_VERSION");
        return;
    };
    if !can_run() {
        return;
    }
    let c = Cluster::new(Plan {
        binary: binary.into(),
        ..Plan::default()
    });
    let job = c.sbatch(
        &[],
        "echo ready > ready; until [ -e finish ]; do sleep 0.05; done",
    );
    c.wait_file("ready", "ready");
    let new = std::path::Path::new(crate::harness::BINARY);
    c.upgrade(None, new);
    c.install_commands(new);
    c.wait("new controller ready", |c| {
        c.run("squeue", &["-h"]).code == 0
    });
    let id = job.to_string();
    let unavailable = c.run("purr", &["shell", "--rank=0", &id, "touch", "never"]);
    assert_ne!(unavailable.code, 0);
    assert!(!c.path("never").exists());
    assert_eq!(
        c.run("purr", &["shell", &id, "echo", "normal"]).ok(),
        "normal\n"
    );
    std::fs::write(c.path("finish"), "").unwrap();
    c.wait_state(job, &["COMPLETED"]);
}

#[test]
fn exact_debug_never_downgrades_to_a_legacy_rank_shell() {
    let Some(binary) = std::env::var_os("PURR_V4_VERSION") else {
        eprintln!("skipped: requires PURR_V4_VERSION with legacy rank-shell support");
        return;
    };
    if !can_run() {
        return;
    }
    let c = Cluster::new(Plan {
        binary: binary.into(),
        ..Plan::default()
    });
    let job = c.sbatch(
        &[],
        "echo ready > ready; until [ -e finish ]; do sleep .05; done",
    );
    c.wait_file("ready", "ready");
    let current = std::path::Path::new(crate::harness::BINARY);
    c.upgrade(None, current);
    let id = job.to_string();
    // The v4 CLI can still read the new controller. The new debugger
    // needs its own CLI and must consult the retained v4 supervisor.
    c.wait("previous local client sees the retained attempt", |c| {
        let result = c.run("squeue", &["-h", "-j", &id, "-o", "%i"]);
        result.code == 0 && result.out.trim() == id
    });
    c.install_commands(current);
    c.wait("new controller ready", |c| {
        c.run("squeue", &["-h"]).code == 0
    });
    let result = c.run("sdebug", &["--exact", &id, "touch", "never"]);
    assert_ne!(result.code, 0, "{result:?}");
    assert!(!c.path("never").exists());
    assert_eq!(c.run("sdebug", &[&id, "echo", "legacy"]).ok(), "legacy\n");
    std::fs::write(c.path("finish"), "").unwrap();
    c.wait_state(job, &["COMPLETED"]);
}

fn at(c: &Cluster, job: u32, rank: u32, command: &str) -> String {
    c.run(
        "purr",
        &[
            "shell",
            "--rank",
            &rank.to_string(),
            &job.to_string(),
            "--",
            "sh",
            "-c",
            command,
        ],
    )
    .ok()
}

fn shell_output(c: &Cluster, id: &str, select: &[&str], command: &str) -> String {
    let mut args = vec!["shell"];
    args.extend_from_slice(select);
    args.extend([id, "sh", "-c", command]);
    c.run("purr", &args).ok()
}

#[test]
fn remote_rank_follows_its_node_affinity_and_lifetime() {
    if !can_run() {
        return;
    }
    let c = Cluster::new(Plan {
        nodes: vec![2, 2],
        ..Plan::default()
    });
    let script = r#"srun -N2 -n4 --cpu-bind=threads sh -c '
echo "$SLURMD_NODENAME|$$|$(grep Cpus_allowed_list /proc/self/status)|$(cat /proc/self/cgroup)" > "rank-$SLURM_PROCID"
until test -e "exit-$SLURM_PROCID" || test -e finish; do sleep 0.04; done'
"#;
    let job = c.sbatch(&["-N2", "-n4", "--mem=128M", "-o", "output"], script);
    let id = job.to_string();
    c.wait_file("rank-3", "step_0");
    let original = c.read("rank-3");
    let reply = at(
        &c,
        job,
        3,
        r#"echo "$SLURMD_NODENAME|$PURR_TARGET_PID|$(grep Cpus_allowed_list /proc/self/status)|$(cat /proc/self/cgroup)"
echo "$PURR_TARGET_STEP:$PURR_TARGET_RANK:$PURR_TARGET_ATTEMPT""#,
    );
    let mut lines = reply.lines();
    let path = lines.next().unwrap();
    assert!(
        path.starts_with(&format!("{}/shell_", original.trim_end())),
        "{reply} against {original}"
    );
    assert!(path.starts_with("n1|"));
    assert_eq!(lines.next(), Some("0:3:0"));
    // A command that exits on its own (and its stray child) cannot end the target.
    let detached = c.run(
        "purr",
        &[
            "shell",
            &id,
            "--rank=3",
            "--step=0",
            "--",
            "sh",
            "-c",
            "sleep 60 & echo $! > orphan; exit 7",
        ],
    );
    assert_eq!(detached.code, 7, "{detached:?}");
    c.wait("the shell left no child", |c| gone(c, "orphan"));
    assert_eq!(at(&c, job, 3, "echo still"), "still\n");
    let mut shell = c
        .command(
            "purr",
            &[
                "shell",
                "--rank=3",
                &id,
                "sh",
                "-c",
                "echo ready > inside; trap '' TERM; exec sleep 60",
            ],
        )
        .spawn()
        .unwrap();
    c.wait_file("inside", "ready");
    std::fs::write(c.path("exit-3"), "").unwrap();
    c.wait("rank exit stopped its shell", |_| {
        shell.try_wait().unwrap().is_some()
    });
    assert!(!shell.wait().unwrap().success());
    assert_eq!(c.shown(job, "JobState"), "RUNNING");
    let absent = c.run("purr", &["shell", "--rank=3", &id, "touch", "unexpected"]);
    assert_ne!(absent.code, 0);
    assert!(!c.path("unexpected").exists());
    assert_eq!(at(&c, job, 2, "echo sibling"), "sibling\n");
    std::fs::write(c.path("finish"), "").unwrap();
    c.wait_state(job, &["COMPLETED"]);
}

#[test]
fn simultaneous_steps_require_selection_and_job_teardown_reaps_the_leaf() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    let script = r"srun --overlap -n1 sh -c 'echo $$ > first; exec sleep 60' &
until [ -s first ]; do sleep 0.03; done
srun --overlap -n1 sh -c 'echo $$ > second; exec sleep 60' &
wait";
    let job = c.sbatch(&["--mem=150M"], script);
    let id = job.to_string();
    c.wait("both steps started", |c| {
        c.path("second").metadata().is_ok_and(|m| m.len() > 0)
    });
    let refused = c.run("purr", &["shell", "--rank=0", &id, "touch", "forbidden"]);
    assert_ne!(refused.code, 0);
    assert!(refused.err.contains("multiple steps"), "{refused:?}");
    assert!(!c.path("forbidden").exists());
    for (step, file) in [("0", "first"), ("1", "second")] {
        let pid = shell_output(
            &c,
            &id,
            &["--rank=0", "--step", step],
            "echo $PURR_TARGET_PID",
        );
        assert_eq!(pid, c.read(file));
    }
    assert_eq!(
        shell_output(
            &c,
            &id,
            &["--rank=0", "--step=batch"],
            "echo $PURR_TARGET_STEP"
        ),
        "batch\n"
    );
    let mut attached = c
        .command(
            "purr",
            &[
                "shell",
                "--rank=0",
                "--step=1",
                &id,
                "sh",
                "-c",
                "echo $$ > attached; exec sleep 60",
            ],
        )
        .spawn()
        .unwrap();
    c.wait("debug leaf opened", |c| {
        c.path("attached").metadata().is_ok_and(|m| m.len() > 0)
    });
    c.run("scancel", &[&id]).ok();
    c.wait_state(job, &["CANCELLED"]);
    c.wait("the client disconnected", |_| {
        attached.try_wait().unwrap().is_some()
    });
    c.wait("targeted shell process was reaped", |c| gone(c, "attached"));
    assert_ne!(c.run("purr", &["shell", "--rank=0", &id, "true"]).code, 0);
}

#[test]
fn the_original_device_mask_wins_over_the_callers_environment() {
    if !can_run() {
        return;
    }
    let c = Cluster::prepared(
        Plan {
            conf: "GresTypes=gpu\nNodeName=DEFAULT Gres=gpu:2\n".into(),
            ..Plan::default()
        },
        reserve_port(),
    );
    std::fs::write(c.path("gres.conf"), "Name=gpu File=/dev/null,/dev/zero\n").unwrap();
    let meter = c.path("test-meter");
    std::fs::write(
        &meter,
        "#!/bin/sh\n[ \"$1\" = --describe ] && exit 0\nwhile :; do echo end; sleep 0.5; done\n",
    )
    .unwrap();
    std::fs::set_permissions(&meter, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        c.path("purr.conf"),
        format!("GpuMeter={}\n", meter.display()),
    )
    .unwrap();
    let c = c.started();
    let job = c.sbatch(
        &["--gres=gpu:2", "-n2", "--mem=128M", "-o", "out"],
        r#"srun -n2 --gres=gpu:2 --gpu-bind=map_gpu:0,1 sh -c '
echo "$CUDA_VISIBLE_DEVICES|$ROCR_VISIBLE_DEVICES|$SLURM_STEP_GPUS" > "mask-$SLURM_PROCID"
until [ -e finish ]; do sleep 0.05; done'"#,
    );
    c.wait_file("mask-1", "|");
    assert_ne!(c.read("mask-0"), c.read("mask-1"));
    let mut cmd = c.command(
        "purr",
        &[
            "shell",
            "--rank=1",
            &job.to_string(),
            "sh",
            "-c",
            r#"echo "$CUDA_VISIBLE_DEVICES|$ROCR_VISIBLE_DEVICES|$SLURM_STEP_GPUS""#,
        ],
    );
    cmd.env("CUDA_VISIBLE_DEVICES", "99")
        .env("ROCR_VISIBLE_DEVICES", "other");
    assert_eq!(c.finish(cmd, "").ok(), c.read("mask-1"));
    std::fs::write(c.path("finish"), "").unwrap();
    c.wait_state(job, &["COMPLETED"]);
}
