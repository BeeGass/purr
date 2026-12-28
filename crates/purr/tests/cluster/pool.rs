//! Real worker jobs on a private cluster. No GPU or host mount permissions needed.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::process::Stdio;
use std::time::{Duration, Instant};

use crate::harness::{Cluster, can_run};

const BACKEND: &str = r#"set -eu
export LC_ALL=C
printf 'READY 1\n'
while read -r what id n; do
    if [ "$what" = RESET ]; then
        if [ "$payload" = wrong ]; then
            printf 'CLEAN %s 00000000000000000000000000000000\n' "$id"
        elif [ "$payload" = dirty ]; then
            printf 'DIRTY %s %s\n' "$id" "$n"
        else
            unset payload
            printf 'CLEAN %s %s\n' "$id" "$n"
        fi
        continue
    fi
    [ "$what" = CALL ]
    [ -z "${payload+x}" ] || exit 15
    payload=
    if [ "$n" -gt 0 ]; then IFS= read -rN "$n" payload; fi
    case "$payload" in
        crash) kill -KILL $$ ;;
        hang) sleep 30 ;;
        stale) id=999 ;;
        long) printf 'RESULT %s 0 999999999999\n' "$id"; continue ;;
    esac
    printf 'RESULT %s 0 %s\n%s' "$id" "${#payload}" "$payload"
done"#;

fn fixture() -> Cluster {
    let c = Cluster::single();
    fs::write(c.path("backend"), BACKEND).unwrap();
    c
}

fn field<'a>(text: &'a str, key: &str) -> &'a str {
    let needle = format!("\"{key}\":");
    text.split_once(&needle)
        .unwrap_or_else(|| panic!("no {key}: {text}"))
        .1
        .split([',', '}'])
        .next()
        .unwrap()
        .trim_matches('"')
}

#[test]
fn a_backend_process_is_reused_only_after_it_resets() {
    if !can_run() {
        return;
    }
    let c = fixture();
    let args = ["pool", "--backend", "--reuse=2", "--", "bash", "backend"];
    let output = c
        .run_with("purr", &args, "first\nsecond value\nthird\n")
        .ok();
    let mut lines = output.lines();
    assert_eq!(field(lines.next().unwrap(), "event"), "ready");
    let results: Vec<_> = lines.collect();
    assert_eq!(results.len(), 3, "{output}");
    assert_eq!(field(results[0], "job"), field(results[1], "job"));
    assert_ne!(field(results[0], "job"), field(results[2], "job"));
    assert_eq!(field(results[0], "slot_kind"), "cold", "{output}");
    assert_eq!(field(results[1], "slot_kind"), "warm", "{output}");
    assert_eq!(field(results[2], "slot_kind"), "replacement", "{output}");
    for line in &results {
        for key in ["launch_us", "call_us", "reset_us", "shutdown_us"] {
            assert!(field(line, key).parse::<u64>().is_ok(), "{key}: {line}");
        }
    }
    assert_eq!(field(results[1], "data"), "second value");
    assert_eq!(field(results[2], "data"), "third");
}

#[test]
fn a_failed_or_corrupt_worker_never_serves_the_next_call() {
    if !can_run() {
        return;
    }
    let c = fixture();
    for fault in ["crash", "wrong", "dirty", "stale", "long", "hang"] {
        let args = [
            "pool",
            "--backend",
            "--reuse=20",
            "--timeout=1",
            "--",
            "bash",
            "backend",
        ];
        let reply = c.run_with("purr", &args, &format!("{fault}\nnext\n"));
        assert_ne!(reply.code, 0, "{reply:?}");
        let events: Vec<_> = reply.out.lines().collect();
        assert_eq!(events.len(), 3, "{fault}: {reply:?}");
        assert_eq!(field(events[1], "event"), "failed", "{fault}");
        assert_eq!(field(events[1], "slot_kind"), "cold", "{fault}");
        assert!(!events[1].contains("\"data\""));
        assert_eq!(field(events[2], "slot_kind"), "replacement", "{fault}");
        assert_eq!(field(events[2], "data"), "next");
        assert_ne!(field(events[1], "job"), field(events[2], "job"));
    }
}

#[test]
fn two_slots_run_simultaneously_and_stay_in_their_scope() {
    if !can_run() {
        return;
    }
    let c = fixture();
    c.run("purr", &["agent", "start", "team"]).ok();
    let args = [
        "pool",
        "--backend",
        "--slots=2",
        "--reuse=10",
        "--",
        "bash",
        "backend",
    ];
    let mut command = c.command("purr", &args);
    command.env("PURR_SCOPE", "team");
    let output = c.finish(command, "1\n2\n3\n4\n").ok();
    let mut results: Vec<_> = output.lines().skip(1).collect();
    results.sort_by_key(|line| field(line, "id"));
    assert_eq!(results.len(), 4, "{output}");
    let mut jobs = std::collections::BTreeSet::new();
    for (n, line) in results.iter().enumerate() {
        jobs.insert(field(line, "job"));
        assert_eq!(field(line, "data"), (n + 1).to_string());
    }
    assert_eq!(jobs.len(), 2, "{output}");
    let scope = c.run("purr", &["agent", "show", "team"]).ok();
    assert_eq!(field(&scope, "succeeded"), "2", "{scope}");
}

