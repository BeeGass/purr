//! The public commands and a real private controller with no production nodes.

#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::panic)]
mod common;
use common::{Site, until};
use rustix::process::Signal;

fn seconds(site: &Site, task: &str) -> i64 {
    // The history window excludes submissions at its end. The first poll can
    // share a millisecond with sbatch. Age still uses the controller's clock.
    let row = site.text(
        "sacct",
        &[
            "-XnP",
            "-j",
            task,
            "-E",
            "now+1second",
            "-o",
            "AccruedSeconds",
        ],
    );
    row.trim()
        .parse()
        .unwrap_or_else(|err| panic!("invalid AccruedSeconds for task {task} in {row:?}: {err}"))
}

#[test]
fn an_array_shares_one_age_slot_on_disk_and_through_the_client_views() {
    let conf = "AccountingStorageEnforce=associations,limits,qos\nPriorityType=priority/multifactor\nPriorityWeightAge=600\nPriorityMaxAge=10\nPriorityCalcPeriod=1";
    let mut site = Site::one_node(conf);
    let daemon = site.start("ctld", "a", &[]);
    let me = purr_sys::user::by_uid(rustix::process::getuid().as_raw())
        .unwrap()
        .name;
    site.text(
        "sacctmgr",
        &["-i", "add", "account", "science", "GrpJobsAccrue=2"],
    );
    site.text(
        "sacctmgr",
        &[
            "-i",
            "add",
            "user",
            &me,
            "account=science",
            "MaxJobsAccrue=1",
        ],
    );
    site.text(
        "sacctmgr",
        &[
            "-i",
            "modify",
            "qos",
            "normal",
            "set",
            "MaxJobsAccruePU=1",
            "MaxJobsAccruePA=2",
        ],
    );
    site.text("sbatch", &["--array=0-1", "--wrap=true"]);
    until("first task gains priority", || {
        (seconds(&site, "1_0") > 0).then_some(())
    });
    let show = |site: &Site, job: &str| site.text("scontrol", &["show", "job", job]);
    assert_eq!(seconds(&site, "1_1"), 0);
    assert!(show(&site, "1_1").contains("AccrueTime=Unknown"));
    let queue = site.text(
        "squeue",
        &["-h", "-j", "1_1", "-O", "AccrueTime,AccruedSeconds"],
    );
    assert!(queue.contains("N/A") && queue.contains('0'), "{queue}");
    let manager = site.text("scontrol", &["show", "assoc_mgr"]);
    for pair in [
        "GrpJobsAccrue=2(1)",
        "MaxJobsAccrue=1(1)",
        "MaxJobsAccruePU=1(1)",
        "MaxJobsAccruePA=2(1)",
    ] {
        assert!(manager.contains(pair), "{pair} missing in {manager}");
    }
    let priority = site.text("sprio", &["-h", "-o", "%i %A"]);
    assert!(
        priority
            .lines()
            .any(|l| l.split_whitespace().collect::<Vec<_>>() == ["2", "0"]),
        "{priority}"
    );
    site.text("scontrol", &["hold", "1_0"]);
    let banked = seconds(&site, "1_0");
    assert!(banked > 0);
    site.signal(daemon, Signal::KILL);
    site.reap(daemon);
    site.start("ctld", "a", &[]);
    until("second task accrues across restart", || {
        (seconds(&site, "1_1") > 0).then_some(())
    });
    assert_eq!(seconds(&site, "1_0"), banked);
    site.text("scontrol", &["release", "1_0"]);
    assert!(show(&site, "1_0").contains("AccrueTime=Unknown"));
    site.text(
        "sacctmgr",
        &["-i", "modify", "qos", "normal", "set", "MaxJobsAccruePU=2"],
    );
    assert!(!show(&site, "1_0").contains("AccrueTime=Unknown"));
    let json = site.text("squeue", &["--json", "-j", "1_0"]);
    assert!(
        json.contains("\"accrued_seconds\"") && json.contains("\"accrue_time\""),
        "{json}"
    );
    site.text("scancel", &["1"]);
}
