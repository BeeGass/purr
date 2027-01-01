//! Import a Slurm accounting export offline, then read it through a private controller.

#![cfg(target_os = "linux")]

mod common;

use std::fs;

use common::{Site, hostname};

#[test]
fn offline_import_preserves_steps_and_log_paths_once() -> std::io::Result<()> {
    let mut site = Site::one_node("");
    let work = site.path("old-work");
    fs::create_dir(&work)?;
    fs::write(work.join("result-777.out"), "saved output\n")?;
    fs::write(work.join("result-777.err"), "saved diagnostic\n")?;
    let uid = rustix::process::getuid().as_raw();
    let node = hostname();
    let cwd = work.display();
    let export = format!(
        "JobIDRaw|JobName|UID|State|ExitCode|Start|End|MaxRSS|Partition|NodeList|ReqMem|WorkDir|StdOut|StdErr\n\
         777|analysis|{uid}|COMPLETED|0:0|1700000000|1700000060||main|{node}|8G|{cwd}|result-%j.out|result-%j.err\n\
         777.batch|batch|{uid}|COMPLETED|0:0|1700000000|1700000060|4G||||||\n\
         777.0|solve|{uid}|COMPLETED|0:0|1700000010|1700000050|2G||||||\n\
         778|waiting|{uid}|PENDING|0:0|Unknown|Unknown||main|None assigned|8G|||\n"
    );
    fs::write(site.path("jobs.psv"), export)?;

    let import = ["--state-dir", "a/state", "--sacct", "jobs.psv"];
    assert_eq!(
        site.text("import-slurm", &import),
        "imported 1 job(s) and 2 step(s) (0 already present, 1 non-final skipped; max job id 778)\n"
    );
    assert_eq!(
        site.text("import-slurm", &import),
        "imported 0 job(s) and 0 step(s) (1 already present, 1 non-final skipped; max job id 778)\n"
    );

    site.start("daemon", "a", &[]);
    let locked = site.run("import-slurm", &import);
    assert!(!locked.status.success(), "{locked:?}");
    let error = String::from_utf8_lossy(&locked.stderr);
    assert!(error.contains("in use by another controller"), "{error}");

    // Ask for duplicates so a repeated import cannot hide behind sacct's default filtering.
    let rows = site.text(
        "sacct",
        &[
            "-nPD",
            "-S",
            "2023-01-01",
            "-o",
            "JobID,JobName,State,MaxRSS",
        ],
    );
    assert_eq!(
        rows,
        "777|analysis|COMPLETED|\n\
         777.batch|batch|COMPLETED|4G\n\
         777.0|solve|COMPLETED|2G\n"
    );
    assert_eq!(site.text("squeue", &["-h"]), "");
    assert_eq!(site.text("purr", &["logs", "777"]), "saved output\n");
    assert_eq!(
        site.text("purr", &["logs", "-e", "777"]),
        "saved diagnostic\n"
    );

    let history = site.text("purr", &["history", "-S", "2023-01-01"]);
    let mut jobs = history.lines().skip(1);
    let job = jobs.next().unwrap_or_default();
    assert_eq!(
        job.split_whitespace().take(3).collect::<Vec<_>>(),
        ["777", "analysis", "COMPLETED"],
        "{history}"
    );
    assert!(job.contains("4G of 8G"), "{history}");
    assert!(jobs.next().is_none(), "{history}");
    Ok(())
}
