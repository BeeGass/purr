//! Tests of when the health check runs, what it is told and how it is ended.

use std::io::Write as _;

use purr_core::time::Span;

use super::*;

fn settings(program: &str, secs: i64) -> NodeParams {
    NodeParams {
        health_check: Some(program.to_owned()),
        health_every: Span::from_secs(secs),
        ..NodeParams::default()
    }
}

/// Waits for the program to end and takes its end.
fn finish(health: &mut Health, poller: &Poller) {
    let mut ready = Vec::new();
    poller
        .wait(Some(Duration::from_secs(10)), &mut ready)
        .unwrap();
    assert!(ready.iter().any(|r| r.token == health.token), "{ready:?}");
    health.ended(poller);
    assert!(health.running.is_none());
}

/// Writes a script to run. A child writes it: a descriptor open for writing, which a fork
/// of another test would copy, keeps the file from being run.
fn script(path: &Path, body: &str) {
    let mut shell = std::process::Command::new("/bin/sh")
        .args(["-c", "cat >\"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = shell.stdin.take().unwrap();
    input.write_all(body.as_bytes()).unwrap();
    drop(input);
    assert!(shell.wait().unwrap().success());
}

fn alive(pid: &str) -> bool {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    !stat.is_empty() && !stat.contains(") Z")
}

#[test]
fn it_runs_when_due_and_is_killed_with_what_it_started() {
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("check");
    let child = dir.path().join("child");
    let body = format!(
        "#!/bin/sh\nsleep 100 &\necho $! > {}\nwait\n",
        child.display()
    );
    script(&program, &body);

    let poller = Poller::new().unwrap();
    let mut health = Health::new(9, "n1", Path::new("/run/purr"), None);
    let now = Instant::now();
    health.set(&settings(program.to_str().unwrap(), 30), now);
    assert_eq!(health.deadline(), Some(now), "at once");
    health.tick(&poller, now);
    let mut pid = String::new();
    let started = Instant::now();
    while !pid.ends_with('\n') {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{}",
            health.said
        );
        pid = std::fs::read_to_string(&child).unwrap_or_default();
        std::thread::sleep(Duration::from_millis(5));
    }
    // While it runs, no second one is started, however long it has been due.
    health.tick(&poller, now + Duration::from_secs(45));
    assert!(alive(pid.trim()));
    health.tick(&poller, Instant::now() + PATIENCE);
    finish(&mut health, &poller);
    let killed = Instant::now();
    while alive(pid.trim()) {
        assert!(
            killed.elapsed() < Duration::from_secs(5),
            "what it started goes"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(health.said, "it took more than 60 seconds and was killed");
    // The next run is due an interval after the last one started.
    assert_eq!(health.deadline(), Some(now + Duration::from_secs(30)));
}

#[test]
fn scripts_find_their_node_and_the_commands() {
    let env = environment("n1", Path::new("/run/other"));
    let has = |v: &str| env.iter().any(|e| e.to_bytes() == v.as_bytes());
    assert!(has("HOSTNAME=n1") && has("SLURMD_NODENAME=n1"));
    assert!(has("PURR_RUN_DIR=/run/other"));
    let mut paths = env
        .iter()
        .filter_map(|e| e.to_bytes().strip_prefix(b"PATH="));
    let beside = std::env::current_exe().unwrap();
    let beside = beside.parent().unwrap().as_os_str().as_bytes();
    let path = paths.next().unwrap();
    assert!(path.starts_with(&[beside, b":"].concat()));
    assert_eq!(paths.next(), None);
}

#[test]
fn a_program_that_cannot_run_is_said_once_and_none_without_an_interval() {
    let poller = Poller::new().unwrap();
    let mut health = Health::new(9, "n1", Path::new("/run/purr"), None);
    let now = Instant::now();
    health.set(&settings("/no/such/program", 0), now);
    assert_eq!(health.deadline(), None, "an interval of zero means never");
    health.set(&settings("/no/such/program", 5), now);
    health.tick(&poller, now);
    finish(&mut health, &poller);
    let said = health.said.clone();
    assert!(said.starts_with("cannot run /no/such/program: "), "{said}");
    // The same settings again, as with every registration, do not run it at once.
    health.set(&settings("/no/such/program", 5), now);
    assert_eq!(health.deadline(), Some(now + Duration::from_secs(5)));
}
