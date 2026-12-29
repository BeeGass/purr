//! CLI, journal and queue ordering on a disposable unprivileged controller.
#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::panic)]
mod common;

use common::Site;
use rustix::process::Signal;

#[test]
fn top_is_one_ordered_change_and_keeps_the_hold_through_a_crash() {
    let mut site = Site::one_node("SchedulerParameters=enable_user_top");
    let daemon = site.start("ctld", "a", &[]);
    assert!(
        site.text("scontrol", &["show", "config"])
            .contains("enable_user_top")
    );
    for name in ["one", "two", "three", "held"] {
        site.text("sbatch", &["-J", name, "--wrap=true"]);
    }
    site.text("scontrol", &["hold", "4"]);
    let show = |site: &Site, id| site.text("scontrol", &["show", "job", id]);
    for bad in ["3,,1", "3,3", "3,4", "3,missing", "JobName=one", "3,99"] {
        assert!(
            !site.run("scontrol", &["top", bad]).status.success(),
            "{bad}"
        );
        assert!(show(&site, "1").contains("Nice=0 "));
    }
    site.text("scontrol", &["top", "3,2"]);
    site.signal(daemon, Signal::KILL);
    site.reap(daemon);
    site.start("ctld", "a", &[]);
    for (id, score) in [
        ("3", "1000000 Nice=0"),
        ("2", "999999 Nice=1"),
        ("1", "999998 Nice=2"),
        ("4", "0 Nice=0"),
    ] {
        let record = show(&site, id);
        assert!(record.contains(&format!("Priority={score} ")), "{record}");
    }
    site.text("scancel", &["1,2,3,4"]);
}
