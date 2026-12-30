//! Crash-isolated, out-of-process 5-phase SPANK lifecycle bridge and `plugstack.conf` parser.
//!
//! Each configured plugin executes as an isolated child process inside its own process group with
//! a cleared environment containing only structured `PURR_*` context variables and a bounded
//! key=value stdin document. stdout directives (`ENV`, `NOTE`, `ABORT`) are parsed strictly and
//! validated before any environment mutation is accepted. A hard wall-clock deadline kills hung
//! plugin process groups with `SIGKILL` and reaps them before returning.
//!
//! Optional plugins that fail to spawn, exit nonzero, crash by signal, time out, violate the
//! protocol, emit unsafe environment directives, or request abort record a non-fatal diagnostic
//! notice so the job and daemon keep running. Required plugins abort the lifecycle phase cleanly
//! without affecting the caller process.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Write as _};
use std::fs::{self, File};
use std::io::{self, Read, Seek, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{OFlags, fcntl_setfl};
use rustix::io::Errno;
use rustix::process::{Pid, Signal, kill_process, kill_process_group};

use crate::trust;

/// Maximum bytes read from any single `plugstack.conf` or included file.
pub const MAX_CONFIG_BYTES: usize = 256 * 1024;
/// Maximum bytes permitted in a single configuration line.
pub const MAX_LINE_BYTES: usize = 8 * 1024;
/// Maximum plugin entries allowed across a parsed stack.
pub const MAX_PLUGINS: usize = 128;
/// Maximum static arguments allowed on a single plugin entry.
pub const MAX_ARGS_PER_PLUGIN: usize = 64;
/// Maximum nested `include` depth.
pub const MAX_INCLUDE_DEPTH: usize = 8;
/// Maximum declarative `--spank-*` options registered in a table.
pub const MAX_OPTIONS: usize = 256;
/// Maximum length in bytes of a single `--spank-*` option name.
pub const MAX_OPTION_NAME_BYTES: usize = 64;
/// Maximum length in bytes of a single option or environment value.
pub const MAX_OPTION_VALUE_BYTES: usize = 4 * 1024;
/// Maximum length in bytes of a single environment variable key.
pub const MAX_ENV_KEY_BYTES: usize = 128;
/// Maximum stdout bytes captured from one plugin invocation.
pub const MAX_RESPONSE_BYTES: usize = 64 * 1024;
/// Maximum stderr bytes captured from one plugin invocation.
pub const MAX_STDERR_BYTES: usize = 16 * 1024;
/// Maximum stdout lines parsed from one plugin invocation.
pub const MAX_RESPONSE_LINES: usize = 1024;
/// Maximum length in bytes of a single `NOTE` or `ABORT` message.
pub const MAX_NOTE_BYTES: usize = 1024;
/// Default wall-clock deadline per plugin invocation.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

/// Prefix applied to declarative SPANK option environment variables.
pub const SPANK_OPT_ENV_PREFIX: &str = "PURR_SPANK_OPT_";

/// Blocked environment variable prefixes rejected from all plugin responses.
const BLOCKED_ENV_PREFIXES: &[&str] = &[
    "LD_",
    "DYLD_",
    "PURR_",
    "SLURM_",
    "SLURMD_",
    "PMI_",
    "PMIX_",
    "BASH_FUNC_",
];

/// Blocked exact environment variable names rejected from all plugin responses.
const BLOCKED_ENV_NAMES: &[&str] = &[
    "BASH_ENV",
    "ENV",
    "IFS",
    "SHELLOPTS",
    "BASHOPTS",
    "GCONV_PATH",
    "CDPATH",
    "HOSTALIASES",
    "LOCPATH",
    "NLSPATH",
    "PYTHONPATH",
    "PERL5OPT",
    "RUBYOPT",
    "NODE_OPTIONS",
    "JAVA_TOOL_OPTIONS",
];

/// The five SPANK lifecycle phases executed out-of-process.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SpankPhase {
    /// Job prologue before task setup on the node.
    JobProlog,
    /// Per-task initialization prior to fork.
    TaskInit,
    /// Post-fork task setup prior to exec.
    TaskPostFork,
    /// Per-task teardown after task exit.
    TaskExit,
    /// Job epilogue after all tasks terminate.
    JobEpilog,
}

impl SpankPhase {
    /// All five phases in canonical lifecycle order.
    pub const ALL: [Self; 5] = [
        Self::JobProlog,
        Self::TaskInit,
        Self::TaskPostFork,
        Self::TaskExit,
        Self::JobEpilog,
    ];

    /// Wire and environment string name of the phase.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::JobProlog => "job_prolog",
            Self::TaskInit => "task_init",
            Self::TaskPostFork => "task_post_fork",
            Self::TaskExit => "task_exit",
            Self::JobEpilog => "job_epilog",
        }
    }

    /// Parses a canonical phase name.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|phase| phase.as_str() == name)
    }
}

impl fmt::Display for SpankPhase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Failure policy declared on a `plugstack.conf` line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpankRequirement {
    /// Any failure, crash, timeout, unsafe directive, or abort stops the phase.
    Required,
    /// Any failure, crash, timeout, unsafe directive, or abort is logged as a notice.
    Optional,
}

impl fmt::Display for SpankRequirement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Required => f.write_str("required"),
            Self::Optional => f.write_str("optional"),
        }
    }
}

/// Details for a plugin that terminated abnormally by signal or nonzero exit code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpankPhaseFailure {
    /// Plugin executable path.
    pub path: PathBuf,
    /// Phase executed.
    pub phase: SpankPhase,
    /// Raw Unix signal number for [`SpankError::Crashed`] or exit code for
    /// [`SpankError::NonZeroExit`].
    pub status: i32,
    /// Captured stderr excerpt, if any.
    pub stderr: String,
}

