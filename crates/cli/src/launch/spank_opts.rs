//! Discovery and option conversion for `plugstack.conf` SPANK plugin options.
//!
//! Discovers `plugstack.conf` from `$PURR_PLUGSTACK_CONF`, `$SLURM_SPANK_CONF`,
//! `<dirname($SLURM_CONF)>/plugstack.conf`, or `<run_dir>/plugstack.conf`, parses
//! declarative `opt=<name>[:<VALUE>]` arguments, `# spank-opt <name>[:<VALUE>]` comments,
//! and explicit `--options-json` probes into [`PluginOption`] entries, and maps both
//! `--spank-<name>` and non-builtin `--<name>` values into `PURR_SPANK_OPT_<OPT>` and
//! `SPANK_<OPT>` environment variables.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use purr_core::plugin::PluginOption;
use purr_plugin::Value;
use purr_plugin::spank_bridge::{
    MAX_CONFIG_BYTES, MAX_OPTION_NAME_BYTES, MAX_RESPONSE_BYTES, SpankOptionSpec, SpankOptionTable,
    SpankStack,
};
use purr_plugin::trust;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{OFlags, fcntl_setfl};
use rustix::io::Errno;
use rustix::process::{Pid, Signal, kill_process, kill_process_group};

/// Prefix for the Slurm-style SPANK option environment variable alias (`SPANK_<OPT>`).
pub(crate) const SPANK_ALIAS_PREFIX: &str = "SPANK_";

/// Maximum wall-clock duration permitted for an opt-in `--options-json` probe.
const OPTIONS_PROBE_TIMEOUT: Duration = Duration::from_millis(250);

/// One SPANK option discovered from `plugstack.conf` and its exported variable names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DiscoveredSpankOption {
    /// Canonical lowercase option name without the `--spank-` prefix.
    pub(crate) canonical: String,
    /// Validated option specification from `plugstack.conf`.
    pub(crate) spec: SpankOptionSpec,
    /// Canonical bridge environment variable name (`PURR_SPANK_OPT_<OPT>`).
    pub(crate) opt_env: String,
    /// Compatibility alias environment variable name (`SPANK_<OPT>`).
    pub(crate) alias_env: String,
}

/// Declarative options discovered from a validated `plugstack.conf` stack.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LoadedSpankOptions {
    /// Unique discovered SPANK options in registration order.
    pub(crate) options: Vec<DiscoveredSpankOption>,
}

/// Converts a canonical option name such as `site-tag` into `SPANK_SITE_TAG`.
#[must_use]
pub(crate) fn spank_env_var(opt_name: &str) -> String {
    let mut out =
        String::with_capacity(SPANK_ALIAS_PREFIX.len() + opt_name.len().min(MAX_OPTION_NAME_BYTES));
    out.push_str(SPANK_ALIAS_PREFIX);
    for ch in opt_name.chars() {
        if ch == '-' {
            out.push('_');
        } else {
            out.push(ch.to_ascii_uppercase());
        }
    }
    out
}

