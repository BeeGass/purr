//! Site programs are parsed and executed by the shipped helper as a separate process.

#![allow(clippy::unwrap_used)]

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Output, Stdio};

use purr_plugin::Value;

const POLICY: &str = include_str!("../examples/job_submit.lua");
const FILTER: &str = include_str!("../examples/cli_filter.lua");
const JOB: &str = r##"{"purr":1,"hook":"submit","uid":4200,"job":{"name":"train","time_limit_s":600},"script":"#!/bin/sh\ntrue","env":["A=1"]}"##;

fn run(kind: &str, script: &str, mode: u32, input: &[&str]) -> Output {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("site.lua");
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_purr-lua"))
        .arg(kind)
        .arg(path)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    if !input.is_empty() {
        writeln!(child.stdin.take().unwrap(), "{}", input.join("\n")).unwrap();
    }
    child.wait_with_output().unwrap()
}

fn replies(kind: &str, script: &str, input: &[&str]) -> Vec<Value> {
    let output = run(kind, script, 0o644, input);
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    let answers: Vec<_> = text.lines().map(|s| Value::parse(s).unwrap()).collect();
    assert_eq!(input.len(), answers.len(), "{text}");
    answers
}

#[test]
fn one_process_handles_submissions_changes_and_refusals() {
    let missing = JOB.replace("600", "null");
    let modify =
        r#"{"purr":1,"hook":"modify","uid":4200,"job":{"id":19},"changes":{"time_limit_s":7200}}"#;
    let short = modify.replace("7200", "300");
    let answers = replies("job_submit", POLICY, &[JOB, &missing, modify, &short]);
    let expected = [
        r#"{"env":{"SITE_LIMIT":"10"},"set":{"comment":"checked for 4200"}}"#,
        r#"{"refuse":"Choose a limit of at most 60 minutes"}"#,
        r#"{"refuse":"Job 19 cannot exceed 60 minutes"}"#,
        r#"{"set":{"comment":"updated by 4200"}}"#,
    ];
    for (answer, want) in answers.iter().zip(expected) {
        assert_eq!(answer, &Value::parse(want).unwrap());
    }
}

#[test]
fn a_filter_calls_all_three_functions_and_uses_long_option_names() {
    let inputs = [
        r#"{"purr":1,"hook":"cli_defaults","command":"sbatch"}"#,
        r#"{"purr":1,"hook":"cli_submit","options":{"partition":"short"}}"#,
        r#"{"purr":1,"hook":"cli_submit","options":{"job-name":"reserved"}}"#,
        r#"{"purr":1,"hook":"cli_submitted","job":73}"#,
    ];
    let answers = replies("cli_filter", FILTER, &inputs);
    let expected = [
        r#"{"set":{"time":"15"}}"#,
        r#"{"set":{"time":"10"}}"#,
        r#"{"refuse":"Choose a different job name"}"#,
        "{}",
    ];
    for (answer, want) in answers.iter().zip(expected) {
        assert_eq!(answer, &Value::parse(want).unwrap());
    }
}

#[test]
fn names_and_scripts_are_data_and_never_become_code() {
    let policy = r#"
        function slurm_job_submit(j, parts, uid)
            assert(parts[1].name == "lab" and parts.lab.flag_default == 1)
            assert(parts.lab.max_time == 30 and j.max_nodes == slurm.NO_VAL)
            assert(j.script == "error('must not run')")
            assert(j.environment.A == "a=b")
            j.environment.A = nil
            j.time_limit = 15
            j.comment = j.name
            return slurm.SUCCESS
        end"#;
    let job = r#"{"purr":1,"hook":"submit","uid":99,"job":{"name":"\";\nerror()\\end"},"script":"error('must not run')","env":["A=a=b"],"partitions":[{"name":"lab","default":true,"max_time_s":1800}]}"#;
    let result = replies("job_submit", policy, &[job]);
    let expected = r#"{"env":{"A":null},"set":{"comment":"\";\nerror()\\end","time_limit_s":900}}"#;
    assert_eq!(result[0], Value::parse(expected).unwrap());
}

#[test]
fn a_broken_callback_affects_only_its_question() {
    let policy = r#"
        function slurm_job_submit(job)
            if job.name == "fail" then error("bad site rule") end
            if job.name == "escape" then job.scope = "outside" end
            return slurm.SUCCESS
        end"#;
    let fail = JOB.replace("train", "fail");
    let escape = JOB.replace("train", "escape");
    let answers = replies("job_submit", policy, &[&fail, JOB, &escape, JOB]);
    for i in [0, 2] {
        assert!(answers[i].get("refuse").is_some());
        assert_eq!(answers[i + 1].to_string(), "{}");
    }
}

#[test]
fn a_nonreturning_callback_is_stopped_by_the_real_plugin_runner() {
    use purr_core::plugin::Hook;
    use purr_plugin::run::{self, Failure, Launch};
    use std::time::Duration;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("policy.lua");
    std::fs::write(&path, "function slurm_job_submit(j) while true do end end").unwrap();
    let command = [
        env!("CARGO_BIN_EXE_purr-lua").into(),
        "job_submit".into(),
        path.display().to_string(),
    ];
    let launch = Launch {
        command: &command,
        env: Some(&[]),
        dir: None,
        group: true,
    };
    let wait = Duration::from_millis(300);
    assert_eq!(
        run::once(&launch, JOB, Hook::Submit, 1 << 20, wait),
        Err(Failure::Late(wait))
    );
    std::fs::write(&path, POLICY).unwrap();
    let next = run::once(&launch, JOB, Hook::Submit, 1 << 20, Duration::from_secs(5)).unwrap();
    assert_eq!(next.env, [("SITE_LIMIT".to_owned(), Some("10".to_owned()))]);
}

#[test]
fn invalid_files_and_wrong_hooks_fail_closed() {
    for (script, mode, requests) in [
        ("not valid Lua", 0o644, vec![]),
        (POLICY, 0o646, vec![]),
        (POLICY, 0o644, vec![r#"{"purr":1,"hook":"cli_submit"}"#]),
        (POLICY, 0o644, vec![r#"{"purr":2,"hook":"submit"}"#]),
    ] {
        let answer = run("job_submit", script, mode, &requests);
        assert!(!answer.status.success(), "{answer:?}");
        assert_eq!(answer.stdout, []);
    }
}
