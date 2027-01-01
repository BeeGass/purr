//! Agent mode against real daemons: scopes, runs in one call, keys, races, budgets and the end
//! of a lease.

use std::process::{Child, Command};
use std::time::Duration;

use crate::harness::{Cluster, Plan, Said, can_run};

/// A command of a program in a scope, or in none for an empty name.
fn program(c: &Cluster, scope: &str, name: &str, args: &[&str]) -> Command {
    let mut command = c.command(name, args);
    command.env("PURR_AGENT", "1");
    if !scope.is_empty() {
        command.env("PURR_SCOPE", scope);
    }
    command
}

/// `purr agent ...` from a scope.
fn agent(c: &Cluster, scope: &str, args: &[&str]) -> Said {
    let args: Vec<&str> = std::iter::once("agent")
        .chain(args.iter().copied())
        .collect();
    c.finish(program(c, scope, "purr", &args), "")
}

/// The value of a member of a line of JSON that is a number, a word or a simple string.
#[track_caller]
fn member(line: &str, name: &str) -> String {
    let start = format!("\"{name}\":");
    let Some((_, rest)) = line.split_once(&start) else {
        panic!("no {name} in {line}");
    };
    let value = rest.split([',', '}']).next().unwrap_or_default();
    value.trim_matches('"').to_owned()
}

/// A process that is there until it is dropped.
struct Holder(Child);

impl Drop for Holder {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn branch_evidence_survives_restart_without_enabling_phase_tracing() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    for path in ["study", "study/run"] {
        agent(&c, "", &["start", path, "--json"]).ok();
    }
    let id = c.sbatch(
        &[
            "--scope=study/run",
            "--label=commit=0123456789abcdef0123456789abcdef01234567",
        ],
        r#"test -z "${TRACEPARENT:-}" && echo "never export this as a trace attribute" >/dev/null"#,
    );
    assert_eq!(c.wait_state(id, &["COMPLETED", "FAILED"]), "COMPLETED");
    let read = || {
        c.run("sacct", &["-j", &id.to_string(), "--json", "-X"])
            .ok()
    };
    let verify = |stamp: &str| {
        for field in [
            "program_sha256",
            "script_sha256",
            "parent_scope_sha256",
            "branch_sha256",
            "git_commit",
        ] {
            assert!(stamp.contains(field), "missing {field}: {stamp}");
        }
        assert!(!stamp.contains("node.setup"));
    };
    verify(&read());
    c.controller.as_ref().unwrap().restart();
    c.wait("branch record available", |c| {
        c.run("squeue", &["-h"]).code == 0
    });
    verify(&read());
}

