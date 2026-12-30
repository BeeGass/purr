//! Parsing and validation for Slurm ecosystem directives in `slurm.conf`.
//!
//! Recognizes `TrackWCKey`, `DefWCKey`, `SuspendProgram`, `ResumeProgram`, `SuspendTime`,
//! `ResumeTimeout`, `SuspendRate`, `ResumeRate`, `BurstBufferType`, and remote license
//! declarations in `Licenses=name@server:count`.

use std::collections::BTreeSet;
use std::fmt;
use std::path::Path;

use purr_core::machine::ecosystem::{EcosystemConfig, RemoteLicenseConfig};
use purr_core::time::Span;

/// Maximum accepted `ResumeTimeout` in seconds.
const MAX_RESUME_TIMEOUT_SECS: i64 = 86_400;

/// Error returned when an ecosystem directive fails parsing or cross-field validation.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum EcosystemConfigError {
    /// A single directive line was syntactically or semantically invalid.
    Line {
        /// 1-based source line number.
        line: usize,
        /// Directive name.
        key: String,
        /// Diagnostic description.
        reason: String,
    },
    /// Cross-field configuration validation failed.
    Validation(String),
}

impl fmt::Display for EcosystemConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Line { line, key, reason } => {
                write!(f, "line {line}: invalid {key}: {reason}")
            }
            Self::Validation(reason) => write!(f, "invalid ecosystem configuration: {reason}"),
        }
    }
}

impl std::error::Error for EcosystemConfigError {}

fn line_err(line: usize, key: &str, reason: impl Into<String>) -> EcosystemConfigError {
    EcosystemConfigError::Line {
        line,
        key: key.to_owned(),
        reason: reason.into(),
    }
}

fn parse_bool(line: usize, key: &str, value: &str) -> Result<bool, EcosystemConfigError> {
    let lower = value.to_ascii_lowercase();
    if matches!(lower.as_str(), "yes" | "true" | "1") {
        Ok(true)
    } else if matches!(lower.as_str(), "no" | "false" | "0") {
        Ok(false)
    } else {
        Err(line_err(
            line,
            key,
            format!("expected yes/no, got '{value}'"),
        ))
    }
}

fn parse_ident(line: usize, key: &str, value: &str) -> Result<String, EcosystemConfigError> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_whitespace() || c == '\0') {
        return Err(line_err(
            line,
            key,
            format!("identifier must be non-empty without whitespace, got '{value}'"),
        ));
    }
    Ok(trimmed.to_owned())
}

fn parse_program(
    line: usize,
    key: &str,
    value: &str,
) -> Result<Option<String>, EcosystemConfigError> {
    if value.eq_ignore_ascii_case("none") {
        return Ok(None);
    }
    if !Path::new(value).is_absolute() || value.chars().any(|c| c.is_whitespace() || c == '\0') {
        return Err(line_err(
            line,
            key,
            format!("expected absolute path without whitespace or 'none', got '{value}'"),
        ));
    }
    Ok(Some(value.to_owned()))
}

fn parse_suspend_time(
    line: usize,
    key: &str,
    value: &str,
) -> Result<Option<Span>, EcosystemConfigError> {
    let upper = value.to_ascii_uppercase();
    if upper == "NONE" {
        return Ok(None);
    }
    if upper == "INFINITE" || upper == "UNLIMITED" {
        return Ok(Some(Span::UNLIMITED));
    }
    if !value.bytes().all(|b| b.is_ascii_digit()) || value.is_empty() {
        return Err(line_err(
            line,
            key,
            format!("expected non-negative seconds, NONE, or INFINITE, got '{value}'"),
        ));
    }
    let secs: i64 = value
        .parse()
        .map_err(|_| line_err(line, key, format!("seconds out of range: '{value}'")))?;
    if secs == 0 {
        return Ok(None);
    }
    if secs > MAX_RESUME_TIMEOUT_SECS * 365 {
        return Err(line_err(
            line,
            key,
            format!("suspend time exceeds safe bound: '{value}'"),
        ));
    }
    Ok(Some(Span::from_secs(secs)))
}

fn parse_resume_timeout(line: usize, key: &str, value: &str) -> Result<Span, EcosystemConfigError> {
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(line_err(
            line,
            key,
            format!("expected integer seconds in 1..={MAX_RESUME_TIMEOUT_SECS}, got '{value}'"),
        ));
    }
    let secs: i64 = value
        .parse()
        .map_err(|_| line_err(line, key, format!("timeout out of range: '{value}'")))?;
    if !(1..=MAX_RESUME_TIMEOUT_SECS).contains(&secs) {
        return Err(line_err(
            line,
            key,
            format!("timeout must be in 1..={MAX_RESUME_TIMEOUT_SECS}, got '{value}'"),
        ));
    }
    Ok(Span::from_secs(secs))
}

fn parse_rate(line: usize, key: &str, value: &str) -> Result<u32, EcosystemConfigError> {
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(line_err(
            line,
            key,
            format!("expected non-negative integer rate, got '{value}'"),
        ));
    }
    value
        .parse()
        .map_err(|_| line_err(line, key, format!("rate out of range: '{value}'")))
}

