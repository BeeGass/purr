//! One machine that is the whole cluster.

use std::os::unix::process::ExitStatusExt;
use std::time::{Duration, Instant};

use crate::harness::{Cluster, Plan, can_run, reserve_port};

#[test]
fn live_process_listing_and_notices_follow_the_running_attempt() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    let id = c
        .sbatch(
            &["-e", "errors", "-o", "out"],
            r#"
echo "$$" > batch
sleep 90 &
echo "$!" > child
wait"#,
        )
        .to_string();
    c.wait("the script and child", |c| {
        c.read("child").trim().parse::<u32>().is_ok()
    });
    let leader = c.read("batch");
    let child = c.read("child");
    let selection = format!("{id}.batch");
    for args in [
        vec!["listpids"],
        vec!["listpids", &selection],
        vec!["listpids", "*", "n0"],
    ] {
        let rows = c.run("scontrol", &args).ok();
        assert!(
            rows.starts_with("PID JOBID STEPID LOCALID GLOBALID"),
            "{rows}"
        );
        for pid in [leader.trim(), child.trim()] {
            assert!(
                rows.lines().any(|s| s == format!("{pid} {id} batch 0 0")),
                "{rows}"
            );
        }
    }
    let json = c.run("scontrol", &["--json", "listpids", &id]).ok();
    assert!(
        json.contains(child.trim()) && json.contains("global_id"),
        "{json}"
    );
    let result = c.run("scontrol", &["pidinfo", child.trim()]).ok();
    assert!(result.contains(&format!("JobId={id} EndTime=")));
    assert_ne!(c.run("scontrol", &["notify", &id, "bad\nline"]).code, 0);
    c.run("scontrol", &["notify", &id, "finish", "this", "pass"])
        .ok();
    c.wait_file("errors", "finish this pass");
    assert!(!c.read("out").contains("finish this pass"));
    c.run("scancel", &[&id]).ok();
    c.wait_state(id.parse().unwrap(), &["CANCELLED"]);
    for args in [
        vec!["notify", &id, "late"],
        vec!["pidinfo", child.trim()],
        vec!["listpids", &id],
    ] {
        assert_ne!(c.run("scontrol", &args).code, 0, "{args:?}");
    }
}

#[test]
fn the_first_command_finds_everything_ready() {
    if !can_run() {
        return;
    }
    // Typed right after the daemon was started, which knows of no node before.
    let c = Cluster::prepared(Plan::default(), reserve_port()).launched();
    let said = c.run("srun", &["echo", "ready"]);
    let said = (said.code, said.out.as_str(), said.err.as_str());
    assert_eq!(said, (0, "ready\n", ""));
}

#[test]
fn a_job_says_which_nodes_it_misses() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    let set = |state: &str| {
        let state = format!("State={state}");
        let set = ["update", "NodeName=n0", &state, "Reason=broken fan"];
        c.run("scontrol", &set).ok();
    };
    set("DRAIN");
    let id = c.sbatch(&["-o", "out"], "echo ran");
    let why = "ReqNodeNotAvail, UnavailableNodes:n0";
    let listed = c.run("squeue", &["-h", "-o", "%i %r %R"]).ok();
    assert_eq!(listed, format!("{id} {why} ({why})\n"));
    assert_eq!(c.shown(id, "Reason"), why.replace(' ', "_"));
    let told = c.run("purr", &["why", &id.to_string()]).ok();
    let line = "It cannot start: nodes that it needs are out of service: n0 (drained: broken fan).";
    assert!(told.contains(line), "{told}");

    let away = "Required node not available (down, drained or reserved)\n";
    let now = c.run("srun", &["--immediate", "true"]);
    let refused = format!("srun: error: Unable to allocate resources: {away}");
    assert_eq!((now.code, now.err), (1, refused));

    let waits = c.command("srun", &["echo", "late"]).spawn().unwrap();
    c.wait("srun is queued", |c| {
        c.run("squeue", &["-h"]).ok().lines().count() == 2
    });
    set("RESUME");
    let said = waits.wait_with_output().unwrap();
    assert_eq!(String::from_utf8_lossy(&said.stdout), "late\n");
    let job = id + 2;
    let expected = format!(
        "srun: {away}srun: job {job} queued and waiting for resources\n\
         srun: job {job} has been allocated resources\n"
    );
    assert_eq!(String::from_utf8_lossy(&said.stderr), expected);
    c.wait_state(id, &["COMPLETED"]);
    assert_eq!(c.read("out"), "ran\n");
}

