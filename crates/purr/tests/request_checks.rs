//! End-to-end command checks on a disposable, unprivileged controller.

#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::panic)]
mod common;

use common::{Site, hostname, until};
use std::fs;

fn online() -> Site {
    let mut site = Site::one_node("");
    let conf = fs::read_to_string(site.conf()).unwrap();
    fs::write(site.conf(), conf.replace("MaxTime=INFINITE", "MaxTime=60")).unwrap();
    site.start("daemon", "a", &[]);
    until("node ready", || {
        (site.run("sinfo", &["-h", "-o", "%T"]).stdout == b"idle\n").then_some(())
    });
    site
}

#[test]
fn preflight_stops_bad_work_before_consuming_an_id_and_never_touches_outputs() {
    let site = online();
    fs::write(site.path("plain"), "#!/bin/sh\ntrue\n").unwrap();
    fs::write(site.path("old"), "intact").unwrap();
    site.script("dead", "true");
    fs::write(site.path("dead"), "#!/missing/program\ntrue\n").unwrap();
    site.script("inject", "#SBATCH --auto-mem=1G\ntrue");
    for args in [
        vec!["--preflight", "--quiet", "--chdir=missing", "--wrap=true"],
        vec!["--preflight", "--output=missing/%j.log", "--wrap=true"],
        vec!["--preflight", "--input=missing", "--wrap=true"],
        vec!["--preflight", "plain"],
        vec!["--preflight", "dead"],
        vec!["--preflight", "--time=2h30m", "--wrap=true"],
        vec![
            "--preflight",
            "--gpus=1",
            "--cpus-per-gpu=333",
            "--wrap=true",
        ],
        vec!["--auto-mem=2GiB", "--mem=1GiB", "--wrap=true"],
        vec!["inject"],
        vec!["-w", "unknown-*", "--wrap=true"],
    ] {
        let output = site.run("sbatch", &args);
        assert!(!output.status.success(), "{args:?} {output:?}");
    }
    assert!(
        !site
            .run("srun", &["--preflight", "./plain"])
            .status
            .success()
    );
    let options = [
        "--preflight",
        "--hold",
        "--parsable",
        "--output=old",
        "-t1m30s",
        "-N1",
        "-p",
        "main",
        "-w",
        &hostname(),
        "--auto-mem=512MiB",
        "--mem=1.5GiB",
        "--wrap=true",
    ];
    let held = site.run("sbatch", &options);
    assert!(held.status.success() && held.stdout == b"1\n", "{held:?}");
    assert!(
        String::from_utf8_lossy(&held.stderr).contains("sizing:"),
        "{held:?}"
    );
    assert_eq!(fs::read_to_string(site.path("old")).unwrap(), "intact");
    let spec = site.text("scontrol", &["show", "job", "1"]);
    assert!(
        spec.contains("TimeLimit=00:02:00") && spec.contains("MinMemoryNode=1.50G"),
        "{spec}"
    );
    site.text("scancel", &["1"]);
}