/// Resolves the `plugstack.conf` path to load, or `None` when none is configured or present.
///
/// Lookup order:
/// 1. `purr_spank_conf` (`$PURR_PLUGSTACK_CONF`), if non-empty.
/// 2. `slurm_spank_conf` (`$SLURM_SPANK_CONF`), if non-empty.
/// 3. `<dirname(slurm_conf)>/plugstack.conf`, if it exists as a regular file.
/// 4. `<run_dir>/plugstack.conf`, if it exists as a regular file.
#[must_use]
pub(crate) fn discover_path(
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

/// Discovers and loads `plugstack.conf` options using the current process environment.
///
/// Returns `Ok(None)` immediately when no `plugstack.conf` is configured or present.
///
/// # Errors
/// Returns a descriptive message if the file fails trust checks, cannot be read, or contains
/// invalid `plugstack.conf` or option declarations.
pub(crate) fn load_default(
    run_dir: &Path,
    owners: &[u32],
    groups: &[u32],
) -> Result<Option<LoadedSpankOptions>, String> {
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
    load_file(&path, Some((owners, groups))).map(Some)
}

/// Loads and validates `plugstack.conf` and extracts its declared SPANK options.
///
/// When `trust_policy` is `Some((owners, groups))`, verifies file ownership and permissions via
/// [`trust::check`] before reading or probing plugins.
///
/// # Errors
/// Returns a descriptive message if trust verification, file reading, stack parsing, option
/// validation, or an opt-in `--options-json` probe fails.
pub(crate) fn load_file(
    path: &Path,
    trust_policy: Option<(&[u32], &[u32])>,
) -> Result<LoadedSpankOptions, String> {
    if let Some((owners, groups)) = trust_policy {
        trust::check(path, owners, groups)?;
    }
    let text = read_bounded_utf8(path, MAX_CONFIG_BYTES)?;
    let stack = SpankStack::load_file(path).map_err(|err| format!("{}: {err}", path.display()))?;
    let options = extract_options(&stack, &text, trust_policy)?;
    Ok(LoadedSpankOptions { options })
}

/// Parses declarative options from in-memory `plugstack.conf` text without filesystem access.
///
/// # Errors
/// Returns a descriptive message if `plugstack.conf` or any option declaration is invalid.
#[cfg(test)]
pub(crate) fn load_str(text: &str, base_dir: Option<&Path>) -> Result<LoadedSpankOptions, String> {
    let stack = SpankStack::parse_str(text, base_dir).map_err(|err| err.to_string())?;
    let options = extract_options(&stack, text, None)?;
    Ok(LoadedSpankOptions { options })
}

/// Converts discovered SPANK options into [`PluginOption`] entries: always `spank-<name>`, plus
/// the unprefixed `<name>` alias (filtered against built-ins by the caller).
#[must_use]
pub(crate) fn to_plugin_options(options: &[DiscoveredSpankOption]) -> Vec<PluginOption> {
    let mut out = Vec::with_capacity(options.len().saturating_mul(2));
    for opt in options {
        out.push(PluginOption {
            name: format!("spank-{}", opt.canonical),
            value: opt.spec.value_name.clone(),
            help: opt.spec.help.clone(),
        });
        out.push(PluginOption {
            name: opt.canonical.clone(),
            value: opt.spec.value_name.clone(),
            help: opt.spec.help.clone(),
        });
    }
    out
}

/// Looks up `PURR_SPANK_OPT_<OPT>` or `SPANK_<OPT>` for a canonical `spank-<name>` CLI option.
#[must_use]
pub(crate) fn fallback_env(
    spank: &[DiscoveredSpankOption],
    option_name: &str,
    var: &impl Fn(&str) -> Option<String>,
) -> Option<String> {
    let canonical = option_name.strip_prefix("spank-")?;
    let opt = spank.iter().find(|entry| entry.canonical == canonical)?;
    var(&opt.opt_env).or_else(|| var(&opt.alias_env))
}

/// Resolves `PURR_SPANK_OPT_<OPT>` and `SPANK_<OPT>` updates from parsed plugin option values.
///
/// Prefers the canonical `--spank-<name>` slot when present, falls back to the unprefixed
/// `--<name>` alias slot, and emits `None` for unset options so stale inherited values are
/// removed from the job or step environment.
#[must_use]
pub(crate) fn resolve_env_updates(
    spank: &[DiscoveredSpankOption],
    loaded_options: &[(&'static str, PluginOption)],
    given: &BTreeMap<u16, String>,
) -> Vec<(String, Option<String>)> {
    let mut updates = Vec::with_capacity(spank.len().saturating_mul(2));
    for opt in spank {
        let prefixed = format!("spank-{}", opt.canonical);
        let value = lookup_given(loaded_options, given, &prefixed)
            .or_else(|| lookup_given(loaded_options, given, &opt.canonical));
        updates.push((opt.opt_env.clone(), value.cloned()));
        updates.push((opt.alias_env.clone(), value.cloned()));
    }
    updates
}

fn lookup_given<'a>(
    loaded_options: &[(&'static str, PluginOption)],
    given: &'a BTreeMap<u16, String>,
    name: &str,
) -> Option<&'a String> {
    let (idx, _) = loaded_options
        .iter()
        .enumerate()
        .find(|(_, (opt_name, _))| *opt_name == name)?;
    let key = u16::try_from(idx).ok()?;
    given.get(&key)
}

/// Parses a JSON array of SPANK option declarations (`[{"name":"...","value":"ARG","help":"..."}]`).
///
/// # Errors
/// Returns a descriptive message if the JSON is malformed or contains invalid option entries.
pub(crate) fn parse_options_json(json: &str) -> Result<Vec<SpankOptionSpec>, String> {
    let value = Value::parse(json).map_err(|err| format!("invalid --options-json: {err}"))?;
    let Value::Arr(items) = value else {
        return Err("--options-json must return a JSON array".to_owned());
    };
    let mut specs = Vec::with_capacity(items.len());
    for item in items {
        let Value::Obj(fields) = item else {
            return Err("--options-json entries must be JSON objects".to_owned());
        };
        let mut name = None;
        let mut value_name = None;
        let mut help = None;
        for (key, val) in fields {
            match (key.as_str(), val) {
                ("name", Value::Str(s)) => name = Some(s),
                ("value", Value::Str(s)) => value_name = Some(s),
                ("value", Value::Null) => value_name = None,
                ("help", Value::Str(s)) => help = Some(s),
                (other, _) => {
                    return Err(format!("invalid --options-json field '{other}'"));
                }
            }
        }
        let Some(name) = name else {
            return Err("--options-json entry missing string field 'name'".to_owned());
        };
        let default_help = format!("SPANK option --spank-{name}");
        specs.push(SpankOptionSpec {
            name,
            value_name,
            help: help.unwrap_or(default_help),
        });
    }
    Ok(specs)
}

fn read_bounded_utf8(path: &Path, limit: usize) -> Result<String, String> {
    let file = File::open(path).map_err(|err| format!("{}: {err}", path.display()))?;
    let mut bytes = Vec::with_capacity(limit.min(8192));
    file.take(limit.saturating_add(1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|err| format!("{}: {err}", path.display()))?;
    if bytes.len() > limit {
        return Err(format!("{}: file exceeds {limit} bytes", path.display()));
    }
    String::from_utf8(bytes).map_err(|_| format!("{}: file is not valid UTF-8", path.display()))
}

fn extract_options(
    stack: &SpankStack,
    text: &str,
    trust_policy: Option<(&[u32], &[u32])>,
) -> Result<Vec<DiscoveredSpankOption>, String> {
    let mut table = SpankOptionTable::new();
    let mut out = Vec::new();
    for spec in parse_comment_options(text)? {
        register_unique(&mut table, &mut out, spec)?;
    }
    for entry in &stack.entries {
        let mut wants_probe = false;
        for arg in &entry.args {
            if let Some(raw) = arg.strip_prefix("opt=") {
                let spec = parse_opt_directive(raw)?;
                register_unique(&mut table, &mut out, spec)?;
            } else if arg == "--options-json" {
                wants_probe = true;
            }
        }
        if wants_probe {
            let json = probe_options_json(&entry.program, trust_policy)?;
            for spec in parse_options_json(&json)? {
                register_unique(&mut table, &mut out, spec)?;
            }
        }
    }
    Ok(out)
}

fn parse_comment_options(text: &str) -> Result<Vec<SpankOptionSpec>, String> {
    let mut specs = Vec::new();
    for raw_line in text.lines() {
        let trimmed = raw_line.trim();
        let Some(rest) = trimmed.strip_prefix("# spank-opt ") else {
            continue;
        };
        let rest = rest.trim();
        if rest.is_empty() {
            continue;
        }
        let (decl, help) = rest
            .split_once(' ')
            .map_or((rest, ""), |(d, h)| (d, h.trim()));
        let mut spec = parse_opt_directive(decl)?;
        if !help.is_empty() {
            help.clone_into(&mut spec.help);
        }
        specs.push(spec);
    }
    Ok(specs)
}

fn parse_opt_directive(raw: &str) -> Result<SpankOptionSpec, String> {
    let (name, value_name) = match raw.split_once(':') {
        Some((_, "")) => {
            return Err(format!(
                "invalid SPANK option directive 'opt={raw}': empty value placeholder"
            ));
        }
        Some((name, "arg")) => (name.to_owned(), Some("ARG".to_owned())),
        Some((name, val)) => (name.to_owned(), Some(val.to_owned())),
        None => (raw.to_owned(), None),
    };
    let help = format!("SPANK option --spank-{name}");
    Ok(SpankOptionSpec {
        name,
        value_name,
        help,
    })
}

fn register_unique(
    table: &mut SpankOptionTable,
    out: &mut Vec<DiscoveredSpankOption>,
    spec: SpankOptionSpec,
) -> Result<(), String> {
    if let Some(existing) = out.iter().find(|opt| opt.canonical == spec.name) {
        if existing.spec.value_name.is_some() != spec.value_name.is_some() {
            return Err(format!(
                "conflicting declarations for SPANK option '{}'",
                spec.name
            ));
        }
        return Ok(());
    }
    table
        .register(spec.clone())
        .map_err(|err| err.to_string())?;
    let opt_env = SpankOptionTable::env_var_name(&spec.name);
    let alias_env = spank_env_var(&spec.name);
    out.push(DiscoveredSpankOption {
        canonical: spec.name.clone(),
        spec,
        opt_env,
        alias_env,
    });
    Ok(())
}

struct ProbeChildGuard {
    child: Child,
    reaped: bool,
}

impl ProbeChildGuard {
    fn kill_and_reap(&mut self) {
        if self.reaped {
            return;
        }
        let pid = Pid::from_child(&self.child);
        if kill_process_group(pid, Signal::KILL).is_err() {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort fallback kill of direct child before wait
            let _ = kill_process(pid, Signal::KILL);
        }
        if self.child.wait().is_ok() {
            self.reaped = true;
        }
    }
}

impl Drop for ProbeChildGuard {
    fn drop(&mut self) {
        self.kill_and_reap();
    }
}

fn probe_options_json(
    program: &Path,
    trust_policy: Option<(&[u32], &[u32])>,
) -> Result<String, String> {
    if let Some((owners, groups)) = trust_policy {
        trust::check(program, owners, groups)?;
    }
    let child = Command::new(program)
        .arg("--options-json")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .env_clear()
        .process_group(0)
        .spawn()
        .map_err(|err| {
            format!(
                "{}: failed to probe --options-json: {err}",
                program.display()
            )
        })?;
    let mut guard = ProbeChildGuard {
        child,
        reaped: false,
    };
    let mut stdout = guard
        .child
        .stdout
        .take()
        .ok_or_else(|| format!("{}: missing piped stdout", program.display()))?;
    fcntl_setfl(&stdout, OFlags::NONBLOCK).map_err(|err| {
        format!(
            "{}: cannot set stdout non-blocking: {err}",
            program.display()
        )
    })?;
    let pidfd = purr_sys::os::process_end(Pid::from_child(&guard.child))
        .map_err(|err| format!("{}: cannot monitor probe exit: {err}", program.display()))?;
    let mut buf = Vec::with_capacity(1024);
    let mut closed = false;
    let deadline = Instant::now() + OPTIONS_PROBE_TIMEOUT;
    let status = loop {
        drain_stdout(&mut stdout, &mut buf, &mut closed, MAX_RESPONSE_BYTES)?;
        match guard.child.try_wait() {
            Ok(Some(status)) => {
                guard.reaped = true;
                break status;
            }
            Ok(None) => {}
            Err(err) => {
                guard.kill_and_reap();
                return Err(format!("{}: probe wait failed: {err}", program.display()));
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            guard.kill_and_reap();
            return Err(format!(
                "{}: --options-json probe timed out",
                program.display()
            ));
        }
        let mut fds = Vec::with_capacity(2);
        fds.push(PollFd::new(&pidfd, PollFlags::IN));
        if !closed {
            fds.push(PollFd::new(&stdout, PollFlags::IN));
        }
        let ts = Timespec::try_from(remaining).ok();
        if let Err(err) = poll(&mut fds, ts.as_ref())
            && err != Errno::INTR
        {
            guard.kill_and_reap();
            return Err(format!("{}: probe poll failed: {err}", program.display()));
        }
    };
    drain_stdout(&mut stdout, &mut buf, &mut closed, MAX_RESPONSE_BYTES)?;
    if !status.success() {
        return Err(format!(
            "{}: --options-json probe exited {status}",
            program.display()
        ));
    }
    String::from_utf8(buf)
        .map_err(|_| format!("{}: --options-json output is not UTF-8", program.display()))
}

fn drain_stdout(
    reader: &mut impl io::Read,
    buf: &mut Vec<u8>,
    closed: &mut bool,
    limit: usize,
) -> Result<(), String> {
    let mut chunk = [0_u8; 4096];
    while !*closed {
        match reader.read(&mut chunk) {
            Ok(0) => *closed = true,
            Ok(n) => {
                if buf.len().saturating_add(n) > limit {
                    return Err(format!("--options-json output exceeded {limit} bytes"));
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(format!("reading --options-json output failed: {err}")),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;
    use crate::launch::plugins::{Loaded, builtin};

    #[test]
    fn cli_plugstack_spank_options_wired() -> Result<(), Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let plugin_dir = dir.path().join("plugin.sh");
        std::fs::write(
            &plugin_dir,
            "#!/bin/sh\nif [ \"${1:-}\" = \"--options-json\" ]; then\n  printf '[{\"name\":\"json-tag\",\"value\":\"TAG\",\"help\":\"JSON declared tag\"}]\\n'\nfi\n",
        )?;
        std::fs::set_permissions(&plugin_dir, std::fs::Permissions::from_mode(0o755))?;

        let conf = format!(
            "# spank-timeout-ms 400\n\
             # spank-opt trace Enable trace mode\n\
             required {} opt=site-tag:arg opt=time:arg --options-json\n\
             optional {} opt=site-tag:TAG\n",
            plugin_dir.display(),
            plugin_dir.display(),
        );
        let conf_path = dir.path().join("plugstack.conf");
        std::fs::write(&conf_path, &conf)?;

        let run_dir = dir.path().join("run");
        std::fs::create_dir(&run_dir)?;
        std::fs::write(run_dir.join("plugstack.conf"), &conf)?;

        assert_eq!(
            discover_path(&run_dir, Some(&conf_path), None, None),
            Some(conf_path.clone())
        );
        assert_eq!(
            discover_path(&run_dir, None, Some(&conf_path), None),
            Some(conf_path.clone())
        );
        assert_eq!(
            discover_path(&run_dir, None, None, Some(&dir.path().join("slurm.conf"))),
            Some(conf_path.clone())
        );
        assert_eq!(
            discover_path(&run_dir, None, None, None),
            Some(run_dir.join("plugstack.conf"))
        );

        let owners = [0, rustix::process::geteuid().as_raw()];
        let groups = [0, rustix::process::getegid().as_raw()];
        let loaded_spank = load_file(&conf_path, Some((&owners, &groups)))?;
        let names: Vec<&str> = loaded_spank
            .options
            .iter()
            .map(|o| o.canonical.as_str())
            .collect();
        assert_eq!(names, ["trace", "site-tag", "time", "json-tag"]);

        let plugin_opts = to_plugin_options(&loaded_spank.options);
        assert!(plugin_opts.iter().any(|o| o.name == "spank-time"));
        assert!(builtin("time"));

        let loaded = Loaded::new_with_spank(
            Vec::new(),
            loaded_spank.options.clone(),
            owners.to_vec(),
            groups.to_vec(),
        );
        let opt_names = loaded.option_names();
        assert!(opt_names.contains(&"spank-site-tag"));
        assert!(opt_names.contains(&"site-tag"));
        assert!(opt_names.contains(&"spank-trace"));
        assert!(opt_names.contains(&"trace"));
        assert!(opt_names.contains(&"spank-time"));
        assert!(!opt_names.contains(&"time"));
        assert!(opt_names.contains(&"spank-json-tag"));
        assert!(opt_names.contains(&"json-tag"));

        let spank_tag_idx = opt_names
            .iter()
            .position(|&name| name == "spank-site-tag")
            .ok_or("missing spank-site-tag")?;
        let alias_trace_idx = opt_names
            .iter()
            .position(|&name| name == "trace")
            .ok_or("missing trace")?;
        let mut given = BTreeMap::new();
        given.insert(u16::try_from(spank_tag_idx)?, "alpha".to_owned());
        given.insert(u16::try_from(alias_trace_idx)?, "1".to_owned());

        let updates = loaded.spank_env_updates(&given);
        assert!(updates.contains(&(
            "PURR_SPANK_OPT_SITE_TAG".to_owned(),
            Some("alpha".to_owned())
        )));
        assert!(updates.contains(&("SPANK_SITE_TAG".to_owned(), Some("alpha".to_owned()))));
        assert!(updates.contains(&("PURR_SPANK_OPT_TRACE".to_owned(), Some("1".to_owned()))));
        assert!(updates.contains(&("SPANK_TRACE".to_owned(), Some("1".to_owned()))));
        assert!(updates.contains(&("PURR_SPANK_OPT_JSON_TAG".to_owned(), None)));
        assert!(updates.contains(&("SPANK_JSON_TAG".to_owned(), None)));

        let env_lookup = |key: &str| match key {
            "SPANK_JSON_TAG" => Some("from-alias".to_owned()),
            "PURR_SPANK_OPT_SITE_TAG" => Some("from-canonical".to_owned()),
            _ => None,
        };
        assert_eq!(
            fallback_env(&loaded_spank.options, "spank-json-tag", &env_lookup).as_deref(),
            Some("from-alias")
        );
        assert_eq!(
            fallback_env(&loaded_spank.options, "spank-site-tag", &env_lookup).as_deref(),
            Some("from-canonical")
        );
        assert_eq!(
            fallback_env(&loaded_spank.options, "site-tag", &env_lookup),
            None
        );

        let conflict = load_str(
            &format!(
                "required {} opt=dup:arg\noptional {} opt=dup\n",
                plugin_dir.display(),
                plugin_dir.display()
            ),
            None,
        );
        assert!(conflict.is_err());

        Ok(())
    }
}