/// Errors produced while parsing `plugstack.conf`, validating options, or running a phase.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SpankError {
    /// Reading a configuration file or directory failed.
    ConfigIo {
        /// Path that failed to open or read.
        path: PathBuf,
        /// Underlying OS error text.
        reason: String,
    },
    /// Syntax or semantic error in `plugstack.conf`.
    ConfigParse {
        /// 1-based line number within the file.
        line: usize,
        /// Explanation of the parse error.
        message: String,
    },
    /// A plugin or `include` path attempted traversal or escaped its base directory.
    PathTraversal(PathBuf),
    /// Nested `include` directives exceeded [`MAX_INCLUDE_DEPTH`].
    IncludeDepthExceeded(PathBuf),
    /// An `include` cycle was detected.
    IncludeCycle(PathBuf),
    /// More than the allowed number of plugins were configured.
    TooManyPlugins {
        /// Maximum permitted count.
        limit: usize,
    },
    /// Invalid option specification or value.
    InvalidOption {
        /// Option name involved.
        name: String,
        /// Why validation failed.
        reason: String,
    },
    /// An undeclared `--spank-*` option was supplied.
    UnknownOption(String),
    /// Invalid execution context field.
    InvalidContext(String),
    /// A plugin tried to inject an unsafe or malformed environment variable.
    UnsafeEnvVar {
        /// Plugin executable path.
        path: PathBuf,
        /// Rejected variable key.
        key: String,
        /// Why the variable was rejected.
        reason: String,
    },
    /// A plugin emitted invalid UTF-8, oversized output, or an unknown directive.
    Protocol {
        /// Plugin executable path.
        path: PathBuf,
        /// Phase executed.
        phase: SpankPhase,
        /// Protocol failure explanation.
        reason: String,
    },
    /// Trust verification rejected the plugin executable.
    UntrustedPlugin {
        /// Plugin executable path.
        path: PathBuf,
        /// Trust check failure explanation.
        reason: String,
    },
    /// Spawning or polling the plugin child process failed.
    Spawn {
        /// Plugin executable path.
        path: PathBuf,
        /// Failure explanation.
        reason: String,
    },
    /// The plugin exceeded its hard wall-clock deadline and was killed with `SIGKILL`.
    Timeout {
        /// Plugin executable path.
        path: PathBuf,
        /// Phase executed.
        phase: SpankPhase,
        /// Configured timeout duration.
        timeout: Duration,
    },
    /// The plugin terminated due to a signal such as `SIGABRT` or `SIGSEGV`.
    Crashed(Box<SpankPhaseFailure>),
    /// The plugin exited with a nonzero status code.
    NonZeroExit(Box<SpankPhaseFailure>),
    /// The plugin explicitly requested aborting the job launch via `ABORT <reason>`.
    Aborted {
        /// Plugin executable path.
        path: PathBuf,
        /// Phase executed.
        phase: SpankPhase,
        /// Reason supplied by the plugin.
        reason: String,
    },
}

impl fmt::Display for SpankError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ConfigIo { path, reason } => write!(f, "{}: {reason}", path.display()),
            Self::ConfigParse { line, message } => {
                write!(f, "plugstack.conf line {line}: {message}")
            }
            Self::PathTraversal(path) => {
                write!(f, "path traversal or escape rejected: {}", path.display())
            }
            Self::IncludeDepthExceeded(path) => {
                write!(
                    f,
                    "include depth exceeded {MAX_INCLUDE_DEPTH} at {}",
                    path.display()
                )
            }
            Self::IncludeCycle(path) => write!(f, "include cycle detected at {}", path.display()),
            Self::TooManyPlugins { limit } => {
                write!(f, "plugin stack exceeds limit of {limit} entries")
            }
            Self::InvalidOption { name, reason } => {
                write!(f, "invalid SPANK option '{name}': {reason}")
            }
            Self::UnknownOption(name) => write!(f, "unknown SPANK option '--spank-{name}'"),
            Self::InvalidContext(reason) => write!(f, "invalid SPANK context: {reason}"),
            Self::UnsafeEnvVar { path, key, reason } => {
                write!(
                    f,
                    "plugin {} rejected unsafe ENV '{key}': {reason}",
                    path.display()
                )
            }
            Self::Protocol {
                path,
                phase,
                reason,
            } => write!(
                f,
                "plugin {} protocol error in {phase}: {reason}",
                path.display()
            ),
            Self::UntrustedPlugin { path, reason } => {
                write!(f, "plugin {} untrusted: {reason}", path.display())
            }
            Self::Spawn { path, reason } => {
                write!(f, "failed to run plugin {}: {reason}", path.display())
            }
            Self::Timeout {
                path,
                phase,
                timeout,
            } => write!(
                f,
                "plugin {} timed out in {phase} after {}ms (killed with SIGKILL)",
                path.display(),
                timeout.as_millis()
            ),
            Self::Crashed(failure) => {
                if failure.stderr.is_empty() {
                    write!(
                        f,
                        "plugin {} crashed in {} with signal {}",
                        failure.path.display(),
                        failure.phase,
                        failure.status
                    )
                } else {
                    write!(
                        f,
                        "plugin {} crashed in {} with signal {}: {}",
                        failure.path.display(),
                        failure.phase,
                        failure.status,
                        failure.stderr
                    )
                }
            }
            Self::NonZeroExit(failure) => {
                if failure.stderr.is_empty() {
                    write!(
                        f,
                        "plugin {} exited {} in {}",
                        failure.path.display(),
                        failure.status,
                        failure.phase
                    )
                } else {
                    write!(
                        f,
                        "plugin {} exited {} in {}: {}",
                        failure.path.display(),
                        failure.status,
                        failure.phase,
                        failure.stderr
                    )
                }
            }
            Self::Aborted {
                path,
                phase,
                reason,
            } => write!(f, "plugin {} aborted {phase}: {reason}", path.display()),
        }
    }
}

impl std::error::Error for SpankError {}

/// One plugin entry parsed from `plugstack.conf`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpankPluginEntry {
    /// Whether plugin failure aborts the phase or logs a notice.
    pub requirement: SpankRequirement,
    /// Absolute path to the plugin executable.
    pub program: PathBuf,
    /// Static arguments configured on the `plugstack.conf` line.
    pub args: Vec<String>,
}