#[test]
fn control_patterns_prevalidate_the_inventory_and_match_only_named_tasks() {
    let site = online();
    let this = hostname();
    let hosts = site.text("scontrol", &["show", "hostnames", &format!("{this},*")]);
    assert_eq!(hosts.trim(), this);
    let bcast = site.run("srun", &["-w", "*", "--bcast=./staged", "/bin/true"]);
    assert!(!bcast.status.success() && String::from_utf8_lossy(&bcast.stderr).contains("--glob"));
    assert!(!site.path("staged").exists());
    for bad in [
        vec!["show", "hostnames", "*,missing?"],
        vec!["update", "NodeName=*", "State=DRAIN", "Reason=no-consent"],
        vec![
            "--glob",
            "update",
            "NodeName=*,missing?",
            "State=DRAIN",
            "Reason=partial",
        ],
    ] {
        assert!(!site.run("scontrol", &bad).status.success(), "{bad:?}");
    }
    assert!(!site.run("purr", &["off", "--drain", "*"]).status.success());
    assert_eq!(site.text("sinfo", &["-h", "-o", "%T"]).trim(), "idle");
    site.text("purr", &["off", "--glob", "--drain", "*"]);
    assert!(site.text("sinfo", &["-h", "-o", "%T"]).contains("drain"));
    site.text("purr", &["on", "--glob", "*"]);
    for list in ["ma*,absent*", "ma*,,main", "main[2-1]"] {
        assert!(
            !site
                .run("sbatch", &["--hold", "-p", list, "--wrap=true"])
                .status
                .success()
        );
    }
    site.text(
        "sbatch",
        &[
            "--hold",
            "-p",
            "ma?n,ma*",
            "-J",
            "keep",
            "--array=0-3",
            "-t5",
            "--wrap=true",
        ],
    );
    for (task, name) in [("1_1", "trial1"), ("1_2", "trial2")] {
        site.text(
            "scontrol",
            &[
                "update",
                &format!("JobId={task}"),
                &format!("JobName={name}"),
            ],
        );
    }
    for args in [
        vec!["update", "JobName=trial*", "TimeLimit=20m"],
        vec![
            "--glob",
            "update",
            "JobName=trial*,absent*",
            "TimeLimit=20m",
        ],
        vec!["update", "JobId=1_1", "Partition=ma*"],
    ] {
        assert!(!site.run("scontrol", &args).status.success(), "{args:?}");
    }
    let limit = |id| site.text("scontrol", &["show", "job", id]);
    assert!(limit("1_1").contains("TimeLimit=00:05:00"));
    site.text(
        "scontrol",
        &[
            "--glob",
            "update",
            "JobName=trial[1,2],trial?",
            "TimeLimit+=.25h",
        ],
    );
    assert!(limit("1_1").contains("TimeLimit=00:20:00"));
    assert!(limit("1_2").contains("TimeLimit=00:20:00"));
    assert!(limit("1_0").contains("TimeLimit=00:05:00"));
    site.text(
        "scancel",
        &["--glob", "--me", "-n", "trial[1,2],other*", "-p", "ma?n"],
    );
    let left = site.text("squeue", &["-rh", "-o", "%j"]);
    assert_eq!(left.lines().count(), 2, "{left}");
    assert!(left.lines().all(|n| n == "keep"));
    site.text(
        "scancel",
        &["--glob", "--me", "--user=missing-identity-*", "-n", "keep"],
    );
    assert_eq!(site.text("squeue", &["-rh", "-o", "%j"]).lines().count(), 2);
    site.text("purr", &["cancel", "1_[0,3]"]);
}

#[test]
fn range_and_wildcard_queries_are_read_only_and_cancellation_needs_explicit_consent() {
    let site = online();
    assert!(
        site.text("scontrol", &["show", "node", "*"])
            .contains(&hostname())
    );
    assert!(
        site.text("scontrol", &["show", "partition", "ma?n"])
            .contains("PartitionName=main")
    );
    for name in ["train-01", "train-02", "eval"] {
        site.text("sbatch", &["--hold", "-J", name, "-w", "*", "--wrap=true"]);
    }
    let selected = site.text(
        "squeue",
        &["-h", "--name=train-[01-02]", "-p", "ma?n", "-o", "%j"],
    );
    assert!(
        selected.contains("train-01")
            && selected.contains("train-02")
            && !selected.contains("eval"),
        "{selected}"
    );
    assert!(
        site.text("sinfo", &["-N", "-h", "-n", "*", "-p", "ma*", "-o", "%N"])
            .contains(&hostname())
    );
    let _ = site.run("scancel", &["--name=train-*"]);
    assert_eq!(site.text("squeue", &["-h", "-o", "%j"]).lines().count(), 3);
    site.text("scancel", &["--glob", "--name=train-*"]);
    assert_eq!(site.text("squeue", &["-h", "-o", "%j"]).trim(), "eval");
    let history = site.text(
        "sacct",
        &["-X", "-n", "-j", "1,2,3", "--name=train-*", "-o", "JobName"],
    );
    assert!(
        history.contains("train-01") && history.contains("train-02") && !history.contains("eval"),
        "{history}"
    );
    site.text("scancel", &["3"]);
}