#[test]
fn a_batch_job_runs_and_is_accounted_for() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    let script =
        "echo out $1; echo err >&2; echo $SLURM_JOB_ID $SLURM_CPUS_ON_NODE $SLURM_JOB_NAME";
    let good = c.sbatch(
        &["-J", "first", "-c2", "-o", "out-%j", "-e", "err-%j"],
        script,
    );
    assert_eq!(c.wait_state(good, &["COMPLETED", "FAILED"]), "COMPLETED");
    let out = c.read(&format!("out-{good}"));
    assert_eq!(out, format!("out\n{good} 2 first\n"));
    assert_eq!(c.read(&format!("err-{good}")), "err\n");
    assert_eq!(c.sacct(good, "ExitCode"), "0:0");
    assert_eq!(c.sacct(good, "JobName,AllocCPUS,NodeList"), "first|2|n0");

    let bad = c.sbatch(&["-o", "out-%j"], "exit 7");
    assert_eq!(c.wait_state(bad, &["COMPLETED", "FAILED"]), "FAILED");
    assert_eq!(c.sacct(bad, "ExitCode"), "7:0");
    let shot = c.sbatch(&["-o", "out-%j"], "kill -SEGV $$");
    c.wait_state(shot, &["FAILED"]);
    assert_eq!(c.sacct(shot, "ExitCode"), "0:11");

    let told = c.run("purr", &["events", "-j", &shot.to_string()]).ok();
    let event = |line: &str| {
        let (_, rest) = line.split_once("\"event\":\"").unwrap();
        rest.split('"').next().unwrap().to_owned()
    };
    let events: Vec<String> = told.lines().map(event).collect();
    assert_eq!(events, ["submitted", "started", "finished"], "{told}");
    assert!(told.ends_with("\"exit_code\":0,\"signal\":11}\n"), "{told}");

    let missing = c.run("sbatch", &["--mem=1T", "--wrap=true"]);
    assert_eq!(missing.code, 1);
    assert!(
        missing
            .err
            .contains("Memory specification can not be satisfied"),
        "{missing:?}"
    );
}

#[test]
fn srun_is_like_running_the_command_itself() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    let said = c.run_with(
        "srun",
        &["sh", "-c", "cat; echo no >&2; exit 3"],
        "one\ntwo\n",
    );
    assert_eq!((said.code, said.out.as_str()), (3, "one\ntwo\n"));
    assert!(said.err.contains("no\n"), "{said:?}");
    assert_eq!(c.run("srun", &["true"]).code, 0);

    let mut tasks: Vec<String> = c
        .run(
            "srun",
            &[
                "-n4",
                "-l",
                "sh",
                "-c",
                "echo $SLURM_PROCID of $SLURM_NTASKS",
            ],
        )
        .ok()
        .lines()
        .map(str::to_owned)
        .collect();
    tasks.sort();
    assert_eq!(tasks, ["0: 0 of 4", "1: 1 of 4", "2: 2 of 4", "3: 3 of 4"]);
    // More than any pipe holds goes through unharmed.
    let much = c.run(
        "srun",
        &["-n2", "sh", "-c", "head -c 3000000 /dev/zero | tr '\\0' x"],
    );
    assert_eq!(much.ok().len(), 6_000_000);
    let nothing = c.run("srun", &["/no/such/program"]);
    assert_ne!(nothing.code, 0);
}