/// Declarative specification of a `--spank-<name>[=<value>]` CLI option.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpankOptionSpec {
    /// Lowercase option name without the `--spank-` prefix.
    pub name: String,
    /// Value placeholder when the option takes a value, or `None` for a boolean flag.
    pub value_name: Option<String>,
    /// Short help text describing the option.
    pub help: String,
}

/// Registry of allowed `--spank-*` CLI options and their environment-variable mappings.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SpankOptionTable {
    specs: BTreeMap<String, SpankOptionSpec>,
}

impl SpankOptionTable {
    /// Creates an empty option table.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a validated declarative option specification.
    ///
    /// # Errors
    /// Returns [`SpankError::InvalidOption`] if the name is malformed, duplicated, or exceeds
    /// [`MAX_OPTIONS`].
    pub fn register(&mut self, spec: SpankOptionSpec) -> Result<(), SpankError> {
        if self.specs.len() >= MAX_OPTIONS {
            return Err(SpankError::InvalidOption {
                name: spec.name,
                reason: format!("option table exceeds limit of {MAX_OPTIONS}"),
            });
        }
        validate_option_name(&spec.name)?;
        if self.specs.contains_key(&spec.name) {
            return Err(SpankError::InvalidOption {
                name: spec.name,
                reason: "option already registered".to_owned(),
            });
        }
        self.specs.insert(spec.name.clone(), spec);
        Ok(())
    }

    /// Returns all registered option specifications in sorted name order.
    pub fn specs(&self) -> impl Iterator<Item = &SpankOptionSpec> {
        self.specs.values()
    }

    /// Converts an option name such as `gpu-mode` into `PURR_SPANK_OPT_GPU_MODE`.
    #[must_use]
    pub fn env_var_name(opt_name: &str) -> String {
        let mut out = String::with_capacity(
            SPANK_OPT_ENV_PREFIX.len() + opt_name.len().min(MAX_OPTION_NAME_BYTES),
        );
        out.push_str(SPANK_OPT_ENV_PREFIX);
        for ch in opt_name.chars() {
            if ch == '-' {
                out.push('_');
            } else {
                out.push(ch.to_ascii_uppercase());
            }
        }
        out
    }

    /// Parses one command-line argument if it starts with `--spank-`.
    ///
    /// Returns `Ok(None)` for arguments that do not begin with `--spank-`.
    ///
    /// # Errors
    /// Returns [`SpankError::UnknownOption`] for undeclared options or
    /// [`SpankError::InvalidOption`] for missing/unexpected/unsafe values.
    pub fn parse_cli_arg(&self, arg: &str) -> Result<Option<(String, String)>, SpankError> {
        let Some(rest) = arg.strip_prefix("--spank-") else {
            return Ok(None);
        };
        let (name, attached) = match rest.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (rest, None),
        };
        validate_option_name(name)?;
        let spec = self
            .specs
            .get(name)
            .ok_or_else(|| SpankError::UnknownOption(name.to_owned()))?;
        let value = match (&spec.value_name, attached) {
            (Some(_), Some(val)) => {
                validate_option_value(name, val)?;
                val.to_owned()
            }
            (Some(_), None) => {
                return Err(SpankError::InvalidOption {
                    name: name.to_owned(),
                    reason: "requires a value (--spank-<opt>=<val>)".to_owned(),
                });
            }
            (None, None) => "1".to_owned(),
            (None, Some(_)) => {
                return Err(SpankError::InvalidOption {
                    name: name.to_owned(),
                    reason: "flag does not accept a value".to_owned(),
                });
            }
        };
        Ok(Some((name.to_owned(), value)))
    }

    /// Extracts all `--spank-*` options before `--` and returns `(options, remaining_args)`.
    ///
    /// # Errors
    /// Returns an error if any `--spank-*` option is unknown or malformed.
    pub fn parse_args(
        &self,
        args: &[String],
    ) -> Result<(BTreeMap<String, String>, Vec<String>), SpankError> {
        let mut options = BTreeMap::new();
        let mut rest = Vec::with_capacity(args.len().min(MAX_ARGS_PER_PLUGIN));
        let mut ended = false;
        for arg in args {
            if !ended && arg == "--" {
                ended = true;
                rest.push(arg.clone());
                continue;
            }
            if !ended && let Some((key, val)) = self.parse_cli_arg(arg)? {
                options.insert(key, val);
                continue;
            }
            rest.push(arg.clone());
        }
        Ok((options, rest))
    }
}

/// Structured context passed to every SPANK plugin invoked for one lifecycle phase.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpankContext {
    /// Lifecycle phase being executed.
    pub phase: SpankPhase,
    /// Numeric job identifier.
    pub job_id: u32,
    /// Numeric step identifier (`0` for job-level phases).
    pub step_id: u32,
    /// Job owner UID.
    pub uid: u32,
    /// Job owner primary GID.
    pub gid: u32,
    /// Optional task rank for task-level phases.
    pub task_id: Option<u32>,
    /// Optional task exit code for [`SpankPhase::TaskExit`].
    pub exit_code: Option<i32>,
    /// Validated `--spank-*` options forwarded to plugins.
    pub options: BTreeMap<String, String>,
}

impl SpankContext {
    /// Constructs a new context for a lifecycle phase with no extra options.
    #[must_use]
    pub fn new(phase: SpankPhase, job_id: u32, step_id: u32, uid: u32, gid: u32) -> Self {
        Self {
            phase,
            job_id,
            step_id,
            uid,
            gid,
            task_id: None,
            exit_code: None,
            options: BTreeMap::new(),
        }
    }
}

/// Execution limits and trust settings for [`SpankStack::run_phase`].
// EXHAUSTIVE-CLOSED-DOMAIN: out-of-process SPANK runner configuration
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpankRunnerConfig {
    /// Hard wall-clock deadline enforced per plugin child.
    pub timeout: Duration,
    /// When `false` (default), `PATH` overrides from plugins are rejected.
    pub allow_privileged_env: bool,
    /// Maximum stdout bytes captured from one plugin child.
    pub max_response_bytes: usize,
    /// Maximum stderr bytes captured from one plugin child.
    pub max_stderr_bytes: usize,
    /// Maximum plugins executed in a single phase.
    pub max_plugins: usize,
    /// Optional list of trusted executable owners verified via [`trust::check`].
    pub allowed_owners: Option<Vec<u32>>,
}

