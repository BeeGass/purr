//! End-to-end daemon test for Format-7 WAL-backed ecosystem wiring (`T16.4.3`):
//! `--wckey`, `--bb` / `--bbf`, `scontrol show bbstat`, `sacct` (`WCKey`, `--wckeys`),
//! `sreport` wckey reports, and recovery across a full `purr daemon` restart.

#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "common/mod.rs"]
mod common;

use common::Site;
use rustix::process::Signal;

#[test]
fn live_daemon_wckey_bbstat_sreport_and_wal_restart() {
    let mut site = Site::one_node("");
    let daemon = site.start("daemon", "a", &[]);

    // 1. Over-capacity burst-buffer request is rejected cleanly before admission.
    let too_big = site.run(
        "sbatch",
        &["--wckey=proj-alpha", "--bb=capacity=999999G", "--wrap=true"],
    );
    assert!(
        !too_big.status.success(),
        "expected over-capacity --bb to fail; stdout={} stderr={}",
        String::from_utf8_lossy(&too_big.stdout),
        String::from_utf8_lossy(&too_big.stderr)
    );

    // 2. Submit a real job with --wckey and --bb and wait for completion.
    let submit = site.run(
        "sbatch",
        &[
            "--wckey=proj-alpha",
            "--bb=capacity=4G",
            "--wait",
            "--wrap=true",
        ],
    );
    let submit_stdout = String::from_utf8_lossy(&submit.stdout);
    let submit_stderr = String::from_utf8_lossy(&submit.stderr);
    assert!(
        submit.status.success(),
        "sbatch failed: stdout={submit_stdout} stderr={submit_stderr}"
    );
    assert!(
        !submit_stderr.contains("ignoring --wckey"),
        "unexpected ignored-option warning: {submit_stderr}"
    );

    // 3. Submit a second job using --bbf file directives.
    let bb_file = site.path("job.bb");
    std::fs::write(&bb_file, "#DW jobdw capacity=2G type=scratch\n").unwrap();
    let bb_arg = format!("--bbf={}", bb_file.display());
    let bbf_submit = site.run(
        "sbatch",
        &["--wckey=proj-alpha", &bb_arg, "--wait", "--wrap=true"],
    );
    let bbf_stderr = String::from_utf8_lossy(&bbf_submit.stderr);
    assert!(
        bbf_submit.status.success(),
        "sbatch --bbf failed: stderr={bbf_stderr}"
    );
    assert!(!bbf_stderr.contains("ignoring --wckey"));

    // 4. Verify scontrol show bbstat reports the configured pool and completed claims.
    let bbstat = site.text("scontrol", &["show", "bbstat"]);
    assert!(
        bbstat.contains("Name=default") && bbstat.contains("TotalSpace=1024G"),
        "missing default pool in bbstat:\n{bbstat}"
    );
    assert!(
        bbstat.contains("State=Released"),
        "missing completed BB claim in bbstat:\n{bbstat}"
    );

    // 5. Verify sacct renders WCKey and supports --wckeys filtering.
    let sacct_all = site.text("sacct", &["--format=JobID,WCKey", "--noheader", "-P"]);
    assert!(
        sacct_all.contains("|proj-alpha"),
        "expected proj-alpha in sacct output:\n{sacct_all}"
    );
    let sacct_match = site.text(
        "sacct",
        &[
            "--wckeys=proj-alpha",
            "--format=JobID,WCKey",
            "--noheader",
            "-P",
        ],
    );
    assert!(
        sacct_match.contains("|proj-alpha"),
        "expected --wckeys=proj-alpha match:\n{sacct_match}"
    );
    let sacct_miss = site.text(
        "sacct",
        &[
            "--wckeys=other-proj",
            "--format=JobID,WCKey",
            "--noheader",
            "-P",
        ],
    );
    assert!(
        !sacct_miss.contains("proj-alpha"),
        "unexpected match for --wckeys=other-proj:\n{sacct_miss}"
    );

    // 6. Verify sreport wckey report includes proj-alpha usage.
    let report = site.text(
        "sreport",
        &["job", "SizesByWckey", "--noheader", "-P", "-t", "Seconds"],
    );
    assert!(
        report.contains("proj-alpha"),
        "expected proj-alpha in sreport output:\n{report}"
    );

    // 7. Restart purr daemon on the same state-dir and verify WAL recovery.
    site.signal(daemon, Signal::TERM);
    site.reap(daemon);
    let _restarted = site.start("daemon", "a", &[]);

    let sacct_after = site.text("sacct", &["--format=JobID,WCKey", "--noheader", "-P"]);
    assert!(
        sacct_after.contains("|proj-alpha"),
        "WCKey missing from sacct after restart:\n{sacct_after}"
    );
    let bbstat_after = site.text("scontrol", &["show", "bbstat"]);
    assert!(
        bbstat_after.contains("Name=default") && bbstat_after.contains("State=Released"),
        "bbstat state did not survive restart:\n{bbstat_after}"
    );
    let report_after = site.text(
        "sreport",
        &["job", "SizesByWckey", "--noheader", "-P", "-t", "Seconds"],
    );
    assert!(
        report_after.contains("proj-alpha"),
        "WckeyBook usage did not survive restart:\n{report_after}"
    );
}
