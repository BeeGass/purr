//! The optional Lua process on both sides of a submission, with a private controller.

#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::Site;

#[test]
#[ignore = "requires a separately built purr-lua, see packaging/lua/README.md"]
fn lua_plugins_apply_site_rules_on_both_sides_of_a_submission() {
    let helper = std::env::var("PURR_LUA_BIN").expect("set PURR_LUA_BIN to the helper path");
    let mut site = Site::one_node("JobSubmitPlugins=lua\nCliFilterPlugins=lua");
    std::fs::write(site.path("purr.conf"), format!("LuaPlugin={helper}\n")).unwrap();
    for (name, script) in [
        (
            "job_submit.lua",
            include_str!("../../../packaging/lua/examples/job_submit.lua"),
        ),
        (
            "cli_filter.lua",
            include_str!("../../../packaging/lua/examples/cli_filter.lua"),
        ),
    ] {
        std::fs::write(site.path(name), script).unwrap();
    }
    let checked = site.text("check", &["--config", "slurm.conf"]);
    assert!(
        checked.contains("plugin job_submit/lua: submit, modify"),
        "{checked}"
    );
    assert!(
        checked.contains("plugin cli_filter/lua: cli_defaults, cli_submit, cli_submitted"),
        "{checked}"
    );
    site.start("ctld", "a", &[]);
    let uid = rustix::process::geteuid().as_raw();
    for (time, expected) in [(&[][..], "15:00"), (&["-t30"][..], "30:00")] {
        let mut options = vec!["--parsable", "--hold", "--wrap=true"];
        options.extend_from_slice(time);
        let id = site.text("sbatch", &options);
        let id = id.trim();
        let seen = site.text("squeue", &["-h", "-j", id, "-o", "%l|%k"]);
        assert_eq!(seen, format!("{expected}|checked for {uid}\n"));
        let job = format!("JobId={id}");
        site.text("scontrol", &["update", &job, "TimeLimit=35"]);
        let changed = site.text("squeue", &["-h", "-j", id, "-o", "%l|%k"]);
        assert_eq!(changed, format!("35:00|updated by {uid}\n"));
        let refused = site.run("scontrol", &["update", &job, "TimeLimit=80"]);
        assert!(!refused.status.success());
        let why = String::from_utf8(refused.stderr).unwrap();
        assert!(why.contains("cannot exceed 60 minutes"), "{why}");
    }
    for (option, expected) in [
        ("--job-name=reserved", "Choose a different job name"),
        ("--time=61", "Choose a limit of at most 60 minutes"),
    ] {
        let reply = site.run("sbatch", &[option, "--hold", "--wrap=true"]);
        assert!(!reply.status.success(), "{reply:?}");
        assert!(
            String::from_utf8_lossy(&reply.stderr).contains(expected),
            "{reply:?}"
        );
    }
    assert_eq!(site.text("squeue", &["-h"]).lines().count(), 2);
}