impl Default for SpankRunnerConfig {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_TIMEOUT,
            allow_privileged_env: false,
            max_response_bytes: MAX_RESPONSE_BYTES,
            max_stderr_bytes: MAX_STDERR_BYTES,
            max_plugins: MAX_PLUGINS,
            allowed_owners: None,
        }
    }
}

/// Non-fatal or fatal diagnostic produced by a plugin invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpankDiagnostic {
    /// Plugin executable path.
    pub plugin: PathBuf,
    /// Phase executed when the diagnostic occurred.
    pub phase: SpankPhase,
    /// Requirement level of the plugin.
    pub requirement: SpankRequirement,
    /// Human-readable diagnostic description.
    pub message: String,
    /// `true` when the diagnostic aborted the phase.
    pub fatal: bool,
}

/// Aggregated result of running all plugins for one SPANK lifecycle phase.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SpankPhaseReport {
    /// Validated environment variables produced by successful plugins.
    pub env: BTreeMap<String, String>,
    /// Notice lines emitted by plugins or synthesized for failed optional plugins.
    pub notes: Vec<String>,
    /// Diagnostics collected from any failing or misbehaving optional plugins.
    pub diagnostics: Vec<SpankDiagnostic>,
}

/// Parsed `plugstack.conf` plugin stack.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SpankStack {
    /// Ordered plugin entries.
    pub entries: Vec<SpankPluginEntry>,
}

impl SpankStack {
    /// Parses `plugstack.conf` content from memory.
    ///
    /// When `base_dir` is `Some`, every `include` directive is confined inside the canonicalized
    /// `base_dir` and rejected if it attempts traversal or escapes via symlinks.
    ///
    /// # Errors
    /// Returns [`SpankError`] on invalid syntax, traversal attempts, include cycles, excessive
    /// depth, or entry count overflow.
    pub fn parse_str(text: &str, base_dir: Option<&Path>) -> Result<Self, SpankError> {
        let mut stack = Self::default();
        let mut visited = BTreeSet::new();
        let canonical_base = base_dir
            .map(|dir| {
                dir.canonicalize().map_err(|err| SpankError::ConfigIo {
                    path: dir.to_path_buf(),
                    reason: err.to_string(),
                })
            })
            .transpose()?;
        parse_lines(
            text,
            base_dir,
            canonical_base.as_deref(),
            0,
            &mut visited,
            &mut stack.entries,
        )?;
        Ok(stack)
    }

    /// Loads and parses a `plugstack.conf` file, confining `include` directives to its parent
    /// directory.
    ///
    /// # Errors
    /// Returns [`SpankError`] if the file cannot be read, exceeds [`MAX_CONFIG_BYTES`], or fails
    /// parsing or include confinement checks.
    pub fn load_file(path: &Path) -> Result<Self, SpankError> {
        check_no_parent_dir(path)?;
        let text = read_bounded_utf8(path, MAX_CONFIG_BYTES)?;
        let canonical = path.canonicalize().map_err(|err| SpankError::ConfigIo {
            path: path.to_path_buf(),
            reason: err.to_string(),
        })?;
        let base_dir = canonical.parent();
        let mut stack = Self::default();
        let mut visited = BTreeSet::new();
        visited.insert(canonical.clone());
        parse_lines(
            &text,
            base_dir,
            base_dir,
            0,
            &mut visited,
            &mut stack.entries,
        )?;
        Ok(stack)
    }

    /// Runs every configured plugin sequentially for `context.phase`.
    ///
    /// # Errors
    /// Returns [`SpankError`] if context validation fails, plugin count exceeds
    /// `config.max_plugins`, or a [`SpankRequirement::Required`] plugin fails, crashes, times
    /// out, violates the protocol, emits an unsafe environment variable, or sends `ABORT`.
    pub fn run_phase(
        &self,
        context: &SpankContext,
        config: &SpankRunnerConfig,
    ) -> Result<SpankPhaseReport, SpankError> {
        validate_context(context)?;
        if self.entries.len() > config.max_plugins {
            return Err(SpankError::TooManyPlugins {
                limit: config.max_plugins,
            });
        }
        let mut report = SpankPhaseReport::default();
        for entry in &self.entries {
            match run_single_plugin(entry, context, config) {
                Ok(parsed) => {
                    for (key, value) in parsed.env {
                        report.env.insert(key, value);
                    }
                    report.notes.extend(parsed.notes);
                }
                Err(err) => {
                    let msg = err.to_string();
                    match entry.requirement {
                        SpankRequirement::Optional => {
                            report.notes.push(format!(
                                "optional SPANK plugin {} skipped in {}: {msg}",
                                entry.program.display(),
                                context.phase
                            ));
                            report.diagnostics.push(SpankDiagnostic {
                                plugin: entry.program.clone(),
                                phase: context.phase,
                                requirement: SpankRequirement::Optional,
                                message: msg,
                                fatal: false,
                            });
                        }
                        SpankRequirement::Required => {
                            return Err(err);
                        }
                    }
                }
            }
        }
        Ok(report)
    }
}

/// Checks whether an environment variable name is permitted from a SPANK plugin response.
#[must_use]
pub fn is_safe_env_var(key: &str, allow_privileged: bool) -> bool {
    let mut bytes = key.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if key.len() > MAX_ENV_KEY_BYTES {
        return false;
    }
    if !(first == b'_' || first.is_ascii_alphabetic()) {
        return false;
    }
    if !bytes.all(|b| b == b'_' || b.is_ascii_alphanumeric()) {
        return false;
    }
    if BLOCKED_ENV_PREFIXES
        .iter()
        .any(|prefix| key.starts_with(prefix))
    {
        return false;
    }
    if BLOCKED_ENV_NAMES.contains(&key) {
        return false;
    }
    if !allow_privileged && key == "PATH" {
        return false;
    }
    true
}

