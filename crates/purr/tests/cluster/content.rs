//! Sharing pure jobs in a real cluster. The input tree and every output are private
//! to this fixture.

use std::fs;

use crate::harness::{Cluster, Said, can_run};

fn cluster() -> Cluster {
    let c = Cluster::single();
    fs::create_dir(c.path("src")).unwrap();
    fs::write(c.path("src/value"), "hello\n").unwrap();
    c
}

fn check(c: &Cluster, scope: &str, context: &str, script: &str) -> Said {
    let args = [
        "agent",
        "run",
        "--cache=dir:src",
        "--cache-context",
        context,
        "--",
        "sh",
        "-c",
        script,
    ];
    let mut command = c.command("purr", &args);
    if !scope.is_empty() {
        command.env("PURR_SCOPE", scope);
    }
    c.finish(command, "")
}

fn member<'a>(text: &'a str, name: &str) -> &'a str {
    let mark = format!("\"{name}\":");
    text.split_once(&mark)
        .unwrap_or_else(|| panic!("no {mark} in {text}"))
        .1
        .split([',', '}'])
        .next()
        .unwrap()
        .trim_matches('"')
}

#[test]
fn a_content_job_is_shared_once_and_survives_a_controller_restart() {
    if !can_run() {
        return;
    }
    let c = cluster();
    let script =
        r#"sleep 0.5; cat value; echo written > private-build-output; echo n=7 > "$PURR_OUTCOME""#;
    let run = || check(&c, "", "tools-v1", script).ok();
    let (a, b) = std::thread::scope(|scope| {
        let a = scope.spawn(run);
        let b = run();
        (a.join().unwrap(), b)
    });
    assert_eq!(member(&a, "job"), member(&b, "job"));
    assert_ne!(member(&a, "shared"), member(&b, "shared"));
    assert!(a.contains(r#""tail":"hello\n""#), "{a}");
    let key = member(&a, "content_key");
    assert_eq!(key.len(), 64);
    assert!(!c.path("src/private-build-output").exists());
    assert!(!c.path("private-build-output").exists());
    c.controller.as_ref().unwrap().restart();
    c.wait("the controller recovered", |c| {
        c.run("squeue", &["-h"]).code == 0
    });
    let again = run();
    assert_eq!(member(&again, "shared"), "true");
    assert_eq!(member(&again, "content_key"), key);
    assert_eq!(member(&again, "job"), member(&a, "job"));
    assert!(again.contains(r#""outcome":{"n":"7"}"#), "{again}");
    let changed = check(&c, "", "tools-v2", script).ok();
    assert_ne!(member(&changed, "content_key"), key);
    fs::write(c.path("src/value"), "changed\n").unwrap();
    let changed = run();
    assert_ne!(member(&changed, "content_key"), key);
    assert!(changed.contains(r#""tail":"changed\n""#));
}

#[test]
fn failures_retry_and_scope_boundaries_do_not_share() {
    if !can_run() {
        return;
    }
    let c = cluster();
    for name in ["a", "b"] {
        c.run("purr", &["agent", "start", name]).ok();
    }
    let a = check(&c, "a", "compiler", "cat value").ok();
    let b = check(&c, "b", "compiler", "cat value").ok();
    assert_ne!(member(&a, "job"), member(&b, "job"));
    let bad = || check(&c, "a", "compiler", "exit 7");
    let (a, b) = (bad(), bad());
    assert_eq!((a.code, b.code), (7, 7));
    assert_ne!(member(&a.out, "job"), member(&b.out, "job"));
    assert_eq!(member(&b.out, "shared"), "false");
}

#[test]
fn a_changed_input_between_submission_and_launch_never_runs_the_command() {
    if !can_run() {
        return;
    }
    let c = cluster();
    let blocker = c.sbatch(&["--exclusive"], "sleep 60");
    c.wait_state(blocker, &["RUNNING"]);
    let said = std::thread::scope(|threads| {
        let next = threads.spawn(|| check(&c, "", "test", "echo should-not-run"));
        c.wait("the content job waits for its node", |c| {
            c.run("squeue", &["-h", "-t", "PENDING", "-o", "%i"])
                .out
                .lines()
                .count()
                == 1
        });
        fs::write(c.path("src/value"), "new input").unwrap();
        c.run("scancel", &[&blocker.to_string()]).ok();
        next.join().unwrap()
    });
    assert_ne!(said.code, 0, "{said:?}");
    assert!(
        said.out.contains("inputs changed while waiting"),
        "{said:?}"
    );
    assert!(!said.out.contains(r#""tail":"should-not-run"#));
}

#[test]
fn invalid_inputs_do_not_submit_jobs() {
    if !can_run() {
        return;
    }
    let c = cluster();
    for flags in [
        vec!["--cache=dir:missing", "--cache-context=tool"],
        vec!["--cache=git", "--cache-context=tool"],
        vec!["--cache=dir:src"],
        vec!["--cache=dir:src", "--cache-context=tool", "--key=direct"],
        vec!["--cache=dir:src", "--cache-context=tool", "-o", "elsewhere"],
        vec!["--cache=dir:src", "--cache-context=tool", "--export=NONE"],
        vec![
            "--cache=dir:src",
            "--cache-context=tool",
            "--dependency=afterok:5",
        ],
    ] {
        let args = [&["agent", "run"][..], &flags, &["--", "true"]].concat();
        let said = c.run("purr", &args);
        assert_ne!(said.code, 0, "{said:?}");
        assert!(said.out.contains("\"error\""), "{said:?}");
    }
    assert_eq!(c.run("sacct", &["-X", "-n", "-o", "JobID"]).ok(), "");
}