#[test]
fn what_a_job_exceeds_ends_it() {
    if !can_run() {
        return;
    }
    let c = Cluster::new(Plan {
        conf: "KillWait=1\n".into(),
        ..Plan::default()
    });
    let eats = "head -c 400000000 /dev/zero | tail | wc -c";
    let big = c.sbatch(&["--mem=100M", "-o", "big"], eats);
    let long = c.sbatch(
        &["-o", "long"],
        "sleep 300 & echo $! > child; wait; echo end",
    );
    let child = c.process("child");
    c.limit(long, 1);
    assert_eq!(
        c.wait_state(big, &["OUT_OF_MEMORY", "FAILED", "COMPLETED"]),
        "OUT_OF_MEMORY"
    );
    assert_eq!(
        c.wait_state(long, &["TIMEOUT", "FAILED", "COMPLETED"]),
        "TIMEOUT"
    );
    assert!(!c.read("long").contains("end"));
    assert!(!child.running());
    let elapsed: u32 = c.sacct(long, "ElapsedRaw").parse().unwrap();
    assert!(elapsed <= 3, "{elapsed} s");
}

#[test]
fn cancelling_leaves_nothing_behind() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    let stubborn = "trap '' TERM; setsid sh -c 'echo $$ > orphan; exec sleep 300' & sleep 300 & echo $! > child; wait";
    let running = c.sbatch(&["-c4", "-o", "stubborn"], stubborn);
    let waiting = c.sbatch(&["-c4"], "true");
    let orphan = c.process("orphan");
    let child = c.process("child");
    assert_eq!(c.shown(waiting, "Reason"), "Resources");
    c.run("scancel", &[&waiting.to_string()]).ok();
    assert!(c.sacct(waiting, "State").starts_with("CANCELLED"));
    c.run("scancel", &[&running.to_string()]).ok();
    c.wait("the node is free", |c| {
        c.run("sinfo", &["-h", "-o", "%C"]).line() == "0/4/0/4"
    });
    assert!(!orphan.running() && !child.running());
    assert!(c.sacct(running, "State").starts_with("CANCELLED"));

    // An interactive job goes with its client, however that ends.
    let mut client = c
        .command(
            "srun",
            &["sh", "-c", "echo $$ > interactive; exec sleep 300"],
        )
        .spawn()
        .unwrap();
    let interactive = c.process("interactive");
    client.kill().unwrap();
    assert_eq!(client.wait().unwrap().signal(), Some(9));
    c.wait("its job is gone", |c| {
        !interactive.running() && c.run("squeue", &["-h"]).ok().is_empty()
    });
}

#[test]
fn a_job_starts_the_moment_it_can() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    // The first job blocks the second. The third fits beside both and needs no timer.
    c.sbatch(&["-c2", "-t", "10"], "sleep 60");
    c.sbatch(&["-c4", "-t", "10"], "true");
    let started = Instant::now();
    let said = c.run("srun", &["-c2", "-t", "5", "echo", "hello"]);
    assert_eq!(said.ok(), "hello\n");
    let took = started.elapsed();
    assert!(took < Duration::from_secs(5), "took {took:?}");
}

#[test]
fn arrays_and_dependencies() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    let script = "echo $SLURM_ARRAY_TASK_ID; [ $SLURM_ARRAY_TASK_ID != 3 ]";
    let array = c.sbatch(&["-a", "1-5%2", "-o", "part-%a"], script);
    let after = |kind: &str| format!("--dependency={kind}:{array}");
    let any = c.sbatch(&[&after("afterany"), "-o", "any"], "cat part-*");
    let never = c.sbatch(&[&after("afterok")], "true");
    let one = format!("--dependency=afterok:{array}_2");
    let second = c.sbatch(&[&one], "true");
    c.wait_state(any, &["COMPLETED"]);
    c.wait_state(second, &["COMPLETED"]);
    assert_eq!(c.read("any"), "1\n2\n3\n4\n5\n");
    assert_eq!(c.shown(never, "Reason"), "DependencyNeverSatisfied");
    let args = [
        "-X",
        "-n",
        "-P",
        "-j",
        &array.to_string(),
        "-o",
        "JobID,State",
    ];
    let states = c.run("sacct", &args).ok();
    let failed: Vec<&str> = states.lines().filter(|l| l.ends_with("FAILED")).collect();
    assert_eq!(failed, [format!("{array}_3|FAILED")]);
}