/// Validates a single environment variable key/value pair emitted by a plugin.
///
/// # Errors
/// Returns [`SpankError::UnsafeEnvVar`] if the key is invalid or blocked, or if the value
/// contains NUL bytes or exceeds [`MAX_OPTION_VALUE_BYTES`].
pub fn validate_env_pair(key: &str, value: &str, allow_privileged: bool) -> Result<(), SpankError> {
    if key.contains('\0') || value.contains('\0') {
        return Err(SpankError::UnsafeEnvVar {
            path: PathBuf::new(),
            key: key.to_owned(),
            reason: "contains NUL byte".to_owned(),
        });
    }
    if value.len() > MAX_OPTION_VALUE_BYTES {
        return Err(SpankError::UnsafeEnvVar {
            path: PathBuf::new(),
            key: key.to_owned(),
            reason: format!("value exceeds {MAX_OPTION_VALUE_BYTES} bytes"),
        });
    }
    if !is_safe_env_var(key, allow_privileged) {
        return Err(SpankError::UnsafeEnvVar {
            path: PathBuf::new(),
            key: key.to_owned(),
            reason: "variable name is restricted or malformed".to_owned(),
        });
    }
    Ok(())
}

fn validate_option_name(name: &str) -> Result<(), SpankError> {
    if name.is_empty() || name.len() > MAX_OPTION_NAME_BYTES {
        return Err(SpankError::InvalidOption {
            name: name.to_owned(),
            reason: format!("name length must be 1..={MAX_OPTION_NAME_BYTES}"),
        });
    }
    let mut bytes = name.bytes();
    let first_ok = bytes
        .next()
        .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    let rest_ok =
        bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'));
    if !first_ok || !rest_ok {
        return Err(SpankError::InvalidOption {
            name: name.to_owned(),
            reason: "must match [a-z0-9][a-z0-9_-]*".to_owned(),
        });
    }
    Ok(())
}

fn validate_option_value(name: &str, value: &str) -> Result<(), SpankError> {
    if value.len() > MAX_OPTION_VALUE_BYTES {
        return Err(SpankError::InvalidOption {
            name: name.to_owned(),
            reason: format!("value exceeds {MAX_OPTION_VALUE_BYTES} bytes"),
        });
    }
    if value.contains(['\0', '\r', '\n']) {
        return Err(SpankError::InvalidOption {
            name: name.to_owned(),
            reason: "value contains NUL or newline characters".to_owned(),
        });
    }
    Ok(())
}

fn validate_context(context: &SpankContext) -> Result<(), SpankError> {
    if context.options.len() > MAX_OPTIONS {
        return Err(SpankError::InvalidContext(format!(
            "too many options (limit {MAX_OPTIONS})"
        )));
    }
    for (name, value) in &context.options {
        validate_option_name(name)?;
        validate_option_value(name, value)?;
    }
    Ok(())
}

fn check_no_parent_dir(path: &Path) -> Result<(), SpankError> {
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(SpankError::PathTraversal(path.to_path_buf()));
    }
    Ok(())
}

fn read_bounded_utf8(path: &Path, limit: usize) -> Result<String, SpankError> {
    let file = File::open(path).map_err(|err| SpankError::ConfigIo {
        path: path.to_path_buf(),
        reason: err.to_string(),
    })?;
    let mut bytes = Vec::with_capacity(limit.min(8192));
    file.take(limit.saturating_add(1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|err| SpankError::ConfigIo {
            path: path.to_path_buf(),
            reason: err.to_string(),
        })?;
    if bytes.len() > limit {
        return Err(SpankError::ConfigIo {
            path: path.to_path_buf(),
            reason: format!("file exceeds {limit} bytes"),
        });
    }
    String::from_utf8(bytes).map_err(|_| SpankError::ConfigIo {
        path: path.to_path_buf(),
        reason: "file is not valid UTF-8".to_owned(),
    })
}

fn parse_lines(
    text: &str,
    current_dir: Option<&Path>,
    canonical_base: Option<&Path>,
    depth: usize,
    visited: &mut BTreeSet<PathBuf>,
    out: &mut Vec<SpankPluginEntry>,
) -> Result<(), SpankError> {
    if text.contains('\0') {
        return Err(SpankError::ConfigParse {
            line: 1,
            message: "configuration contains NUL byte".to_owned(),
        });
    }
    for (idx, raw_line) in text.lines().enumerate() {
        let line_no = idx + 1;
        if raw_line.len() > MAX_LINE_BYTES {
            return Err(SpankError::ConfigParse {
                line: line_no,
                message: format!("line exceeds {MAX_LINE_BYTES} bytes"),
            });
        }
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let tokens = tokenize_line(trimmed, line_no)?;
        let Some((keyword, rest)) = tokens.split_first() else {
            continue;
        };
        match keyword.as_str() {
            "required" | "optional" => {
                if out.len() >= MAX_PLUGINS {
                    return Err(SpankError::TooManyPlugins { limit: MAX_PLUGINS });
                }
                let requirement = if keyword == "required" {
                    SpankRequirement::Required
                } else {
                    SpankRequirement::Optional
                };
                let Some((program_str, arg_slice)) = rest.split_first() else {
                    return Err(SpankError::ConfigParse {
                        line: line_no,
                        message: "missing plugin executable path".to_owned(),
                    });
                };
                if arg_slice.len() > MAX_ARGS_PER_PLUGIN {
                    return Err(SpankError::ConfigParse {
                        line: line_no,
                        message: format!("more than {MAX_ARGS_PER_PLUGIN} plugin arguments"),
                    });
                }
                let program = PathBuf::from(program_str);
                if !program.is_absolute() {
                    return Err(SpankError::ConfigParse {
                        line: line_no,
                        message: "plugin executable path must be absolute".to_owned(),
                    });
                }
                check_no_parent_dir(&program)?;
                out.push(SpankPluginEntry {
                    requirement,
                    program,
                    args: arg_slice.to_vec(),
                });
            }
            "include" => {
                let [pattern] = rest else {
                    return Err(SpankError::ConfigParse {
                        line: line_no,
                        message: "include requires exactly one path or glob pattern".to_owned(),
                    });
                };
                if depth >= MAX_INCLUDE_DEPTH {
                    return Err(SpankError::IncludeDepthExceeded(PathBuf::from(pattern)));
                }
                let included = resolve_include(pattern, current_dir, canonical_base, line_no)?;
                for inc_path in included {
                    if !visited.insert(inc_path.clone()) {
                        return Err(SpankError::IncludeCycle(inc_path));
                    }
                    let inc_text = read_bounded_utf8(&inc_path, MAX_CONFIG_BYTES)?;
                    parse_lines(
                        &inc_text,
                        inc_path.parent(),
                        canonical_base,
                        depth + 1,
                        visited,
                        out,
                    )?;
                    visited.remove(&inc_path);
                }
            }
            other => {
                return Err(SpankError::ConfigParse {
                    line: line_no,
                    message: format!("unknown directive '{other}'"),
                });
            }
        }
    }
    Ok(())
}

fn tokenize_line(line: &str, line_no: usize) -> Result<Vec<String>, SpankError> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut chars = line.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => {
                in_token = true;
                let mut closed = false;
                while let Some(inner) = chars.next() {
                    match inner {
                        '"' => {
                            closed = true;
                            break;
                        }
                        '\\' => {
                            let escaped = chars.next().ok_or_else(|| SpankError::ConfigParse {
                                line: line_no,
                                message: "dangling escape in quoted string".to_owned(),
                            })?;
                            current.push(escaped);
                        }
                        other => current.push(other),
                    }
                }
                if !closed {
                    return Err(SpankError::ConfigParse {
                        line: line_no,
                        message: "unterminated quoted string".to_owned(),
                    });
                }
            }
            '#' if !in_token => break,
            c if c.is_ascii_whitespace() => {
                if in_token {
                    tokens.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            other => {
                in_token = true;
                current.push(other);
            }
        }
    }
    if in_token {
        tokens.push(current);
    }
    Ok(tokens)
}

