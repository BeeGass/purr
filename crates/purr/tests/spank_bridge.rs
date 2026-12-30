//! Integration tests for the out-of-process 5-phase SPANK bridge and `plugstack.conf` parser.

use std::error::Error;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use purr_plugin::spank_bridge::{
    SpankContext, SpankError, SpankOptionSpec, SpankOptionTable, SpankPhase, SpankRequirement,
    SpankRunnerConfig, SpankStack,
};

fn write_script(dir: &Path, name: &str, body: &str) -> Result<std::path::PathBuf, Box<dyn Error>> {
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n"))?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
    Ok(path)
}

#[test]
fn five_phases_and_spank_options_pass_context_and_collect_directives() -> Result<(), Box<dyn Error>>
{
    let dir = tempfile::tempdir()?;
    let plugin = write_script(
        dir.path(),
        "spank_trace.sh",
        r#"
set -eu
stdin_data=$(cat)
printf 'NOTE phase=%s job=%s step=%s uid=%s opt=%s\n' \
    "$PURR_SPANK_PHASE" "$PURR_JOB_ID" "$PURR_STEP_ID" "$PURR_UID" "${PURR_SPANK_OPT_SCRATCH_MODE:-unset}"
printf 'ENV SITE_PHASE=%s\n' "$PURR_SPANK_PHASE"
printf 'ENV SITE_ARG0=%s\n' "${1:-none}"
case "$stdin_data" in
    *"PHASE=$PURR_SPANK_PHASE"*) ;;
    *) echo "ABORT missing PHASE in stdin"; exit 0 ;;
esac
"#,
    )?;

    let mut table = SpankOptionTable::new();
    table.register(SpankOptionSpec {
        name: "scratch-mode".to_owned(),
        value_name: Some("MODE".to_owned()),
        help: "Scratch filesystem mode".to_owned(),
    })?;
    table.register(SpankOptionSpec {
        name: "audit-trace".to_owned(),
        value_name: None,
        help: "Enable trace flag".to_owned(),
    })?;

    let cli = vec![
        "--spank-scratch-mode=nvme".to_owned(),
        "--spank-audit-trace".to_owned(),
        "-n2".to_owned(),
        "--".to_owned(),
        "--spank-not-parsed".to_owned(),
    ];
    let (opts, rest) = table.parse_args(&cli)?;
    assert_eq!(opts.get("scratch-mode").map(String::as_str), Some("nvme"));
    assert_eq!(opts.get("audit-trace").map(String::as_str), Some("1"));
    assert_eq!(rest, vec!["-n2", "--", "--spank-not-parsed"]);
    assert!(matches!(
        table.parse_cli_arg("--spank-unknown=1"),
        Err(SpankError::UnknownOption(_))
    ));

    let conf = format!("required {} mode=fast \"quoted val\"\n", plugin.display());
    let stack = SpankStack::parse_str(&conf, Some(dir.path()))?;
    assert_eq!(stack.entries.len(), 1);
    assert_eq!(stack.entries[0].requirement, SpankRequirement::Required);
    assert_eq!(stack.entries[0].args, vec!["mode=fast", "quoted val"]);

    let config = SpankRunnerConfig::default();
    for phase in SpankPhase::ALL {
        let mut ctx = SpankContext::new(phase, 42, 7, 1000, 1000);
        ctx.options = opts.clone();
        if phase == SpankPhase::TaskExit {
            ctx.task_id = Some(0);
            ctx.exit_code = Some(0);
        }
        let report = stack.run_phase(&ctx, &config)?;
        assert_eq!(
            report.env.get("SITE_PHASE").map(String::as_str),
            Some(phase.as_str())
        );
        assert_eq!(
            report.env.get("SITE_ARG0").map(String::as_str),
            Some("mode=fast")
        );
        assert!(
            report
                .notes
                .iter()
                .any(|n| n.contains(&format!("phase={phase} job=42 step=7 uid=1000 opt=nvme")))
        );
    }
    Ok(())
}

#[test]
fn plugstack_include_confinement_rejects_traversal_and_escape() -> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let outside = tempfile::tempdir()?;
    let drop_in = dir.path().join("plugstack.d");
    std::fs::create_dir(&drop_in)?;
    let plugin = write_script(dir.path(), "noop.sh", "echo 'NOTE ok'")?;
    let outside_conf = outside.path().join("escape.conf");
    std::fs::write(&outside_conf, format!("optional {}\n", plugin.display()))?;

    let main_conf = dir.path().join("plugstack.conf");
    std::fs::write(&main_conf, "include plugstack.d/*.conf\n")?;
    std::fs::write(
        drop_in.join("10-site.conf"),
        format!("optional {}\n", plugin.display()),
    )?;
    let stack = SpankStack::load_file(&main_conf)?;
    assert_eq!(stack.entries.len(), 1);

    let traversal = SpankStack::parse_str("include ../escape.conf\n", Some(dir.path()));
    assert!(matches!(traversal, Err(SpankError::PathTraversal(_))));

    let symlink_path = drop_in.join("99-escape.conf");
    std::os::unix::fs::symlink(&outside_conf, &symlink_path)?;
    let escaped = SpankStack::load_file(&main_conf);
    assert!(matches!(escaped, Err(SpankError::PathTraversal(_))));
    Ok(())
}

