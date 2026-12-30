//! Out-of-process 5-phase SPANK hook execution for the node shepherd.
//!
//! When no `plugstack.conf` is configured or present, all entry points return immediately with
//! zero extra spawns or file reads. When present, plugins execute through
//! [`purr_plugin::spank_bridge::SpankStack::run_phase`] with cleared environments, trust checks,
//! process-group `SIGKILL` deadlines, and `required` vs `optional` isolation semantics.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use purr_core::job::StepId;
use purr_core::plugin::OPTION_PREFIX;
use purr_plugin::spank_bridge::{
    DEFAULT_TIMEOUT, MAX_CONFIG_BYTES, MAX_OPTION_NAME_BYTES, MAX_OPTION_VALUE_BYTES, MAX_OPTIONS,
    SPANK_OPT_ENV_PREFIX, SpankContext, SpankPhase, SpankRunnerConfig, SpankStack,
};
use purr_plugin::trust;

use super::Changes;
use crate::env::Env;
use crate::shepherd::step::Step;
use crate::shepherd::{Shepherd, log, shorten};

/// Compatibility prefix exported by the CLI alongside `PURR_SPANK_OPT_`.
const SPANK_ALIAS_PREFIX: &str = "SPANK_";
/// Prefix used by `purr_core::plugin::option_variable` for `--spank-*` options.
const PURR_OPT_SPANK_PREFIX: &str = "PURR_OPT_SPANK_";
/// Minimum configurable plugin timeout in milliseconds.
const MIN_TIMEOUT_MS: u64 = 50;
/// Maximum configurable plugin timeout in milliseconds.
const MAX_TIMEOUT_MS: u64 = 60_000;

/// Loaded `plugstack.conf` stack and runner configuration for one lifecycle invocation.
#[derive(Clone, Debug)]
pub(super) struct SpankStackHandle {
    pub(super) stack: SpankStack,
    pub(super) config: SpankRunnerConfig,
}

/// Resolves `plugstack.conf` using the same precedence as the CLI.
///
/// Lookup order:
/// 1. `purr_spank_conf` (`$PURR_PLUGSTACK_CONF`), if non-empty.
/// 2. `slurm_spank_conf` (`$SLURM_SPANK_CONF`), if non-empty.
/// 3. `<dirname(slurm_conf)>/plugstack.conf`, if it exists as a regular file.
/// 4. `<run_dir>/plugstack.conf`, if it exists as a regular file.
#[must_use]
pub(super) fn discover_path(
    run_dir: &Path,
    purr_spank_conf: Option<&Path>,
    slurm_spank_conf: Option<&Path>,
    slurm_conf: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(path) = purr_spank_conf.filter(|p| !p.as_os_str().is_empty()) {
        return Some(path.to_path_buf());
    }
    if let Some(path) = slurm_spank_conf.filter(|p| !p.as_os_str().is_empty()) {
        return Some(path.to_path_buf());
    }
    if let Some(dir) = slurm_conf.and_then(Path::parent) {
        let candidate = dir.join("plugstack.conf");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    let candidate = run_dir.join("plugstack.conf");
    candidate.is_file().then_some(candidate)
}

/// Discovers and loads `plugstack.conf` for the shepherd, returning `Ok(None)` immediately when
/// none exists (zero spawns or config reads on the fast path).
///
/// # Errors
/// Returns an `io::Error` if an active `plugstack.conf` fails trust checks, parsing, or
/// timeout validation.
pub(super) fn load_default(run_dir: &Path) -> io::Result<Option<SpankStackHandle>> {
    let purr_conf = std::env::var_os("PURR_PLUGSTACK_CONF").map(PathBuf::from);
    let slurm_spank = std::env::var_os("SLURM_SPANK_CONF").map(PathBuf::from);
    let slurm_conf = std::env::var_os("SLURM_CONF").map(PathBuf::from);
    let Some(path) = discover_path(
        run_dir,
        purr_conf.as_deref(),
        slurm_spank.as_deref(),
        slurm_conf.as_deref(),
    ) else {
        return Ok(None);
    };
    let euid = rustix::process::geteuid().as_raw();
    let egid = rustix::process::getegid().as_raw();
    let owners = if euid == 0 { vec![0] } else { vec![0, euid] };
    let groups = [0, egid];
    load_file(&path, &owners, &groups).map(Some)
}

/// Loads `plugstack.conf` from `path` with explicit ownership trust policy.
///
/// # Errors
/// Returns an `io::Error` if trust verification, file reading, stack parsing, or timeout
/// directive parsing fails.
pub(super) fn load_file(
    path: &Path,
    owners: &[u32],
    groups: &[u32],
) -> io::Result<SpankStackHandle> {
    trust::check(path, owners, groups).map_err(io::Error::other)?;
    let stack = SpankStack::load_file(path).map_err(io::Error::other)?;
    let timeout = resolve_timeout(path)?;
    let config = SpankRunnerConfig {
        timeout,
        allow_privileged_env: false,
        allowed_owners: Some(owners.to_vec()),
        ..SpankRunnerConfig::default()
    };
    Ok(SpankStackHandle { stack, config })
}

fn resolve_timeout(path: &Path) -> io::Result<Duration> {
    if let Some(raw) = std::env::var_os("PURR_SPANK_TIMEOUT_MS") {
        let text = raw.to_string_lossy();
        return parse_timeout_ms(text.trim());
    }
    let text = read_bounded_utf8(path, MAX_CONFIG_BYTES)?;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(val) = trimmed.strip_prefix("# spank-timeout-ms ") {
            return parse_timeout_ms(val.trim());
        }
    }
    Ok(DEFAULT_TIMEOUT)
}