fn parse_burst_buffer_type(
    line: usize,
    key: &str,
    value: &str,
) -> Result<Option<String>, EcosystemConfigError> {
    let lower = value.to_ascii_lowercase();
    if lower == "none" || lower == "burst_buffer/none" {
        return Ok(None);
    }
    let Some(plugin) = lower.strip_prefix("burst_buffer/") else {
        return Err(line_err(
            line,
            key,
            format!("expected 'burst_buffer/<plugin>' or 'none', got '{value}'"),
        ));
    };
    let valid = !plugin.is_empty()
        && plugin
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if !valid {
        return Err(line_err(
            line,
            key,
            format!("invalid burst-buffer plugin suffix '{plugin}'"),
        ));
    }
    Ok(Some(lower))
}

fn parse_remote_licenses(
    line: usize,
    key: &str,
    value: &str,
) -> Result<Vec<RemoteLicenseConfig>, EcosystemConfigError> {
    let mut remote = Vec::new();
    let mut seen = BTreeSet::new();
    for entry in value.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let (resource, count) = match entry.rsplit_once(':') {
            Some((res, raw_count)) => {
                if raw_count.is_empty() || !raw_count.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(line_err(
                        line,
                        key,
                        format!("invalid license count in '{entry}'"),
                    ));
                }
                let parsed: u32 = raw_count.parse().map_err(|_| {
                    line_err(
                        line,
                        key,
                        format!("license count out of range in '{entry}'"),
                    )
                })?;
                (res, parsed)
            }
            None => (entry, 1),
        };
        let Some((name, server)) = resource.split_once('@') else {
            if resource.is_empty() {
                return Err(line_err(
                    line,
                    key,
                    format!("empty license name in '{entry}'"),
                ));
            }
            continue;
        };
        if name.is_empty()
            || server.is_empty()
            || server.contains('@')
            || name.chars().any(char::is_whitespace)
            || server.chars().any(char::is_whitespace)
        {
            return Err(line_err(
                line,
                key,
                format!("invalid remote license specification '{entry}'"),
            ));
        }
        let name_l = name.to_ascii_lowercase();
        let server_l = server.to_ascii_lowercase();
        if !seen.insert((name_l.clone(), server_l.clone())) {
            return Err(line_err(
                line,
                key,
                format!("duplicate remote license '{name_l}@{server_l}'"),
            ));
        }
        remote.push(RemoteLicenseConfig {
            name: name_l,
            server: server_l,
            count,
        });
    }
    Ok(remote)
}

/// Validate cross-field invariants on a parsed [`EcosystemConfig`].
///
/// # Errors
///
/// Returns [`EcosystemConfigError::Validation`] if active power-saving lacks
/// suspend/resume programs, paths or identifiers are malformed, or remote
/// license definitions contain invalid fields.
pub fn validate_ecosystem_config(config: &EcosystemConfig) -> Result<(), EcosystemConfigError> {
    if let Some(def) = &config.def_wckey
        && (def.is_empty() || def.chars().any(|c| c.is_whitespace() || c == '\0'))
    {
        return Err(EcosystemConfigError::Validation(format!(
            "DefWCKey '{def}' is invalid"
        )));
    }
    for (label, prog) in [
        ("SuspendProgram", &config.suspend_program),
        ("ResumeProgram", &config.resume_program),
    ] {
        if let Some(path) = prog
            && (!Path::new(path).is_absolute()
                || path.chars().any(|c| c.is_whitespace() || c == '\0'))
        {
            return Err(EcosystemConfigError::Validation(format!(
                "{label} '{path}' must be an absolute path without whitespace"
            )));
        }
    }
    let suspend_active = config
        .suspend_time
        .is_some_and(|s| s.0 > 0 && !s.is_unlimited());
    if suspend_active && (config.suspend_program.is_none() || config.resume_program.is_none()) {
        return Err(EcosystemConfigError::Validation(
            "SuspendTime requires both SuspendProgram and ResumeProgram".to_owned(),
        ));
    }
    if config.resume_timeout.0 <= 0 || config.resume_timeout.0 > MAX_RESUME_TIMEOUT_SECS * 1000 {
        return Err(EcosystemConfigError::Validation(format!(
            "ResumeTimeout must be in 1..={MAX_RESUME_TIMEOUT_SECS} seconds"
        )));
    }
    for lic in &config.remote_licenses {
        if lic.name.is_empty()
            || lic.server.is_empty()
            || lic.name.chars().any(char::is_whitespace)
            || lic.server.chars().any(char::is_whitespace)
        {
            return Err(EcosystemConfigError::Validation(format!(
                "invalid remote license '{}@{}'",
                lic.name, lic.server
            )));
        }
    }
    Ok(())
}