#[test]
fn steps_share_an_allocation() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    let script = "srun -n1 -c2 --exact sleep 1 & srun -n1 -c2 --exact sleep 1 & wait\n\
                  srun -n4 sh -c 'echo $SLURM_JOB_ID.$SLURM_STEP_ID.$SLURM_PROCID' | sort";
    let job = c.sbatch(&["-n4", "-o", "steps"], script);
    assert_eq!(c.wait_state(job, &["COMPLETED", "FAILED"]), "COMPLETED");
    let want: Vec<String> = (0..4).map(|p| format!("{job}.2.{p}")).collect();
    assert_eq!(c.read("steps").lines().collect::<Vec<_>>(), want);
    let steps = c
        .run(
            "sacct",
            &["-n", "-P", "-j", &job.to_string(), "-o", "JobID"],
        )
        .ok();
    for step in ["", ".batch", ".0", ".1", ".2"] {
        assert!(
            steps.lines().any(|l| l == format!("{job}{step}")),
            "{steps}"
        );
    }

    let args = [
        "-n2",
        "sh",
        "-c",
        "srun hostname | wc -l; echo $SLURM_NTASKS",
    ];
    let said = c.run("salloc", &args);
    assert_eq!((said.code, said.out.as_str()), (0, "2\n2\n"), "{said:?}");
}

#[test]
fn nothing_is_lost_when_the_daemon_is_killed() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    let quick = c.sbatch(&["-o", "quick"], "sleep 2; echo done; exit 5");
    let args = ["sh", "-c", "sleep 2; echo survived; exit 6"];
    let client = c.command("srun", &args).spawn().unwrap();
    c.wait("both run", |c| {
        c.run("squeue", &["-h", "-t", "R"]).ok().lines().count() == 2
    });
    // Submitted a moment before the crash, and never lost.
    let last = c.sbatch(&["-c4", "-o", "last"], "echo last");
    c.controller.as_ref().unwrap().crash();
    let said = client.wait_with_output().unwrap();
    assert_eq!(String::from_utf8_lossy(&said.stdout), "survived\n");
    assert_eq!(said.status.code(), Some(6), "{said:?}");
    c.wait("the daemon is back", |c| c.run("sinfo", &["-h"]).code == 0);
    c.wait_state(quick, &["FAILED"]);
    assert_eq!(c.sacct(quick, "ExitCode"), "5:0");
    assert_eq!(c.read("quick"), "done\n");
    c.wait_state(last, &["COMPLETED"]);
    let next = c.sbatch(&[], "true");
    assert!(next > last, "job ids are never used twice");
}

#[test]
fn one_can_look_at_a_running_job_from_inside() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    let job = c.sbatch(&["-c4", "-o", "inside"], "echo ready; sleep 30");
    c.wait_file("inside", "ready");
    let id = format!("--jobid={job}");
    let said = c.run(
        "srun",
        &[&id, "--overlap", "sh", "-c", "echo $SLURM_JOB_ID"],
    );
    assert_eq!(said.ok(), format!("{job}\n"));
    let id = job.to_string();
    let script = "echo $SLURM_JOB_ID $SLURM_NTASKS";
    let said = c.run("purr", &["shell", &id, "sh", "-c", script]);
    assert_eq!(said.ok(), format!("{job} 1\n"));
    c.run("scancel", &[&job.to_string()]).ok();
    // An accidental cancellation can be taken back.
    let waiting = c.sbatch(&["-H", "-o", "again"], "echo again");
    c.run("scancel", &[&waiting.to_string()]).ok();
    c.run("scontrol", &["requeue", &waiting.to_string()]).ok();
    assert_eq!(c.shown(waiting, "Reason"), "JobHeldUser");
    c.run("scontrol", &["release", &waiting.to_string()]).ok();
    c.wait_state(waiting, &["COMPLETED"]);
    assert_eq!(c.read("again"), "again\n");
}

