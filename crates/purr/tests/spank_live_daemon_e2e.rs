//! End-to-end tests for live `plugstack.conf` 5-phase out-of-process SPANK hooks across CLI,
//! `purr-daemon`, and the node shepherd.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![cfg(target_os = "linux")]

mod common;

use std::os::unix::fs::PermissionsExt as _;
use std::time::{Duration, Instant};

use common::{Site, until};

fn phases_for_job(log_text: &str, job_id: &str) -> Vec<String> {
    let prefix = format!("{job_id}:");
    log_text
        .lines()
        .filter_map(|line| line.strip_prefix(&prefix).map(str::to_owned))
        .collect()
}

#[test]
fn spank_live_daemon_5phase_options_isolation_and_recovery() {
    let mut site = Site::one_node("");
    let phases_log = site.path("phases.log");
    let req_script = site.script(
        "spank_req.sh",
        &format!(
            "export PATH=/usr/bin:/bin\n\
             cat >/dev/null\n\
             tag=\"${{PURR_SPANK_OPT_SITE_TAG:-unset}}\"\n\
             if [ \"$tag\" = \"fail-req\" ] && [ \"$PURR_SPANK_PHASE\" = \"job_prolog\" ]; then\n\
               printf 'ABORT required plugin refused job\\n'\n\
               exit 0\n\
             fi\n\
             printf '%s:%s:%s\\n' \"$PURR_JOB_ID\" \"$PURR_SPANK_PHASE\" \"$tag\" >> '{}'\n\
             printf 'ENV SITE_SEEN_TAG=%s\\n' \"$tag\"\n\
             printf 'ENV SITE_P_%s=1\\n' \"$PURR_SPANK_PHASE\"\n\
             printf 'NOTE ok:%s\\n' \"$PURR_SPANK_PHASE\"\n",
            phases_log.display()
        ),
    );
    let opt_script = site.script(
        "spank_opt.sh",
        "export PATH=/usr/bin:/bin\n\
         cat >/dev/null\n\
         fault=\"${PURR_SPANK_OPT_OPT_FAULT:-none}\"\n\
         if [ \"$fault\" = \"hang\" ]; then\n\
           exec sleep 30\n\
         fi\n\
         if [ \"$fault\" = \"crash\" ]; then\n\
           kill -SEGV $$\n\
         fi\n\
         printf 'ENV SITE_OPT_OK=1\\n'\n",
    );

    let run_dir = site.path("a/run");
    std::fs::create_dir_all(&run_dir).unwrap();
    std::fs::set_permissions(&run_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let plugstack = run_dir.join("plugstack.conf");
    std::fs::write(
        &plugstack,
        format!(
            "# spank-timeout-ms 400\n\
             required {req_script} opt=site-tag:TAG\n\
             optional {opt_script} opt=opt-fault:MODE\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&plugstack, std::fs::Permissions::from_mode(0o600)).unwrap();

    site.start("daemon", "a", &[]);

    // 1. Live `srun` forwards `--spank-*` option, propagates mutated env vars from all start
    //    phases, and records all 5 phases in canonical order.
    let srun_out = site.text(
        "srun",
        &[
            "--spank-site-tag=alpha",
            "--",
            "sh",
            "-c",
            "printf '%s|%s|%s|%s|%s|%s\\n' \"$SLURM_JOB_ID\" \"$SITE_SEEN_TAG\" \"$SITE_P_job_prolog\" \"$SITE_P_task_init\" \"$SITE_P_task_post_fork\" \"$SITE_OPT_OK\"",
        ],
    );
    let fields: Vec<&str> = srun_out.trim().split('|').collect();
    assert_eq!(fields.len(), 6, "unexpected srun output: {srun_out:?}");
    let srun_job = fields[0];
    assert_eq!(&fields[1..], ["alpha", "1", "1", "1", "1"]);

    let expected_srun = [
        "job_prolog:alpha",
        "task_init:alpha",
        "task_post_fork:alpha",
        "task_exit:alpha",
        "job_epilog:alpha",
    ];
    until("all 5 srun SPANK phases recorded", || {
        let text = std::fs::read_to_string(&phases_log).ok()?;
        (phases_for_job(&text, srun_job) == expected_srun).then_some(())
    });

    // 2. Live `sbatch --wait` with a hanging optional plugin kills it after the 400ms deadline,
    //    completes the job with mutated env vars, and records all 5 phases.
    let batch_out = site.path("batch.out");
    let started = Instant::now();
    let batch_job = site
        .text(
            "sbatch",
            &[
                "--parsable",
                "--wait",
                "--spank-site-tag=beta",
                "--spank-opt-fault=hang",
                "-o",
                &batch_out.display().to_string(),
                "--wrap",
                "printf '%s|%s|%s|%s\\n' \"$SITE_SEEN_TAG\" \"$SITE_P_job_prolog\" \"$SITE_P_task_init\" \"$SITE_P_task_post_fork\"",
            ],
        )
        .trim()
        .to_owned();
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "hanging optional SPANK plugin was not killed promptly: {:?}",
        started.elapsed()
    );
    let out_text = std::fs::read_to_string(&batch_out).unwrap();
    assert_eq!(out_text, "beta|1|1|1\n");

    let expected_batch = [
        "job_prolog:beta",
        "task_init:beta",
        "task_post_fork:beta",
        "task_exit:beta",
        "job_epilog:beta",
    ];
    until("all 5 sbatch SPANK phases recorded", || {
        let text = std::fs::read_to_string(&phases_log).ok()?;
        (phases_for_job(&text, &batch_job) == expected_batch).then_some(())
    });

    // 3. Crashing (SIGSEGV) optional plugin is isolated and the task still succeeds.
    let crash_out = site.text(
        "srun",
        &[
            "--spank-site-tag=gamma",
            "--spank-opt-fault=crash",
            "--",
            "sh",
            "-c",
            "printf '%s\\n' \"$SITE_SEEN_TAG\"",
        ],
    );
    assert_eq!(crash_out, "gamma\n");

    // 4. Failing required plugin aborts the job cleanly while `purr daemon` remains healthy for
    //    subsequent jobs.
    let failed = site.run(
        "srun",
        &[
            "--spank-site-tag=fail-req",
            "--",
            "sh",
            "-c",
            "echo should-not-run",
        ],
    );
    assert!(!failed.status.success(), "expected required plugin abort");
    assert!(
        !String::from_utf8_lossy(&failed.stdout).contains("should-not-run"),
        "task ran despite required plugin abort: {failed:?}"
    );

    let healthy = site.text(
        "srun",
        &[
            "--spank-site-tag=after-fail",
            "--",
            "sh",
            "-c",
            "printf 'healthy:%s\\n' \"$SITE_SEEN_TAG\"",
        ],
    );
    assert_eq!(healthy, "healthy:after-fail\n");
}