#[test]
fn unsafe_env_vars_and_nul_bytes_are_rejected_atomically() -> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let ld_preload = write_script(
        dir.path(),
        "ld_preload.sh",
        "echo 'ENV SAFE_BEFORE=1'\necho 'ENV LD_PRELOAD=/tmp/evil.so'\n",
    )?;
    let ld_library = write_script(
        dir.path(),
        "ld_library.sh",
        "echo 'ENV LD_LIBRARY_PATH=/tmp/evil'\n",
    )?;
    let path_hijack = write_script(
        dir.path(),
        "path_hijack.sh",
        "echo 'ENV PATH=/tmp/evil:/usr/bin'\n",
    )?;
    let nul_emit = write_script(dir.path(), "nul_emit.sh", "printf 'ENV BAD=foo\\000bar\\n'")?;

    let ctx = SpankContext::new(SpankPhase::JobProlog, 9, 0, 1000, 1000);
    let config = SpankRunnerConfig::default();

    for script in [&ld_preload, &ld_library, &path_hijack] {
        let stack = SpankStack::parse_str(&format!("required {}\n", script.display()), None)?;
        let err = stack.run_phase(&ctx, &config);
        assert!(
            matches!(err, Err(SpankError::UnsafeEnvVar { .. })),
            "expected UnsafeEnvVar for {}, got {err:?}",
            script.display()
        );
    }

    let opt_stack = SpankStack::parse_str(&format!("optional {}\n", ld_preload.display()), None)?;
    let report = opt_stack.run_phase(&ctx, &config)?;
    assert!(!report.env.contains_key("SAFE_BEFORE"));
    assert!(!report.env.contains_key("LD_PRELOAD"));
    assert_eq!(report.diagnostics.len(), 1);
    assert!(!report.diagnostics[0].fatal);

    let nul_stack = SpankStack::parse_str(&format!("required {}\n", nul_emit.display()), None)?;
    let nul_res = nul_stack.run_phase(&ctx, &config);
    assert!(
        matches!(nul_res, Err(SpankError::Protocol { .. })),
        "expected Protocol error for NUL byte, got {nul_res:?}"
    );
    Ok(())
}

#[test]
fn optional_and_required_failure_timeout_and_sigabrt_isolation() -> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let fail_script = write_script(dir.path(), "fail.sh", "echo 'boom' >&2\nexit 7")?;
    let abort_script = write_script(dir.path(), "abort.sh", "kill -ABRT $$")?;
    let ok_script = write_script(dir.path(), "ok.sh", "echo 'ENV CONTINUED=yes'")?;
    let hung_script = write_script(dir.path(), "hung.sh", "sleep 30")?;

    let ctx = SpankContext::new(SpankPhase::TaskPostFork, 100, 1, 1000, 1000);
    let config = SpankRunnerConfig {
        timeout: Duration::from_millis(250),
        ..SpankRunnerConfig::default()
    };

    // Optional nonzero + SIGABRT log notices while subsequent plugins still succeed.
    let conf = format!(
        "optional {}\noptional {}\nrequired {}\n",
        fail_script.display(),
        abort_script.display(),
        ok_script.display()
    );
    let stack = SpankStack::parse_str(&conf, Some(dir.path()))?;
    let report = stack.run_phase(&ctx, &config)?;
    assert_eq!(report.env.get("CONTINUED").map(String::as_str), Some("yes"));
    assert_eq!(report.diagnostics.len(), 2);
    assert!(report.diagnostics.iter().all(|d| !d.fatal));
    assert!(report.notes.iter().any(|n| n.contains("exited 7")));
    assert!(report.notes.iter().any(|n| n.contains("signal")));

    // Required SIGABRT fails cleanly without crashing the caller.
    let req_abort = SpankStack::parse_str(&format!("required {}\n", abort_script.display()), None)?;
    match req_abort.run_phase(&ctx, &config) {
        Err(SpankError::Crashed(failure)) => assert_eq!(failure.status, 6),
        other => return Err(format!("expected Crashed(6), got {other:?}").into()),
    }

    // Hung plugin hits wall-clock timeout, receives SIGKILL, and returns promptly.
    let req_hung = SpankStack::parse_str(&format!("required {}\n", hung_script.display()), None)?;
    let started = Instant::now();
    let result = req_hung.run_phase(&ctx, &config);
    let elapsed = started.elapsed();
    assert!(matches!(result, Err(SpankError::Timeout { .. })));
    assert!(
        elapsed < Duration::from_secs(5),
        "timed-out plugin took too long to kill and reap: {elapsed:?}"
    );
    Ok(())
}