#[test]
fn outcome_races_wait_for_success_and_the_final_metrics_across_a_restart() {
    if !can_run() {
        return;
    }
    let c = Cluster::new(Plan {
        nodes: vec![4, 4],
        ..Plan::default()
    });
    agent(
        &c,
        "",
        &[
            "start",
            "race",
            "--win-if",
            "score.ge.10",
            "--win-if=stage.eq.done",
            "--json",
        ],
    )
    .ok();
    let shown = || agent(&c, "", &["show", "race"]).ok();
    let rule = r#""win_if":"score.ge.10:stage.eq.done""#;
    assert!(shown().contains(rule));
    let submit = |script| c.sbatch(&["--scope=race"], script);
    let slow = submit("sleep 60");
    c.wait_state(slow, &["RUNNING"]);
    let wait = c.sbatch(&["--scope=race", "--hold"], "exit 1");
    for (script, state) in [
        ("true", "COMPLETED"),
        (r#"echo score=100 > "$PURR_OUTCOME""#, "COMPLETED"),
        ("purr outcome score=NaN stage=done", "COMPLETED"),
        ("purr outcome score=100 stage=done; exit 7", "FAILED"),
        (
            r#"purr outcome score=100 stage=done && echo score=1 > "$PURR_OUTCOME""#,
            "COMPLETED",
        ),
    ] {
        c.wait_state(submit(script), &[state]);
        assert!(!shown().contains(r#""ended""#), "{script}");
        assert_eq!(c.shown(slow, "JobState"), "RUNNING");
    }
    let script = "purr outcome score=10 stage=done || exit 7
echo yes > ready
while [ ! -e go ]; do sleep 0.1; done";
    let winner = submit(script);
    c.wait_file("ready", "yes");
    assert_eq!(c.shown(slow, "JobState"), "RUNNING");
    assert_eq!(c.shown(wait, "JobState"), "PENDING");
    c.controller.as_ref().unwrap().restart();
    c.wait("the controller recovered", |c| {
        c.run("squeue", &["-h"]).code == 0
    });
    let active = shown();
    assert!(
        active.contains(rule) && !active.contains(r#""ended""#),
        "{active}"
    );
    assert_eq!(c.shown(slow, "JobState"), "RUNNING");
    std::fs::write(c.path("go"), "").unwrap();
    c.wait_state(winner, &["COMPLETED"]);
    c.wait_state(wait, &["CANCELLED"]);
    c.wait_state(slow, &["CANCELLED"]);
    let won = shown();
    assert_eq!(member(&won, "job"), winner.to_string());
    assert_eq!(member(&won, "why"), "WON");
    c.controller.as_ref().unwrap().restart();
    c.wait("the winner recovered", |c| {
        c.run("squeue", &["-h"]).code == 0
    });
    assert_eq!(member(&shown(), "job"), winner.to_string());
}

#[test]
fn outcome_races_refuse_malformed_or_preloaded_results() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    for invalid in ["score.lt.NaN", "loss<1", "a.eq.ok:", "score.ge.fast"] {
        let reply = agent(&c, "", &["start", "race", "--json", "--win-if", invalid]);
        assert_ne!(reply.code, 0, "{reply:?}");
        assert_eq!(member(&reply.out, "code"), "INVALID");
    }
    agent(
        &c,
        "",
        &["start", "race", "--win-if", "score.ge.10", "--json"],
    )
    .ok();
    let refused = agent(
        &c,
        "race",
        &["run", "--label=outcome.score=99", "--", "true"],
    );
    assert_ne!(refused.code, 0, "{refused:?}");
    assert_eq!(member(&refused.out, "code"), "INVALID");
    assert_eq!(c.run("sacct", &["-X", "-n", "-o", "JobID"]).ok(), "");
}

#[test]
fn programs_run_jobs_in_scopes() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    let started = c.run("purr", &["agent", "start", "s", "--jobs", "10"]).ok();
    assert_eq!(started, "export PURR_SCOPE=s\nexport PURR_AGENT=1\n");

    // One call. What runs in the job is in the scope and reads what Slurm prints.
    let script = "echo $PURR_SCOPE ${PURR_AGENT-plain}; exit 3";
    let said = agent(&c, "s", &["run", "--", "sh", "-c", script]);
    assert_eq!((said.code, said.err.as_str()), (3, ""), "{}", said.out);
    assert_eq!(member(&said.out, "state"), "FAILED");
    assert_eq!(member(&said.out, "scope"), "s");
    assert!(said.out.contains(r#""tail":"s plain\n""#), "{}", said.out);
    assert!(said.out.contains("/.purr/slurm-1.out"), "{}", said.out);
    assert_eq!(c.read(".purr/slurm-1.out"), "s plain\n");

    // The same key, the same job: two who ask at once wait for one run.
    let once = [
        "run",
        "--key",
        "once",
        "--",
        "sh",
        "-c",
        "sleep 1; echo ran >>ran",
    ];
    let both = std::thread::scope(|threads| {
        let other = threads.spawn(|| agent(&c, "s", &once));
        [agent(&c, "s", &once), other.join().unwrap()]
    });
    let [first, second] = both.map(|said| member(&said.ok(), "job"));
    assert_eq!(first, second);
    assert_eq!(c.read("ran"), "ran\n");

    // The first of a race to succeed cancels the others.
    agent(&c, "s", &["start", "race", "--first-wins", "--json"]).ok();
    let racer = |script| {
        agent(
            &c,
            "s",
            &["run", "--scope", "race", "--", "sh", "-c", script],
        )
    };
    let (slow, fast) = std::thread::scope(|threads| {
        let slow = threads.spawn(|| racer("sleep 30"));
        let fast = racer("sleep 0.5");
        (slow.join().unwrap(), fast)
    });
    assert_eq!(fast.code, 0, "{}", fast.out);
    // Its job was cancelled with the scope, and it says so.
    let ended = r#""error":{"code":"SCOPE_ENDED""#;
    assert!(slow.out.contains(ended), "{}", slow.out);
    assert_ne!(slow.code, 0);

    // A program sees its own jobs, those of the scopes inside included.
    let listed = c
        .finish(program(&c, "s", "squeue", &["-t", "all"]), "")
        .ok();
    assert!(listed.lines().count() >= 4, "{listed}");
    let own = |line: &str| line.contains(r#""scope":"s""#) || line.contains(r#""scope":"s/race""#);
    assert!(listed.lines().all(own), "{listed}");
    assert_eq!(agent(&c, "s", &["stop"]).ok(), "{\"ok\":true}\n");
    let after = agent(&c, "s", &["run", "--", "true"]);
    assert_eq!(member(&after.out, "code"), "SCOPE_ENDED", "{}", after.out);

    // What does not fit into the budget is refused, with what would fit.
    agent(&c, "", &["start", "poor", "--cpu-hours", "0.1", "--json"]).ok();
    let timed = |time: &str| {
        let args = ["run", "--scope", "poor", "--time", time, "--", "true"];
        agent(&c, "", &args)
    };
    let refused = timed("10");
    assert_eq!(
        member(&refused.out, "code"),
        "BUDGET_EXHAUSTED",
        "{}",
        refused.out
    );
    assert_eq!(refused.code, 1);
    timed(&member(&refused.out, "--time")).ok();

    // Through a gate, whoever has nothing but its directory is in the scope.
    let door = c.path("door");
    std::fs::create_dir(&door).unwrap();
    let args = ["agent", "gate", door.to_str().unwrap()];
    let mut gate = program(&c, "poor", "purr", &args);
    let gate = Holder(gate.spawn().unwrap());
    c.wait("the gate listens", |_| door.join("ctl.sock").exists());
    let mut inside = c.command("squeue", &["-h", "-t", "all", "-o", "%j"]);
    inside.env("PURR_RUN_DIR", &door);
    assert_eq!(
        c.finish(inside, "").ok(),
        "true\n",
        "only the job of the scope"
    );
    drop(gate);

    // A scope lasts as long as the process that holds it, and then as long as its lease.
    let holder = Holder(Command::new("sleep").arg("600").spawn().unwrap());
    let pid = holder.0.id().to_string();
    agent(&c, "", &["start", "held", "--lease", "2s", "--while", &pid]).ok();
    let command = format!("purr\0agent\0keep\0held\0{pid}\0");
    let keeper = || {
        std::fs::read_dir("/proc").unwrap().flatten().any(|entry| {
            std::fs::read(entry.path().join("cmdline")).is_ok_and(|line| line == command.as_bytes())
        })
    };
    c.wait("this holder's keeper starts", |_| keeper());
    let job = c.sbatch(&["--scope=held"], "sleep 60");
    std::thread::sleep(Duration::from_secs(4));
    let shown = || agent(&c, "", &["show", "held"]).ok();
    assert!(!shown().contains(r#""ended""#), "{}", shown());
    drop(holder);
    c.wait("the lease has run out", |_| {
        shown().contains(r#""why":"LEASE_EXPIRED""#)
    });
    c.wait_state(job, &["CANCELLED"]);
    c.wait("the holder of the scope is gone", |_| !keeper());
}