fn resolve_include(
    pattern: &str,
    current_dir: Option<&Path>,
    canonical_base: Option<&Path>,
    line_no: usize,
) -> Result<Vec<PathBuf>, SpankError> {
    if pattern.is_empty() {
        return Err(SpankError::ConfigParse {
            line: line_no,
            message: "empty include path".to_owned(),
        });
    }
    let raw_path = Path::new(pattern);
    check_no_parent_dir(raw_path)?;
    let full = if raw_path.is_absolute() {
        raw_path.to_path_buf()
    } else if let Some(dir) = current_dir {
        dir.join(raw_path)
    } else {
        return Err(SpankError::ConfigParse {
            line: line_no,
            message: "relative include requires a base directory".to_owned(),
        });
    };
    let parent = full.parent().ok_or_else(|| SpankError::ConfigParse {
        line: line_no,
        message: "include path has no parent directory".to_owned(),
    })?;
    let file_name =
        full.file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| SpankError::ConfigParse {
                line: line_no,
                message: "include path must end with valid UTF-8 filename".to_owned(),
            })?;
    if parent.to_string_lossy().contains('*') {
        return Err(SpankError::ConfigParse {
            line: line_no,
            message: "wildcards are permitted only in the include filename".to_owned(),
        });
    }
    if file_name.contains('*') {
        let canonical_parent = parent.canonicalize().map_err(|err| SpankError::ConfigIo {
            path: parent.to_path_buf(),
            reason: err.to_string(),
        })?;
        if let Some(base) = canonical_base
            && !canonical_parent.starts_with(base)
        {
            return Err(SpankError::PathTraversal(full));
        }
        let mut matches = Vec::new();
        let read_dir = fs::read_dir(&canonical_parent).map_err(|err| SpankError::ConfigIo {
            path: canonical_parent.clone(),
            reason: err.to_string(),
        })?;
        for dir_entry in read_dir {
            let dir_entry = dir_entry.map_err(|err| SpankError::ConfigIo {
                path: canonical_parent.clone(),
                reason: err.to_string(),
            })?;
            let os_name = dir_entry.file_name();
            let Some(name) = os_name.to_str() else {
                continue;
            };
            if !matches_simple_glob(file_name, name) {
                continue;
            }
            let entry_path = dir_entry.path();
            let canonical_entry =
                entry_path
                    .canonicalize()
                    .map_err(|err| SpankError::ConfigIo {
                        path: entry_path.clone(),
                        reason: err.to_string(),
                    })?;
            if let Some(base) = canonical_base
                && !canonical_entry.starts_with(base)
            {
                return Err(SpankError::PathTraversal(entry_path));
            }
            if canonical_entry.is_file() {
                matches.push(canonical_entry);
            }
        }
        matches.sort();
        Ok(matches)
    } else {
        let canonical_file = full.canonicalize().map_err(|err| SpankError::ConfigIo {
            path: full.clone(),
            reason: err.to_string(),
        })?;
        if let Some(base) = canonical_base
            && !canonical_file.starts_with(base)
        {
            return Err(SpankError::PathTraversal(full));
        }
        Ok(vec![canonical_file])
    }
}

fn matches_simple_glob(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    let Some(first) = parts.first() else {
        return text.is_empty();
    };
    if parts.len() == 1 {
        return pattern == text;
    }
    let Some(last) = parts.last() else {
        return false;
    };
    let Some(mut rest) = text.strip_prefix(first) else {
        return false;
    };
    for middle in &parts[1..parts.len() - 1] {
        let Some(pos) = rest.find(middle) else {
            return false;
        };
        rest = &rest[pos + middle.len()..];
    }
    rest.ends_with(last)
}

struct ParsedOutput {
    env: Vec<(String, String)>,
    notes: Vec<String>,
}

struct ChildGuard {
    child: Child,
    reaped: bool,
}

