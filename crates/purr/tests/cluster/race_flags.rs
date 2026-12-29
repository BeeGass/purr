//! Race selectors on a batch submission must join the exact existing
//! owner policy. Unknown, closed and incompatible groups stay unchanged.
use crate::harness::{Cluster, can_run};

#[test]
fn pass_cancels_live_and_held_losers_without_reopening_the_scope() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    let flags = ["--race-group=patches", "--cancel-losers-on=pass"];
    let missing = c.run("sbatch", &[flags[0], flags[1], "--wrap=touch unexpected"]);
    assert_ne!(missing.code, 0, "{missing:?}");
    assert_ne!(c.run("purr", &["agent", "show", "patches"]).code, 0);
    c.run(
        "purr",
        &[
            "agent",
            "start",
            "patches",
            "--first-wins",
            "--jobs=3",
            "--json",
        ],
    )
    .ok();
    let running = c.sbatch(&flags, "exec sleep 60");
    c.wait_state(running, &["RUNNING"]);
    let held = c.sbatch(&[flags[0], flags[1], "--hold"], "touch unexpected");
    let winner = c.sbatch(
        &["--race-group", "patches", "--cancel-losers-on", "pass"],
        r#"test "$PURR_SCOPE" = patches"#,
    );
    c.wait_state(winner, &["COMPLETED"]);
    c.wait_state(running, &["CANCELLED"]);
    c.wait_state(held, &["CANCELLED"]);
    let late = c.run("sbatch", &[flags[0], flags[1], "--wrap=touch unexpected"]);
    assert_ne!(late.code, 0, "{late:?}");
    let shown = c.run("purr", &["agent", "show", "patches"]).ok();
    assert!(
        shown.contains(r#""why":"WON""#) && shown.contains(&format!(r#""job":{winner}"#)),
        "{shown}"
    );
    assert!(!c.path("unexpected").exists());
}

#[test]
fn conditional_race_checks_the_rule_and_preserves_the_parents_limits() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    c.run("purr", &["agent", "start", "parent", "--jobs=2", "--json"])
        .ok();
    c.run(
        "purr",
        &[
            "agent",
            "start",
            "parent/search",
            "--win-if=tests.eq.pass:latency_ms.lt.15",
            "--json",
        ],
    )
    .ok();
    let submit = |rule: &str, command: &str| {
        let mut cmd = c.command(
            "sbatch",
            &[
                "--parsable",
                "--race-group=search",
                &format!("--cancel-losers-on={rule}"),
                command,
            ],
        );
        cmd.env("PURR_SCOPE", "parent");
        c.finish(cmd, "")
    };
    let rule = "tests.eq.pass:latency_ms.lt.15";
    for bad in ["pass", "latency_ms.lt.15", "tests.eq.pass:latency_ms.lt.16"] {
        let result = submit(bad, "--wrap=touch unexpected");
        assert_ne!(result.code, 0, "{result:?}");
        assert!(result.err.contains("winning rule"), "{result:?}");
    }
    let held = c.sbatch(&["--scope=parent/search", "--hold"], "touch unexpected");
    let miss = submit(rule, "--wrap=purr outcome tests=pass latency_ms=15")
        .line()
        .parse()
        .unwrap();
    c.wait_state(miss, &["COMPLETED"]);
    assert_eq!(c.shown(held, "JobState"), "PENDING");
    let limit = c.sbatch(&["--scope=parent", "--hold"], "touch unexpected");
    let refused = submit(rule, "--wrap=touch unexpected");
    assert_ne!(refused.code, 0, "{refused:?}");
    c.run("scancel", &[&limit.to_string()]).ok();
    c.wait_state(limit, &["CANCELLED"]);
    c.controller.as_ref().unwrap().restart();
    c.wait("controller restart", |c| c.run("squeue", &["-h"]).code == 0);
    let winner = submit(
        rule,
        r#"--wrap=test "$PURR_SCOPE" = parent/search && purr outcome tests=pass latency_ms=14"#,
    )
    .line()
    .parse()
    .unwrap();
    c.wait_state(winner, &["COMPLETED"]);
    c.wait_state(held, &["CANCELLED"]);
    assert!(!c.path("unexpected").exists());
}

#[test]
fn race_options_require_explicit_consent_and_an_existing_matching_group() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    c.run("purr", &["agent", "start", "plain", "--json"]).ok();
    c.run(
        "purr",
        &["agent", "start", "other", "--first-wins", "--json"],
    )
    .ok();
    let pair = ["--race-group=other", "--cancel-losers-on=pass"];
    for options in [
        vec![pair[0]],
        vec![pair[1]],
        vec![pair[0], pair[0], pair[1]],
        vec![pair[0], pair[1], pair[1]],
        vec![pair[0], "--cancel-losers-on=loss.lt.NaN"],
        vec![pair[0], pair[1], "--scope=plain"],
        vec![pair[0], pair[1], "--scope="],
        vec!["--race-group=plain", pair[1]],
        vec!["--race-group=../other", pair[1]],
        vec![pair[0], pair[1], "--key=unsafe"],
        vec![pair[0], pair[1], "--clusters=other"],
    ] {
        let result = c.run_with("sbatch", &options, "#!/bin/sh\ntouch unexpected\n");
        assert_ne!(result.code, 0, "{options:?} {result:?}");
    }
    let header =
        "#!/bin/sh\n#SBATCH --race-group=other --cancel-losers-on=pass\ntouch unexpected\n";
    let result = c.run_with("sbatch", &[], header);
    assert_ne!(result.code, 0, "{result:?}");
    assert!(result.err.contains("command-line"), "{result:?}");
    let header = "#!/bin/sh\n#SBATCH --scope=plain\ntouch unexpected\n";
    assert_ne!(c.run_with("sbatch", &pair, header).code, 0);
    let mut confined = c.command("sbatch", &[pair[0], pair[1], "--wrap=touch unexpected"]);
    confined.env("PURR_SCOPE", "plain");
    assert_ne!(c.finish(confined, "").code, 0);
    let estimate = c.run(
        "sbatch",
        &[pair[0], pair[1], "--test-only", "--wrap=touch unexpected"],
    );
    assert_eq!(estimate.code, 0, "{estimate:?}");
    assert_eq!(c.run("squeue", &["-h"]).ok().trim(), "");
    assert!(!c.path("unexpected").exists());
}

#[test]
fn the_short_lived_race_expires_and_agent_run_uses_the_same_selectors() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    c.run(
        "purr",
        &[
            "agent",
            "start",
            "brief",
            "--lease=2s",
            "--first-wins",
            "--json",
        ],
    )
    .ok();
    let flags = ["--race-group=brief", "--cancel-losers-on=pass"];
    let pending = c.sbatch(&[flags[0], flags[1], "--hold"], "touch unexpected");
    c.wait_state(pending, &["CANCELLED"]);
    let result = c.run("sbatch", &[flags[0], flags[1], "--wrap=touch unexpected"]);
    assert_ne!(result.code, 0, "{result:?}");
    assert!(!c.path("unexpected").exists());
    c.run(
        "purr",
        &["agent", "start", "direct", "--first-wins", "--json"],
    )
    .ok();
    c.run(
        "purr",
        &[
            "agent",
            "run",
            "--race-group=direct",
            flags[1],
            "--",
            "true",
        ],
    )
    .ok();
    let shown = c.run("purr", &["agent", "show", "direct"]).ok();
    assert!(shown.contains(r#""why":"WON""#), "{shown}");
}
