//! Exercise the administrator's examples verbatim, offline and against a private controller.

#![allow(clippy::unwrap_used)]

mod common;

use std::io::{Seek as _, Write as _};
use std::process::{Command, Output, Stdio};

use common::{PURR, Site};

fn example(language: &str) -> &'static str {
    let docs = include_str!("../../../docs/plugins.md");
    let (_, block) = docs.split_once(&format!("```{language}\n")).unwrap();
    block.split_once("```").unwrap().0
}

fn examples() -> Site {
    let site = Site::one_node("");
    let config = example("ini").replace("/opt/purr", site.dir.path().to_str().unwrap());
    std::fs::write(site.path("purr.conf"), config).unwrap();
    std::fs::write(site.path("limits.sh"), example("sh")).unwrap();
    std::fs::write(site.path("quick.awk"), example("awk")).unwrap();
    site
}

fn ask(site: &Site, name: &str, question: &str) -> Output {
    // A missing provider can reject before reading stdin. Supply the
    // complete input before spawn so its diagnostic always reaches us.
    let mut input = tempfile::tempfile().unwrap();
    input.write_all(question.as_bytes()).unwrap();
    input.rewind().unwrap();
    let child = Command::new(PURR)
        .env_clear()
        .env("SLURM_CONF", site.conf())
        .env("PURR_RUN_DIR", site.path("empty"))
        .current_dir(site.dir.path())
        .args(["plugin", "test", name])
        .stdin(Stdio::from(input))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    Site::finished(child, "plugin test")
}

fn failed(output: &Output, why: &str) {
    assert!(!output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(why),
        "{output:?}"
    );
}

#[test]
fn the_examples_work_without_a_cluster() {
    let site = examples();
    let checked = site.text("check", &["--config", site.conf().to_str().unwrap()]);
    assert!(checked.contains("plugin limits: submit, modify"));
    assert!(checked.contains("plugin quick: cli_submit"));
    let mut lines = example("console").lines();
    let mut tried = 0;
    while let Some(line) = lines.next() {
        if let Some(input) = line.strip_prefix("$ echo '") {
            let (question, name) = input.split_once("' | purr plugin test ").unwrap();
            let output = ask(&site, name, question);
            assert!(output.status.success(), "{output:?}");
            assert_eq!(
                String::from_utf8(output.stdout).unwrap().trim(),
                lines.next().unwrap()
            );
            tried += 1;
        }
    }
    assert_eq!(tried, 3);
}

#[test]
fn a_protocol_error_is_not_a_refusal() {
    let site = examples();
    for (question, why) in [
        ("{} {}", "invalid question"),
        (r#"{"purr":2,"hook":"submit"}"#, "needs \"purr\":1"),
        (r#"{"purr":1,"hook":"cli_submit"}"#, "does not run"),
    ] {
        failed(&ask(&site, "limits", question), why);
    }
    let submit = r#"{"purr":1,"hook":"submit"}"#;
    failed(&ask(&site, "missing", submit), "no plugin named missing");
    std::fs::write(site.path("limits.sh"), "echo '{\"refues\":\"no\"}'").unwrap();
    failed(&ask(&site, "limits", submit), "unknown member");
}

#[test]
fn check_lists_node_hooks_and_diagnoses_missing_programs_without_running_them() {
    let site = Site::one_node("");
    std::fs::write(
        site.path("purr.conf"),
        "Plugin=a Program=/no/such/program Hooks=submit\nPlugin=b Program=/bin/sh Hooks=job_start\n",
    )
    .unwrap();
    let output = site.run("check", &["--config", site.conf().to_str().unwrap()]);
    assert!(!output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(
        text.contains("/no/such/program") && text.contains("plugin b: job_start"),
        "{text}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn the_plain_commands_take_site_options_and_check_the_final_request() {
    let mut site = Site::one_node("");
    let conf = std::fs::read_to_string(site.conf()).unwrap();
    std::fs::write(site.conf(), conf.replace("MaxTime=INFINITE", "MaxTime=10")).unwrap();
    let policy = site.script(
        "site",
        r#"
        while IFS= read -r q; do
            case "$q" in
                *'"hook":"cli_submit"'*'"special":"test"'*) echo '{"set":{"job-name":"plain"}}' ;;
                *'"hook":"submit"'*'"name":"plain"'*) echo '{"set":{"time_limit_s":7200}}' ;;
                *) echo '{"refuse":"missing site option"}' ;;
            esac
        done"#,
    );
    let plugins = format!(
        "Plugin=site Program=\"/bin/sh {policy}\" Hooks=cli_submit,submit Option=special Value=NAME\n"
    );
    std::fs::write(site.path("purr.conf"), plugins).unwrap();
    site.start("ctld", "a", &[]);
    for cmd in ["run", "batch"] {
        let help = site.text("purr", &[cmd, "--help"]);
        assert!(help.contains("--special=NAME"), "{help}");
        let args = [
            cmd,
            "-c1",
            "--mem=100M",
            "-t5m",
            "--special=test",
            "--",
            "true",
        ];
        let refused = site.run("purr", &args);
        failed(
            &refused,
            "2 hours requested, partition main allows 10 minutes",
        );
    }
    assert_eq!(site.text("squeue", &["-h"]), "");
}

#[cfg(target_os = "linux")]
#[test]
fn command_options_reach_the_controller_and_updates_are_checked() {
    let mut site = examples();
    site.start("ctld", "a", &[]);
    assert!(site.text("sbatch", &["--help"]).contains("--quick"));
    let missing = site.run("sbatch", &["--hold", "--wrap", "true"]);
    failed(&missing, "Set --time or use --quick");
    for (time, limit) in [(&[][..], "15:00"), (&["--time=30"][..], "30:00")] {
        let mut args = vec!["--parsable", "--hold", "--quick", "--wrap=true"];
        args.extend_from_slice(time);
        let job = site.text("sbatch", &args);
        let id = job.trim();
        let seen = site.text("squeue", &["-h", "-j", id, "-o", "%l|%k"]);
        assert_eq!(seen, format!("{limit}|checked\n"));
        let change = site.run("scontrol", &["update", &format!("JobId={id}"), "Nice=2"]);
        failed(&change, "Submit a new job to change it");
    }
}