#[test]
fn a_failed_idle_replacement_emits_a_replacement_failed_event() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    let script = format!(
        "#!/usr/bin/env bash\nset -eu\nflag=\"{}\"\n\
         if [ -e \"$flag\" ]; then exit 7; fi\n\
         touch \"$flag\"\n\
         printf 'READY 1\\n'\n\
         read -r what id n\n\
         [ \"$what\" = CALL ]\n\
         payload=\n\
         if [ \"$n\" -gt 0 ]; then IFS= read -rN \"$n\" payload; fi\n\
         printf 'RESULT %s 0 %s\\n%s' \"$id\" \"${{#payload}}\" \"$payload\"\n",
        c.path("launched").display()
    );
    fs::write(c.path("once"), script).unwrap();
    let args = [
        "pool",
        "--backend",
        "--reuse=1",
        "--startup=5",
        "--timeout=5",
        "--",
        "bash",
        "once",
    ];
    let mut child = c
        .command("purr", &args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    output.read_line(&mut line).unwrap();
    assert_eq!(field(&line, "event"), "ready", "{line}");
    writeln!(input, "first").unwrap();
    input.flush().unwrap();
    line.clear();
    output.read_line(&mut line).unwrap();
    assert_eq!(field(&line, "event"), "result", "{line}");
    assert_eq!(field(&line, "slot_kind"), "cold", "{line}");
    line.clear();
    output.read_line(&mut line).unwrap();
    assert_eq!(field(&line, "event"), "replacement_failed", "{line}");
    assert_eq!(field(&line, "slot_kind"), "replacement", "{line}");
    assert_eq!(field(&line, "replacement_failures"), "1", "{line}");
    assert!(line.contains("\"error\":"), "{line}");
    drop(input);
    let status = child.wait().unwrap();
    assert!(status.success(), "{status:?}");
    let mut err_text = String::new();
    std::io::Read::read_to_string(&mut child.stderr.take().unwrap(), &mut err_text).unwrap();
    assert!(err_text.contains("replacement failed"), "{err_text}");
}

#[test]
fn a_sandbox_cannot_fall_back_to_an_unisolated_job() {
    if !can_run() {
        return;
    }
    let c = fixture();
    for args in [
        vec!["pool", "--sandbox", "--", "touch", "leaked"],
        vec!["pool", "--sandbox", "--reuse=2", "--", "touch", "leaked"],
        vec!["pool", "--", "touch", "leaked"],
    ] {
        let reply = c.run_with("purr", &args, "check\n");
        assert_ne!(reply.code, 0, "{reply:?}");
        assert!(!c.path("leaked").exists());
    }
}

#[test]
#[ignore = "supply the compiled example via PURR_POOL_REFERENCE"]
fn a_managed_arena_is_empty_even_after_a_maximum_size_request() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    let path = std::env::var("PURR_POOL_REFERENCE").unwrap();
    let args = ["pool", "--backend", "--reuse=100", "--", &path];
    let input = format!("{}\nA\n\nabcd\n", "z".repeat(256 << 10));
    let output = c.run_with("purr", &args, &input).ok();
    let results: Vec<_> = output.lines().skip(1).collect();
    assert_eq!(results.len(), 4, "{output}");
    assert_eq!(field(results[1], "data"), "65");
    assert_eq!(field(results[2], "data"), "0");
    assert_eq!(field(results[3], "data"), "990");
    assert!(
        results
            .iter()
            .all(|line| field(line, "job") == field(results[0], "job"))
    );
}

#[test]
#[ignore = "compare request latency against a fresh worker allocation"]
fn compare_cold_and_resident_requests() {
    if !can_run() {
        return;
    }
    let c = fixture();
    let args = ["pool", "--backend", "--reuse=100", "--", "bash", "backend"];
    let mut client = c
        .command("purr", &args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = client.stdin.take().unwrap();
    let mut output = BufReader::new(client.stdout.take().unwrap());
    let mut line = String::new();
    output.read_line(&mut line).unwrap();
    assert_eq!(field(&line, "event"), "ready");
    let mut cold = Vec::new();
    let mut warm = Vec::new();
    for _ in 0..12 {
        let at = Instant::now();
        let answer = c
            .run_with(
                "purr",
                &["pool", "--backend", "--", "bash", "backend"],
                "check\n",
            )
            .ok();
        assert!(answer.contains("\"data\":\"check\""));
        cold.push(at.elapsed());
        let at = Instant::now();
        writeln!(input, "check").unwrap();
        input.flush().unwrap();
        line.clear();
        output.read_line(&mut line).unwrap();
        warm.push(at.elapsed());
        assert_eq!(field(&line, "data"), "check");
    }
    drop(input);
    assert!(client.wait().unwrap().success());
    let micros = |times: &[Duration]| times.iter().map(Duration::as_micros).collect::<Vec<_>>();
    eprintln!(
        "round-trip microseconds including the reset check, cold {:?}, warm {:?}",
        micros(&cold),
        micros(&warm)
    );
}