fn parse_timeout_ms(raw: &str) -> io::Result<Duration> {
    let millis = raw
        .parse::<u64>()
        .map_err(|_| io::Error::other(format!("invalid SPANK timeout '{raw}'")))?;
    if !(MIN_TIMEOUT_MS..=MAX_TIMEOUT_MS).contains(&millis) {
        return Err(io::Error::other(format!(
            "SPANK timeout {millis}ms outside allowed range {MIN_TIMEOUT_MS}..={MAX_TIMEOUT_MS}"
        )));
    }
    Ok(Duration::from_millis(millis))
}

fn read_bounded_utf8(path: &Path, limit: usize) -> io::Result<String> {
    let file = File::open(path)?;
    let mut bytes = Vec::with_capacity(limit.min(8192));
    file.take(limit.saturating_add(1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(io::Error::other(format!(
            "{}: file exceeds {limit} bytes",
            path.display()
        )));
    }
    String::from_utf8(bytes).map_err(|_| io::Error::other("plugstack.conf is not valid UTF-8"))
}

/// Extracts validated `--spank-*` option values from a NUL-delimited environment block.
///
/// Precedence (lowest to highest): `SPANK_*`, `PURR_OPT_SPANK_*`, `PURR_SPANK_OPT_*`.
#[must_use]
pub(super) fn extract_options_from_env(block: &[u8]) -> BTreeMap<String, String> {
    let mut alias_opts = BTreeMap::new();
    let mut purr_opts = BTreeMap::new();
    let mut canonical_opts = BTreeMap::new();
    for entry in block.split(|&b| b == 0) {
        let Some(eq) = entry.iter().position(|&b| b == b'=') else {
            continue;
        };
        let (Ok(key), Ok(val)) = (
            std::str::from_utf8(&entry[..eq]),
            std::str::from_utf8(&entry[eq + 1..]),
        ) else {
            continue;
        };
        if let Some(suffix) = key.strip_prefix(SPANK_OPT_ENV_PREFIX) {
            insert_valid_option(&mut canonical_opts, suffix, val);
        } else if let Some(suffix) = key.strip_prefix(PURR_OPT_SPANK_PREFIX) {
            insert_valid_option(&mut purr_opts, suffix, val);
        } else if key.starts_with(OPTION_PREFIX) {
            // Non-SPANK PURR_OPT_* variables belong to native purr plugins.
        } else if let Some(suffix) = key.strip_prefix(SPANK_ALIAS_PREFIX) {
            insert_valid_option(&mut alias_opts, suffix, val);
        }
    }
    let mut merged = BTreeMap::new();
    for source in [alias_opts, purr_opts, canonical_opts] {
        for (name, val) in source {
            if merged.len() >= MAX_OPTIONS && !merged.contains_key(&name) {
                break;
            }
            merged.insert(name, val);
        }
    }
    merged
}

fn insert_valid_option(out: &mut BTreeMap<String, String>, raw_suffix: &str, value: &str) {
    if raw_suffix.is_empty()
        || raw_suffix.len() > MAX_OPTION_NAME_BYTES
        || value.len() > MAX_OPTION_VALUE_BYTES
        || value.contains(['\0', '\r', '\n'])
        || out.len() >= MAX_OPTIONS
    {
        return;
    }
    let name: String = raw_suffix
        .chars()
        .map(|ch| {
            if ch == '_' {
                '-'
            } else {
                ch.to_ascii_lowercase()
            }
        })
        .collect();
    let mut bytes = name.bytes();
    let first_ok = bytes
        .next()
        .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    let rest_ok =
        bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'));
    if first_ok && rest_ok {
        out.insert(name, value.to_owned());
    }
}

/// Applies `changes` directly to a NUL-delimited environment block (`NAME=value\0...`).
pub(super) fn merge_env_block(block: &mut Vec<u8>, changes: &Changes) {
    if changes.is_empty() {
        return;
    }
    let mut env = Env::from_block(block);
    for (name, value) in changes {
        match value {
            Some(val) => env.set(name, val),
            None => env.unset(name),
        }
    }
    let (strings, []) = env.strings([]);
    let mut rebuilt = Vec::with_capacity(
        strings
            .iter()
            .map(|entry| entry.as_bytes_with_nul().len())
            .sum(),
    );
    for entry in strings {
        rebuilt.extend_from_slice(entry.as_bytes_with_nul());
    }
    *block = rebuilt;
}

/// Executes `phases` sequentially with `handle`, logging notices and returning aggregated env
/// mutations.
///
/// # Errors
/// Returns an `io::Error` if any required plugin fails, crashes, times out, violates the
/// protocol, emits an unsafe environment variable, or sends `ABORT`.
pub(super) fn run_phases(
    handle: &SpankStackHandle,
    phases: &[(SpankPhase, Option<u32>, Option<i32>)],
    job_id: u32,
    step_id: u32,
    uid: u32,
    gid: u32,
    options: &BTreeMap<String, String>,
) -> io::Result<Changes> {
    let mut changes = Changes::new();
    for &(phase, task_id, exit_code) in phases {
        let mut ctx = SpankContext::new(phase, job_id, step_id, uid, gid);
        ctx.task_id = task_id;
        ctx.exit_code = exit_code;
        ctx.options.clone_from(options);
        let report = handle
            .stack
            .run_phase(&ctx, &handle.config)
            .map_err(|err| io::Error::other(shorten(err.to_string())))?;
        for note in report.notes {
            log(format!("spank {phase}: {}", shorten(note)));
        }
        for (key, value) in report.env {
            changes.push((key, Some(value)));
        }
    }
    Ok(changes)
}

fn step_number(id: StepId) -> u32 {
    match id {
        StepId::Batch => 0,
        StepId::Num(n) => n,
    }
}

impl Shepherd {
    /// Runs the startup SPANK phases before tasks launch, folding returned `ENV` mutations into
    /// both `self.plugin_env` and `self.order.launch.env` so batch and interactive `srun` jobs
    /// observe them even when no native `purr.conf` plugins are configured.
    ///
    /// # Errors
    /// Returns an `io::Error` if a `plugstack.conf` fails validation or a `required` plugin
    /// aborts or fails.
    pub(in crate::shepherd) fn spank_start_job(&mut self) -> io::Result<()> {
        let Some(handle) = load_default(&self.order.run_dir)? else {
            return Ok(());
        };
        let options = extract_options_from_env(&self.order.launch.env);
        let spec = &self.info.spec;
        let phases: &[(SpankPhase, Option<u32>, Option<i32>)] =
            if self.order.params.plugins.is_empty() {
                &[
                    (SpankPhase::JobProlog, None, None),
                    (SpankPhase::TaskInit, Some(0), None),
                    (SpankPhase::TaskPostFork, Some(0), None),
                ]
            } else {
                &[(SpankPhase::JobProlog, None, None)]
            };
        let changes = run_phases(
            &handle,
            phases,
            self.info.run.job.0,
            0,
            spec.cred.uid,
            spec.cred.gid,
            &options,
        )?;
        merge_env_block(&mut self.order.launch.env, &changes);
        self.plugin_env.extend(changes);
        Ok(())
    }

    /// Runs `TaskInit` and `TaskPostFork` for one task when native `task_hooks` executes.
    ///
    /// # Errors
    /// Returns an `io::Error` if a `plugstack.conf` fails validation or a `required` plugin
    /// aborts or fails.
    pub(in crate::shepherd) fn spank_task_start(
        &self,
        step: &Step,
        rank: u32,
        env: &mut Env,
    ) -> io::Result<()> {
        let Some(handle) = load_default(&self.order.run_dir)? else {
            return Ok(());
        };
        let mut options = extract_options_from_env(&self.order.launch.env);
        options.extend(extract_options_from_env(&step.plan.env));
        let spec = &self.info.spec;
        let phases = [
            (SpankPhase::TaskInit, Some(rank), None),
            (SpankPhase::TaskPostFork, Some(rank), None),
        ];
        let changes = run_phases(
            &handle,
            &phases,
            self.info.run.job.0,
            step_number(step.plan.id),
            spec.cred.uid,
            spec.cred.gid,
            &options,
        )?;
        for (name, value) in changes {
            match value {
                Some(val) => env.set(&name, val),
                None => env.unset(&name),
            }
        }
        Ok(())
    }

    /// Runs `TaskExit` and `JobEpilog` after tasks finish. Both phases execute even if
    /// `TaskExit` reports a failure from a required plugin so epilog cleanup still runs.
    ///
    /// # Errors
    /// Returns the first `io::Error` reported by `TaskExit` or `JobEpilog`.
    pub(in crate::shepherd) fn spank_end_job(&self) -> io::Result<()> {
        let Some(handle) = load_default(&self.order.run_dir)? else {
            return Ok(());
        };
        let options = extract_options_from_env(&self.order.launch.env);
        let spec = &self.info.spec;
        let exit_code = if self.exit.signal != 0 {
            128 + i32::from(self.exit.signal)
        } else {
            i32::from(self.exit.code)
        };
        let mut first_error = None;
        for (phase, task_id) in [
            (SpankPhase::TaskExit, Some(0)),
            (SpankPhase::JobEpilog, None),
        ] {
            if let Err(err) = run_phases(
                &handle,
                &[(phase, task_id, Some(exit_code))],
                self.info.run.job.0,
                0,
                spec.cred.uid,
                spec.cred.gid,
                &options,
            ) {
                first_error.get_or_insert(err);
            }
        }
        first_error.map_or(Ok(()), Err)
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    fn write_exec(dir: &Path, name: &str, body: &str) -> Result<PathBuf, Box<dyn Error>> {
        let path = dir.join(name);
        std::fs::write(
            &path,
            format!("#!/bin/sh\nexport PATH=/usr/bin:/bin\n{body}\n"),
        )?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
        Ok(path)
    }

    #[test]
    fn shepherd_5phase_spank_hooks_wired() -> Result<(), Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let log_file = dir.path().join("phases.log");
        let req_plugin = write_exec(
            dir.path(),
            "req.sh",
            &format!(
                "cat >/dev/null\n\
                 printf '%s:%s\\n' \"$PURR_SPANK_PHASE\" \"${{PURR_SPANK_OPT_MODE:-unset}}\" >> '{}'\n\
                 if [ \"${{PURR_SPANK_OPT_MODE:-}}\" = \"fail-req\" ] && [ \"$PURR_SPANK_PHASE\" = \"job_prolog\" ]; then\n\
                   echo 'ABORT refused by required plugin'\n\
                   exit 0\n\
                 fi\n\
                 printf 'ENV SITE_SEEN_%s=1\\n' \"$PURR_SPANK_PHASE\"\n\
                 printf 'ENV SITE_MODE=%s\\n' \"${{PURR_SPANK_OPT_MODE:-unset}}\"\n\
                 printf 'NOTE ok:%s\\n' \"$PURR_SPANK_PHASE\"\n",
                log_file.display()
            ),
        )?;
        let opt_hang = write_exec(
            dir.path(),
            "opt_hang.sh",
            "cat >/dev/null\nif [ \"${PURR_SPANK_OPT_FAULT:-}\" = \"hang\" ]; then exec sleep 30; fi\nif [ \"${PURR_SPANK_OPT_FAULT:-}\" = \"crash\" ]; then kill -SEGV $$; fi\necho 'ENV SITE_OPT_RAN=1'\n",
        )?;

        let run_dir = dir.path().join("run");
        std::fs::create_dir(&run_dir)?;
        let missing = run_dir.join("plugstack.conf");
        assert_eq!(
            discover_path(&run_dir, None, None, Some(&dir.path().join("slurm.conf"))),
            None
        );
        std::fs::write(
            &missing,
            format!(
                "# spank-timeout-ms 250\nrequired {}\noptional {}\n",
                req_plugin.display(),
                opt_hang.display()
            ),
        )?;
        assert_eq!(
            discover_path(&run_dir, None, None, None),
            Some(missing.clone())
        );

        let euid = rustix::process::geteuid().as_raw();
        let egid = rustix::process::getegid().as_raw();
        let owners = [0, euid];
        let groups = [0, egid];
        let handle = load_file(&missing, &owners, &groups)?;
        assert_eq!(handle.config.timeout, Duration::from_millis(250));

        let mut env_block =
            b"SPANK_MODE=from-alias\0PURR_SPANK_OPT_MODE=fast\0PURR_SPANK_OPT_FAULT=hang\0PURR_OPT_NATIVE=ignored\0"
                .to_vec();
        let options = extract_options_from_env(&env_block);
        assert_eq!(options.get("mode").map(String::as_str), Some("fast"));
        assert_eq!(options.get("fault").map(String::as_str), Some("hang"));
        assert!(!options.contains_key("native"));

        let start_changes = run_phases(
            &handle,
            &[
                (SpankPhase::JobProlog, None, None),
                (SpankPhase::TaskInit, Some(0), None),
                (SpankPhase::TaskPostFork, Some(0), None),
            ],
            77,
            0,
            euid,
            egid,
            &options,
        )?;
        merge_env_block(&mut env_block, &start_changes);
        let merged = Env::from_block(&env_block);
        assert_eq!(merged.get("SITE_MODE"), Some(&b"fast"[..]));
        assert_eq!(merged.get("SITE_SEEN_job_prolog"), Some(&b"1"[..]));
        assert_eq!(merged.get("SITE_SEEN_task_init"), Some(&b"1"[..]));
        assert_eq!(merged.get("SITE_SEEN_task_post_fork"), Some(&b"1"[..]));

        let mut crash_options = options.clone();
        crash_options.insert("fault".to_owned(), "crash".to_owned());
        run_phases(
            &handle,
            &[
                (SpankPhase::TaskExit, Some(0), Some(0)),
                (SpankPhase::JobEpilog, None, Some(0)),
            ],
            77,
            0,
            euid,
            egid,
            &crash_options,
        )?;

        let recorded = std::fs::read_to_string(&log_file)?;
        let lines: Vec<&str> = recorded.lines().collect();
        assert_eq!(
            lines,
            [
                "job_prolog:fast",
                "task_init:fast",
                "task_post_fork:fast",
                "task_exit:fast",
                "job_epilog:fast",
            ]
        );

        let mut fail_options = BTreeMap::new();
        fail_options.insert("mode".to_owned(), "fail-req".to_owned());
        let aborted = run_phases(
            &handle,
            &[(SpankPhase::JobProlog, None, None)],
            78,
            0,
            euid,
            egid,
            &fail_options,
        );
        assert!(aborted.is_err());

        Ok(())
    }
}