/// Parse ecosystem-related directives from `slurm.conf` text, ignoring unrelated lines.
///
/// # Errors
///
/// Returns [`EcosystemConfigError`] if any recognized ecosystem directive has an invalid
/// value or if cross-field validation fails.
pub fn parse_ecosystem_config(text: &str) -> Result<EcosystemConfig, EcosystemConfigError> {
    let mut cfg = EcosystemConfig::default();
    for (idx, raw_line) in text.lines().enumerate() {
        let line_no = idx + 1;
        let without_comment = raw_line.split('#').next().unwrap_or_default().trim();
        if without_comment.is_empty() {
            continue;
        }
        let Some((raw_key, raw_value)) = without_comment.split_once('=') else {
            continue;
        };
        let key = raw_key.trim();
        let value = raw_value.trim();
        match key.to_ascii_lowercase().as_str() {
            "trackwckey" => cfg.track_wckey = parse_bool(line_no, key, value)?,
            "defwckey" => cfg.def_wckey = Some(parse_ident(line_no, key, value)?),
            "suspendprogram" => cfg.suspend_program = parse_program(line_no, key, value)?,
            "resumeprogram" => cfg.resume_program = parse_program(line_no, key, value)?,
            "suspendtime" => cfg.suspend_time = parse_suspend_time(line_no, key, value)?,
            "resumetimeout" => cfg.resume_timeout = parse_resume_timeout(line_no, key, value)?,
            "suspendrate" => cfg.suspend_rate = parse_rate(line_no, key, value)?,
            "resumerate" => cfg.resume_rate = parse_rate(line_no, key, value)?,
            "burstbuffertype" => {
                cfg.burst_buffer_type = parse_burst_buffer_type(line_no, key, value)?;
            }
            "licenses" => {
                let mut parsed = parse_remote_licenses(line_no, key, value)?;
                cfg.remote_licenses.append(&mut parsed);
            }
            _ => {}
        }
    }
    validate_ecosystem_config(&cfg)?;
    Ok(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_ecosystem_directives_and_remote_licenses() -> Result<(), EcosystemConfigError> {
        let conf = "\
# Cluster header ignored
ClusterName=eco
TrackWCKey=yes
DefWCKey=general
SuspendProgram=/usr/sbin/slurm-suspend
ResumeProgram=/usr/sbin/slurm-resume
SuspendTime=300
ResumeTimeout=120
SuspendRate=10
ResumeRate=20
BurstBufferType=burst_buffer/datawarp
Licenses=matlab:4,fluent@licdb:8,abaqus@Flex1:2
";
        let cfg = parse_ecosystem_config(conf)?;
        assert!(cfg.track_wckey);
        assert_eq!(cfg.def_wckey.as_deref(), Some("general"));
        assert_eq!(
            cfg.suspend_program.as_deref(),
            Some("/usr/sbin/slurm-suspend")
        );
        assert_eq!(
            cfg.resume_program.as_deref(),
            Some("/usr/sbin/slurm-resume")
        );
        assert_eq!(cfg.suspend_time, Some(Span::from_secs(300)));
        assert_eq!(cfg.resume_timeout, Span::from_secs(120));
        assert_eq!(cfg.suspend_rate, 10);
        assert_eq!(cfg.resume_rate, 20);
        assert_eq!(
            cfg.burst_buffer_type.as_deref(),
            Some("burst_buffer/datawarp")
        );
        assert_eq!(
            cfg.remote_licenses,
            vec![
                RemoteLicenseConfig {
                    name: "fluent".to_owned(),
                    server: "licdb".to_owned(),
                    count: 8,
                },
                RemoteLicenseConfig {
                    name: "abaqus".to_owned(),
                    server: "flex1".to_owned(),
                    count: 2,
                },
            ]
        );
        Ok(())
    }

    #[test]
    fn disables_optional_directives_cleanly() -> Result<(), EcosystemConfigError> {
        let conf = "\
TrackWCKey=no
SuspendTime=INFINITE
SuspendProgram=none
ResumeProgram=NONE
BurstBufferType=burst_buffer/none
";
        let cfg = parse_ecosystem_config(conf)?;
        assert!(!cfg.track_wckey);
        assert_eq!(cfg.suspend_time, Some(Span::UNLIMITED));
        assert_eq!(cfg.suspend_program, None);
        assert_eq!(cfg.resume_program, None);
        assert_eq!(cfg.burst_buffer_type, None);
        Ok(())
    }

    #[test]
    fn rejects_invalid_ecosystem_directives() {
        for bad in [
            "TrackWCKey=maybe",
            "DefWCKey=bad key",
            "SuspendProgram=relative/bin",
            "ResumeProgram=/tmp/has space",
            "SuspendTime=-5",
            "SuspendTime=300",
            "ResumeTimeout=0",
            "ResumeTimeout=86401",
            "SuspendRate=-1",
            "ResumeRate=fast",
            "BurstBufferType=invalid/dw",
            "Licenses=fluent@db:notanumber",
            "Licenses=fluent@db:1,fluent@db:2",
            "Licenses=@db:2",
            "Licenses=fluent@:2",
        ] {
            assert!(
                parse_ecosystem_config(bad).is_err(),
                "expected rejection for: {bad}"
            );
        }
    }
}