#[test]
fn a_hundred_array_elements_and_their_followers_survive_a_controller_restart() {
    if !can_run() {
        return;
    }
    let c = Cluster::new(Plan {
        // Twelve slots exceed the array throttle. Each node must still
        // fit the physical CPU count reported by a four-CPU runner.
        nodes: vec![4; 3],
        ..Plan::default()
    });
    let array = c.sbatch(&[], r#"#SBATCH --array=1-100%10
#SBATCH --job-name=analysis
#SBATCH --output=task-%a
#SBATCH --ntasks=1
set -eu
test "$SLURM_ARRAY_TASK_COUNT" = 100
test "$SLURM_NODELIST" = "$SLURM_JOB_NODELIST"
mkdir "started-$SLURM_ARRAY_TASK_ID"
printf '%s %s %s %s %s\n' "$SLURM_JOB_ID" "$SLURM_ARRAY_JOB_ID" "$SLURM_ARRAY_TASK_ID" "$SLURM_NTASKS" "$SLURM_NODELIST"
while ! test -e proceed; do sleep .05; done
touch "ended-$SLURM_ARRAY_TASK_ID""#);
    let count = |prefix: &str| {
        std::fs::read_dir(c.path(""))
            .unwrap()
            .flatten()
            .filter(|f| f.file_name().to_string_lossy().starts_with(prefix))
            .count()
    };
    c.wait("ten tasks reached the array throttle", |_| {
        count("started-") >= 10
    });
    let unique = c.sbatch(
        &["--job-name=analysis", "--dependency=singleton"],
        "test \"$(ls ended-* | wc -l)\" = 100 && touch unique",
    );
    let follow = c.sbatch(&["-N1", "-w", "n0", "-n2", &format!("--dependency=afterok:{array}"), "-o", "ranks"],
        r#"srun -n2 sh -c 'echo "$SLURM_JOB_ID $SLURM_PROCID $SLURM_LOCALID $SLURM_NTASKS $SLURM_NODELIST"'"#);
    let any = c.sbatch(
        &[&format!("--dependency=afterany:{unique}:{follow}")],
        "touch both",
    );
    c.controller.as_ref().unwrap().restart();
    c.wait("the original array returns", |c| {
        c.run("squeue", &["-h", "-j", &array.to_string()])
            .out
            .contains(&array.to_string())
    });
    // Prove a slot is free after recovery while the array stays capped.
    let probe = c.sbatch(&["-J", "probe", "-n1"], "true");
    c.wait_state(probe, &["COMPLETED"]);
    assert_eq!(count("started-"), 10);
    for id in [unique, follow, any] {
        assert_eq!(c.shown(id, "JobState"), "PENDING");
    }
    std::fs::write(c.path("proceed"), "").unwrap();
    c.wait_state(any, &["COMPLETED"]);
    assert_eq!(count("ended-"), 100);
    assert!(c.path("unique").exists() && c.path("both").exists());
    let accounting = c
        .run(
            "sacct",
            &[
                "-X",
                "-n",
                "-P",
                "-j",
                &array.to_string(),
                "-o",
                "JobID,State,NodeList",
            ],
        )
        .ok();
    let rows: std::collections::BTreeSet<_> = accounting.lines().collect();
    assert_eq!(rows.len(), 100);
    let mut job_ids = std::collections::BTreeSet::new();
    for task in 1..=100 {
        let output = c.read(&format!("task-{task}"));
        let (job, rest) = output.trim().split_once(' ').unwrap();
        assert!(job_ids.insert(job.parse::<u32>().unwrap()));
        let (vars, node) = rest.rsplit_once(' ').unwrap();
        assert_eq!(vars, format!("{array} {task} 1"));
        assert!(matches!(node, "n0" | "n1" | "n2"));
        assert!(rows.contains(format!("{array}_{task}|COMPLETED|{node}").as_str()));
    }
    let ranks = c.read("ranks");
    let mut lines: Vec<_> = ranks.lines().collect();
    lines.sort_unstable();
    assert_eq!(
        lines,
        [format!("{follow} 0 0 2 n0"), format!("{follow} 1 1 2 n0")]
    );
}