impl ChildGuard {
    fn kill_and_reap(&mut self) {
        if self.reaped {
            return;
        }
        let pid = Pid::from_child(&self.child);
        if kill_process_group(pid, Signal::KILL).is_err()
            && kill_process(pid, Signal::KILL).is_err()
        {
            // Child already exited; wait() below reaps it if still a zombie.
        }
        if self.child.wait().is_ok() {
            self.reaped = true;
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.kill_and_reap();
    }
}

fn format_context_stdin(entry: &SpankPluginEntry, context: &SpankContext) -> String {
    let mut out = String::with_capacity(256);
    let ok = writeln!(out, "PHASE={}", context.phase);
    debug_assert!(ok.is_ok());
    let ok = writeln!(out, "JOB_ID={}", context.job_id);
    debug_assert!(ok.is_ok());
    let ok = writeln!(out, "STEP_ID={}", context.step_id);
    debug_assert!(ok.is_ok());
    let ok = writeln!(out, "UID={}", context.uid);
    debug_assert!(ok.is_ok());
    let ok = writeln!(out, "GID={}", context.gid);
    debug_assert!(ok.is_ok());
    if let Some(task_id) = context.task_id {
        let ok = writeln!(out, "TASK_ID={task_id}");
        debug_assert!(ok.is_ok());
    }
    if let Some(exit_code) = context.exit_code {
        let ok = writeln!(out, "EXIT_CODE={exit_code}");
        debug_assert!(ok.is_ok());
    }
    for (name, val) in &context.options {
        let ok = writeln!(out, "OPT.{name}={val}");
        debug_assert!(ok.is_ok());
    }
    for (idx, arg) in entry.args.iter().enumerate() {
        let sanitized = arg.replace(['\r', '\n', '\0'], " ");
        let ok = writeln!(out, "ARG.{idx}={sanitized}");
        debug_assert!(ok.is_ok());
    }
    out
}

fn drain_fd(
    reader: &mut impl Read,
    buf: &mut Vec<u8>,
    closed: &mut bool,
    limit: usize,
) -> Result<(), ()> {
    let mut chunk = [0_u8; 4096];
    while !*closed {
        match reader.read(&mut chunk) {
            Ok(0) => *closed = true,
            Ok(n) => {
                if buf.len().saturating_add(n) > limit {
                    return Err(());
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => *closed = true,
        }
    }
    Ok(())
}

fn run_single_plugin(
    entry: &SpankPluginEntry,
    context: &SpankContext,
    config: &SpankRunnerConfig,
) -> Result<ParsedOutput, SpankError> {
    if let Some(owners) = &config.allowed_owners {
        let groups = [0, rustix::process::getegid().as_raw()];
        trust::check(&entry.program, owners, &groups).map_err(|reason| {
            SpankError::UntrustedPlugin {
                path: entry.program.clone(),
                reason,
            }
        })?;
    }

    let payload = format_context_stdin(entry, context);
    let mut input =
        File::from(
            purr_sys::os::scratch_file("spank-in").map_err(|err| SpankError::Spawn {
                path: entry.program.clone(),
                reason: err.to_string(),
            })?,
        );
    input
        .write_all(payload.as_bytes())
        .and_then(|()| input.rewind())
        .map_err(|err| SpankError::Spawn {
            path: entry.program.clone(),
            reason: err.to_string(),
        })?;

    let mut command = Command::new(&entry.program);
    command
        .args(&entry.args)
        .stdin(input)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear()
        .env("PURR_SPANK_PHASE", context.phase.as_str())
        .env("PURR_JOB_ID", context.job_id.to_string())
        .env("PURR_STEP_ID", context.step_id.to_string())
        .env("PURR_UID", context.uid.to_string())
        .env("PURR_GID", context.gid.to_string())
        .process_group(0);

    if let Some(task_id) = context.task_id {
        command.env("PURR_TASK_ID", task_id.to_string());
    }
    if let Some(exit_code) = context.exit_code {
        command.env("PURR_TASK_EXIT", exit_code.to_string());
    }
    for (name, val) in &context.options {
        command.env(SpankOptionTable::env_var_name(name), val);
    }

    let child = {
        let mut attempts = 0_u8;
        loop {
            match command.spawn() {
                Ok(child) => break child,
                Err(err) if Errno::from_io_error(&err) == Some(Errno::TXTBSY) && attempts < 25 => {
                    attempts += 1;
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(err) => {
                    return Err(SpankError::Spawn {
                        path: entry.program.clone(),
                        reason: err.to_string(),
                    });
                }
            }
        }
    };
    let mut guard = ChildGuard {
        child,
        reaped: false,
    };

    let mut stdout = guard.child.stdout.take().ok_or_else(|| SpankError::Spawn {
        path: entry.program.clone(),
        reason: "missing piped stdout".to_owned(),
    })?;
    let mut stderr = guard.child.stderr.take().ok_or_else(|| SpankError::Spawn {
        path: entry.program.clone(),
        reason: "missing piped stderr".to_owned(),
    })?;
    fcntl_setfl(&stdout, OFlags::NONBLOCK).map_err(|err| SpankError::Spawn {
        path: entry.program.clone(),
        reason: format!("cannot set stdout non-blocking: {err}"),
    })?;
    fcntl_setfl(&stderr, OFlags::NONBLOCK).map_err(|err| SpankError::Spawn {
        path: entry.program.clone(),
        reason: format!("cannot set stderr non-blocking: {err}"),
    })?;
    let pidfd = purr_sys::os::process_end(Pid::from_child(&guard.child)).map_err(|err| {
        SpankError::Spawn {
            path: entry.program.clone(),
            reason: format!("cannot monitor plugin exit: {err}"),
        }
    })?;

    let mut stdout_buf = Vec::with_capacity(config.max_response_bytes.min(4096));
    let mut stderr_buf = Vec::with_capacity(config.max_stderr_bytes.min(2048));
    let mut stdout_closed = false;
    let mut stderr_closed = false;
    let deadline = Instant::now() + config.timeout;

    let status = loop {
        if drain_fd(
            &mut stdout,
            &mut stdout_buf,
            &mut stdout_closed,
            config.max_response_bytes,
        )
        .is_err()
        {
            guard.kill_and_reap();
            return Err(SpankError::Protocol {
                path: entry.program.clone(),
                phase: context.phase,
                reason: format!("stdout exceeded {} bytes", config.max_response_bytes),
            });
        }
        if drain_fd(
            &mut stderr,
            &mut stderr_buf,
            &mut stderr_closed,
            config.max_stderr_bytes,
        )
        .is_err()
        {
            // Keep stderr bounded without aborting purely for chatty stderr; stop buffering more.
            stderr_closed = true;
        }
        match guard.child.try_wait() {
            Ok(Some(status)) => {
                guard.reaped = true;
                break status;
            }
            Ok(None) => {}
            Err(err) => {
                guard.kill_and_reap();
                return Err(SpankError::Spawn {
                    path: entry.program.clone(),
                    reason: format!("wait failed: {err}"),
                });
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            guard.kill_and_reap();
            return Err(SpankError::Timeout {
                path: entry.program.clone(),
                phase: context.phase,
                timeout: config.timeout,
            });
        }
        {
            let mut fds = Vec::with_capacity(3);
            fds.push(PollFd::new(&pidfd, PollFlags::IN));
            if !stdout_closed {
                fds.push(PollFd::new(&stdout, PollFlags::IN));
            }
            if !stderr_closed {
                fds.push(PollFd::new(&stderr, PollFlags::IN));
            }
            let ts = Timespec::try_from(remaining).ok();
            if let Err(err) = poll(&mut fds, ts.as_ref())
                && err != Errno::INTR
            {
                guard.kill_and_reap();
                return Err(SpankError::Spawn {
                    path: entry.program.clone(),
                    reason: format!("poll failed: {err}"),
                });
            }
        }
    };

    if drain_fd(
        &mut stdout,
        &mut stdout_buf,
        &mut stdout_closed,
        config.max_response_bytes,
    )
    .is_err()
    {
        return Err(SpankError::Protocol {
            path: entry.program.clone(),
            phase: context.phase,
            reason: format!("stdout exceeded {} bytes", config.max_response_bytes),
        });
    }
    if drain_fd(
        &mut stderr,
        &mut stderr_buf,
        &mut stderr_closed,
        config.max_stderr_bytes,
    )
    .is_err()
    {
        stderr_buf.truncate(config.max_stderr_bytes);
    }

    if !status.success() {
        let stderr_excerpt = excerpt(&stderr_buf);
        if let Some(signal) = status.signal() {
            return Err(SpankError::Crashed(Box::new(SpankPhaseFailure {
                path: entry.program.clone(),
                phase: context.phase,
                status: signal,
                stderr: stderr_excerpt,
            })));
        }
        return Err(SpankError::NonZeroExit(Box::new(SpankPhaseFailure {
            path: entry.program.clone(),
            phase: context.phase,
            status: status.code().unwrap_or(-1),
            stderr: stderr_excerpt,
        })));
    }

    parse_response_lines(
        &entry.program,
        context.phase,
        &stdout_buf,
        config.allow_privileged_env,
    )
}

fn excerpt(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let trimmed = text.trim();
    if trimmed.len() <= MAX_NOTE_BYTES {
        trimmed.to_owned()
    } else {
        let end = trimmed.floor_char_boundary(MAX_NOTE_BYTES);
        trimmed[..end].to_owned()
    }
}

fn parse_response_lines(
    path: &Path,
    phase: SpankPhase,
    stdout: &[u8],
    allow_privileged_env: bool,
) -> Result<ParsedOutput, SpankError> {
    if stdout.contains(&0) {
        return Err(SpankError::Protocol {
            path: path.to_path_buf(),
            phase,
            reason: "response contains NUL byte".to_owned(),
        });
    }
    let text = std::str::from_utf8(stdout).map_err(|_| SpankError::Protocol {
        path: path.to_path_buf(),
        phase,
        reason: "response is not valid UTF-8".to_owned(),
    })?;
    let mut env = Vec::new();
    let mut notes = Vec::new();
    let mut line_count = 0usize;
    for raw in text.lines() {
        let line = raw.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        line_count += 1;
        if line_count > MAX_RESPONSE_LINES {
            return Err(SpankError::Protocol {
                path: path.to_path_buf(),
                phase,
                reason: format!("response exceeded {MAX_RESPONSE_LINES} lines"),
            });
        }
        if let Some(assign) = line.strip_prefix("ENV ") {
            let Some((key, value)) = assign.split_once('=') else {
                return Err(SpankError::Protocol {
                    path: path.to_path_buf(),
                    phase,
                    reason: format!("malformed ENV directive: {line}"),
                });
            };
            validate_env_pair(key, value, allow_privileged_env).map_err(|err| match err {
                SpankError::UnsafeEnvVar { key, reason, .. } => SpankError::UnsafeEnvVar {
                    path: path.to_path_buf(),
                    key,
                    reason,
                },
                other => other,
            })?;
            env.push((key.to_owned(), value.to_owned()));
        } else if let Some(note) = line.strip_prefix("NOTE ") {
            if note.len() > MAX_NOTE_BYTES {
                return Err(SpankError::Protocol {
                    path: path.to_path_buf(),
                    phase,
                    reason: format!("NOTE exceeds {MAX_NOTE_BYTES} bytes"),
                });
            }
            notes.push(note.to_owned());
        } else if let Some(reason) = line.strip_prefix("ABORT ") {
            if reason.len() > MAX_NOTE_BYTES {
                return Err(SpankError::Protocol {
                    path: path.to_path_buf(),
                    phase,
                    reason: format!("ABORT reason exceeds {MAX_NOTE_BYTES} bytes"),
                });
            }
            return Err(SpankError::Aborted {
                path: path.to_path_buf(),
                phase,
                reason: reason.to_owned(),
            });
        } else {
            return Err(SpankError::Protocol {
                path: path.to_path_buf(),
                phase,
                reason: format!("unknown directive: {line}"),
            });
        }
    }
    Ok(ParsedOutput { env, notes })
}
