//! Multi-controller High-Availability configuration settings and directive parsing.
//!
//! Defines typed [`HaSettings`] shared by the `slurm.conf` directive parser
//! ([`parse_ha_directives`]) and the unified TOML `[ha]` loader.

use std::collections::BTreeSet;
use std::fmt;

/// Default controller TCP port when omitted from an endpoint declaration.
pub const DEFAULT_CONTROLLER_PORT: u16 = 6817;

/// Default leader lease duration in milliseconds.
pub const DEFAULT_HA_LEASE_MS: u64 = 5_000;

/// Default leader heartbeat interval in milliseconds.
pub const DEFAULT_HA_HEARTBEAT_MS: u64 = 1_000;

/// Upper bound on configured controller endpoints.
pub const MAX_HA_CONTROLLERS: usize = 16;

/// Upper bound on configured read-replica endpoints.
pub const MAX_HA_READ_REPLICAS: usize = 64;

/// Upper bound on a single host, address, or endpoint token.
pub const MAX_ENDPOINT_LEN: usize = 256;

/// One controller endpoint parsed from `SlurmctldHost` or `[ha].controllers`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControllerEndpoint {
    /// Logical host name (e.g., `ctl1`).
    pub host: String,
    /// Optional explicit connect address (e.g., `10.0.0.1` or `::1`).
    pub addr: Option<String>,
    /// TCP port (`1..=65535`).
    pub port: u16,
}

impl ControllerEndpoint {
    /// Return the normalized `host:port` (or `[ipv6]:port`) address used to connect.
    #[must_use]
    pub fn connect_addr(&self) -> String {
        let target = self.addr.as_deref().unwrap_or(&self.host);
        if target.contains(':') && !target.starts_with('[') {
            format!("[{target}]:{}", self.port)
        } else {
            format!("{target}:{}", self.port)
        }
    }

    fn identity_key(&self) -> (String, Option<String>, u16) {
        (
            self.host.to_ascii_lowercase(),
            self.addr.as_deref().map(str::to_ascii_lowercase),
            self.port,
        )
    }
}

/// Validated multi-controller High-Availability configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HaSettings {
    /// Ordered controller endpoints (Primary candidate followed by standbys).
    pub controllers: Vec<ControllerEndpoint>,
    /// Leader lease duration in milliseconds (`> heartbeat_ms`).
    pub lease_ms: u64,
    /// Heartbeat interval in milliseconds (`> 0` and `< lease_ms`).
    pub heartbeat_ms: u64,
    /// Optional read-replica endpoints (`host:port` or Unix paths).
    pub read_replicas: Vec<String>,
    /// Optional witness arbiter endpoint for 2-node tie breaking.
    pub witness: Option<String>,
}

impl Default for HaSettings {
    fn default() -> Self {
        Self {
            controllers: Vec::new(),
            lease_ms: DEFAULT_HA_LEASE_MS,
            heartbeat_ms: DEFAULT_HA_HEARTBEAT_MS,
            read_replicas: Vec::new(),
            witness: None,
        }
    }
}

/// Validation or parse failure for HA controller configuration.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HaConfigError {
    /// No controller endpoint was configured.
    EmptyControllers,
    /// More than [`MAX_HA_CONTROLLERS`] controllers were declared.
    TooManyControllers {
        /// Number of controllers provided.
        count: usize,
        /// Maximum allowed count.
        max: usize,
    },
    /// More than [`MAX_HA_READ_REPLICAS`] read replicas were declared.
    TooManyReadReplicas {
        /// Number of read replicas provided.
        count: usize,
        /// Maximum allowed count.
        max: usize,
    },
    /// A controller endpoint specification was empty or malformed.
    InvalidController(String),
    /// A port value was zero or unparseable.
    InvalidPort(String),
    /// Duplicate controller endpoint encountered during strict validation.
    DuplicateController(String),
    /// A read-replica endpoint was empty or contained invalid characters.
    InvalidReadReplica(String),
    /// Duplicate read-replica endpoint encountered during strict validation.
    DuplicateReadReplica(String),
    /// The witness endpoint was empty or contained invalid characters.
    InvalidWitness(String),
    /// `lease_ms` or `heartbeat_ms` was zero or unparseable.
    InvalidTiming(String),
    /// `heartbeat_ms` must be strictly less than `lease_ms`.
    HeartbeatNotLessThanLease {
        /// Configured heartbeat interval in milliseconds.
        heartbeat_ms: u64,
        /// Configured lease duration in milliseconds.
        lease_ms: u64,
    },
    /// An HA key inside `SlurmctldParameters` was missing its value or invalid.
    InvalidParameter(String),
}

impl fmt::Display for HaConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyControllers => {
                f.write_str("HA configuration requires at least one controller")
            }
            Self::TooManyControllers { count, max } => {
                write!(f, "too many HA controllers ({count} > max {max})")
            }
            Self::TooManyReadReplicas { count, max } => {
                write!(f, "too many HA read replicas ({count} > max {max})")
            }
            Self::InvalidController(spec) => write!(f, "invalid HA controller endpoint: {spec}"),
            Self::InvalidPort(port) => write!(f, "invalid HA controller port: {port}"),
            Self::DuplicateController(addr) => {
                write!(f, "duplicate HA controller endpoint: {addr}")
            }
            Self::InvalidReadReplica(spec) => {
                write!(f, "invalid HA read-replica endpoint: {spec}")
            }
            Self::DuplicateReadReplica(addr) => {
                write!(f, "duplicate HA read-replica endpoint: {addr}")
            }
            Self::InvalidWitness(spec) => write!(f, "invalid HA witness endpoint: {spec}"),
            Self::InvalidTiming(msg) => write!(f, "invalid HA timing parameter: {msg}"),
            Self::HeartbeatNotLessThanLease {
                heartbeat_ms,
                lease_ms,
            } => write!(
                f,
                "HA heartbeat_ms ({heartbeat_ms}) must be strictly less than lease_ms ({lease_ms})"
            ),
            Self::InvalidParameter(msg) => write!(f, "invalid HA SlurmctldParameters: {msg}"),
        }
    }
}

impl std::error::Error for HaConfigError {}

fn is_valid_token(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= MAX_ENDPOINT_LEN
        && !text.chars().any(|c| c.is_control() || c.is_whitespace())
}

fn split_host_port(spec: &str, default_port: u16) -> Result<(String, u16), HaConfigError> {
    let trimmed = spec.trim();
    if !is_valid_token(trimmed) {
        return Err(HaConfigError::InvalidController(spec.to_owned()));
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        let Some((host, tail)) = rest.split_once(']') else {
            return Err(HaConfigError::InvalidController(spec.to_owned()));
        };
        if !is_valid_token(host) {
            return Err(HaConfigError::InvalidController(spec.to_owned()));
        }
        if tail.is_empty() {
            return Ok((host.to_owned(), default_port));
        }
        let Some(port_str) = tail.strip_prefix(':') else {
            return Err(HaConfigError::InvalidController(spec.to_owned()));
        };
        let port = parse_nonzero_port(port_str)?;
        return Ok((host.to_owned(), port));
    }
    if let Some((host, port_str)) = trimmed.rsplit_once(':')
        && !host.contains(':')
    {
        if !is_valid_token(host) {
            return Err(HaConfigError::InvalidController(spec.to_owned()));
        }
        let port = parse_nonzero_port(port_str)?;
        return Ok((host.to_owned(), port));
    }
    Ok((trimmed.to_owned(), default_port))
}

fn parse_nonzero_port(port_str: &str) -> Result<u16, HaConfigError> {
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(HaConfigError::InvalidPort(port_str.to_owned()));
    }
    let port: u16 = port_str
        .parse()
        .map_err(|_| HaConfigError::InvalidPort(port_str.to_owned()))?;
    if port == 0 {
        return Err(HaConfigError::InvalidPort(port_str.to_owned()));
    }
    Ok(port)
}

/// Parse one `SlurmctldHost` value (`host`, `host:port`, `host(addr)`, or `host(addr:port)`).
///
/// # Errors
///
/// Returns [`HaConfigError::InvalidController`] or [`HaConfigError::InvalidPort`] if the
/// host, optional address, or port is empty, malformed, oversized, or zero.
pub fn parse_controller_endpoint(
    spec: &str,
    default_port: u16,
) -> Result<ControllerEndpoint, HaConfigError> {
    if default_port == 0 {
        return Err(HaConfigError::InvalidPort("0".to_owned()));
    }
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err(HaConfigError::InvalidController(spec.to_owned()));
    }
    if let Some((host_part, rest)) = trimmed.split_once('(') {
        let Some(addr_part) = rest.strip_suffix(')') else {
            return Err(HaConfigError::InvalidController(spec.to_owned()));
        };
        let host = host_part.trim();
        let addr_raw = addr_part.trim();
        if !is_valid_token(host) || !is_valid_token(addr_raw) {
            return Err(HaConfigError::InvalidController(spec.to_owned()));
        }
        let (addr, port) = split_host_port(addr_raw, default_port)?;
        return Ok(ControllerEndpoint {
            host: host.to_owned(),
            addr: Some(addr),
            port,
        });
    }
    if trimmed.contains(')') {
        return Err(HaConfigError::InvalidController(spec.to_owned()));
    }
    let (host, port) = split_host_port(trimmed, default_port)?;
    Ok(ControllerEndpoint {
        host,
        addr: None,
        port,
    })
}

impl HaSettings {
    /// Validate all HA fields, bounds, timing relations, and uniqueness constraints.
    ///
    /// # Errors
    ///
    /// Returns [`HaConfigError`] if controller or replica lists are empty/oversized/duplicated,
    /// any host/addr/replica/witness token is invalid, any port is zero, or
    /// `heartbeat_ms == 0 || lease_ms == 0 || heartbeat_ms >= lease_ms`.
    pub fn validate(&self) -> Result<(), HaConfigError> {
        if self.controllers.is_empty() {
            return Err(HaConfigError::EmptyControllers);
        }
        if self.controllers.len() > MAX_HA_CONTROLLERS {
            return Err(HaConfigError::TooManyControllers {
                count: self.controllers.len(),
                max: MAX_HA_CONTROLLERS,
            });
        }
        if self.read_replicas.len() > MAX_HA_READ_REPLICAS {
            return Err(HaConfigError::TooManyReadReplicas {
                count: self.read_replicas.len(),
                max: MAX_HA_READ_REPLICAS,
            });
        }
        if self.heartbeat_ms == 0 {
            return Err(HaConfigError::InvalidTiming(
                "heartbeat_ms must be greater than zero".to_owned(),
            ));
        }
        if self.lease_ms == 0 {
            return Err(HaConfigError::InvalidTiming(
                "lease_ms must be greater than zero".to_owned(),
            ));
        }
        if self.heartbeat_ms >= self.lease_ms {
            return Err(HaConfigError::HeartbeatNotLessThanLease {
                heartbeat_ms: self.heartbeat_ms,
                lease_ms: self.lease_ms,
            });
        }

        let mut seen_controllers = BTreeSet::new();
        for ctl in &self.controllers {
            if !is_valid_token(&ctl.host) {
                return Err(HaConfigError::InvalidController(ctl.host.clone()));
            }
            if let Some(addr) = &ctl.addr
                && !is_valid_token(addr)
            {
                return Err(HaConfigError::InvalidController(addr.clone()));
            }
            if ctl.port == 0 {
                return Err(HaConfigError::InvalidPort("0".to_owned()));
            }
            if !seen_controllers.insert(ctl.identity_key()) {
                return Err(HaConfigError::DuplicateController(ctl.connect_addr()));
            }
        }

        let mut seen_replicas = BTreeSet::new();
        for replica in &self.read_replicas {
            if !is_valid_token(replica) {
                return Err(HaConfigError::InvalidReadReplica(replica.clone()));
            }
            if !seen_replicas.insert(replica.to_ascii_lowercase()) {
                return Err(HaConfigError::DuplicateReadReplica(replica.clone()));
            }
        }

        if let Some(witness) = &self.witness
            && !is_valid_token(witness)
        {
            return Err(HaConfigError::InvalidWitness(witness.clone()));
        }

        Ok(())
    }
}

#[derive(Default)]
struct HaParams {
    saw_ha_param: bool,
    lease_ms: Option<u64>,
    heartbeat_ms: Option<u64>,
    read_replicas: Vec<String>,
    witness: Option<String>,
}

fn parse_ms_value(name: &str, raw: &str) -> Result<u64, HaConfigError> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(HaConfigError::InvalidParameter(format!("{name}={raw}")));
    }
    let ms: u64 = raw
        .parse()
        .map_err(|_| HaConfigError::InvalidParameter(format!("{name}={raw}")))?;
    if ms == 0 {
        return Err(HaConfigError::InvalidTiming(format!(
            "{name} must be greater than zero"
        )));
    }
    Ok(ms)
}

fn push_unique_replica(
    target: &mut Vec<String>,
    seen: &mut BTreeSet<String>,
    raw: &str,
) -> Result<(), HaConfigError> {
    let trimmed = raw.trim();
    if !is_valid_token(trimmed) {
        return Err(HaConfigError::InvalidReadReplica(raw.to_owned()));
    }
    if seen.insert(trimmed.to_ascii_lowercase()) {
        if target.len() >= MAX_HA_READ_REPLICAS {
            return Err(HaConfigError::TooManyReadReplicas {
                count: target.len() + 1,
                max: MAX_HA_READ_REPLICAS,
            });
        }
        target.push(trimmed.to_owned());
    }
    Ok(())
}

fn parse_ha_parameters(value: &str) -> Result<HaParams, HaConfigError> {
    let mut parsed = HaParams::default();
    let mut seen_replicas = BTreeSet::new();
    let mut in_read_replicas = false;

    for item in value.split(',') {
        let token = item.trim();
        if token.is_empty() {
            continue;
        }
        if let Some((raw_key, raw_val)) = token.split_once('=') {
            in_read_replicas = false;
            let key = raw_key.trim().to_ascii_lowercase();
            let val = raw_val.trim();
            match key.as_str() {
                "ha_lease_ms" => {
                    parsed.saw_ha_param = true;
                    parsed.lease_ms = Some(parse_ms_value("ha_lease_ms", val)?);
                }
                "ha_heartbeat_ms" => {
                    parsed.saw_ha_param = true;
                    parsed.heartbeat_ms = Some(parse_ms_value("ha_heartbeat_ms", val)?);
                }
                "read_replicas" => {
                    parsed.saw_ha_param = true;
                    in_read_replicas = true;
                    if val.is_empty() {
                        return Err(HaConfigError::InvalidParameter(
                            "read_replicas requires at least one endpoint".to_owned(),
                        ));
                    }
                    for ep in val.split([';', '|']) {
                        if !ep.trim().is_empty() {
                            push_unique_replica(&mut parsed.read_replicas, &mut seen_replicas, ep)?;
                        }
                    }
                }
                "ha_witness" | "witness" => {
                    parsed.saw_ha_param = true;
                    if !is_valid_token(val) {
                        return Err(HaConfigError::InvalidWitness(val.to_owned()));
                    }
                    parsed.witness = Some(val.to_owned());
                }
                _ => {
                    // Non-HA SlurmctldParameters entries are ignored for Slurm compatibility.
                }
            }
        } else if in_read_replicas && token.contains(':') {
            push_unique_replica(&mut parsed.read_replicas, &mut seen_replicas, token)?;
        } else {
            in_read_replicas = false;
        }
    }

    Ok(parsed)
}

/// Inspect a `SlurmctldParameters` value when evaluating unused `slurm.conf` directives.
///
/// Returns `None` if valid HA parameters are present, `Some((false, ...))` for non-HA
/// parameters, or `Some((true, ...))` if an HA directive is malformed.
pub(crate) fn validate_slurmctld_parameters(value: &str) -> Option<(bool, &'static str)> {
    match parse_ha_parameters(value) {
        Ok(params) if params.saw_ha_param => {
            if let (Some(hb), Some(lease)) = (params.heartbeat_ms, params.lease_ms)
                && hb >= lease
            {
                return Some((true, "ha_heartbeat_ms must be less than ha_lease_ms"));
            }
            None
        }
        Ok(_) => Some((false, "has no effect in purr")),
        Err(_) => Some((true, "invalid HA SlurmctldParameters value")),
    }
}

/// Parse `slurm.conf`-style HA directives into validated [`HaSettings`].
///
/// Accepts multiple `SlurmctldHost` entries (`host`, `host:port`, `host(addr)`,
/// `host(addr:port)`), optional `SlurmctldPort`, and `SlurmctldParameters` containing
/// `ha_lease_ms=...`, `ha_heartbeat_ms=...`, `read_replicas=...` (`;`, `|`, or comma
/// separated), and `ha_witness=...`. Duplicate identical controllers and replicas are
/// deduplicated while preserving declaration order.
///
/// # Errors
///
/// Returns [`HaConfigError`] if no controllers are provided, counts exceed bounds, any
/// endpoint or port is invalid, or `heartbeat_ms >= lease_ms`.
pub fn parse_ha_directives(directives: &[(&str, &str)]) -> Result<HaSettings, HaConfigError> {
    let mut default_port = DEFAULT_CONTROLLER_PORT;
    let mut raw_hosts = Vec::new();
    let mut settings = HaSettings::default();
    let mut seen_replicas = BTreeSet::new();

    for (raw_key, raw_val) in directives {
        let key = raw_key.trim().to_ascii_lowercase();
        let val = raw_val.trim();
        match key.as_str() {
            "slurmctldport" => {
                let first = val.split_once('-').map_or(val, |(p, _)| p.trim());
                default_port = parse_nonzero_port(first)?;
            }
            "slurmctldhost" | "controlmachine" => {
                raw_hosts.push(val);
            }
            "slurmctldparameters" => {
                let params = parse_ha_parameters(val)?;
                if let Some(lease) = params.lease_ms {
                    settings.lease_ms = lease;
                }
                if let Some(hb) = params.heartbeat_ms {
                    settings.heartbeat_ms = hb;
                }
                for replica in params.read_replicas {
                    push_unique_replica(&mut settings.read_replicas, &mut seen_replicas, &replica)?;
                }
                if let Some(witness) = params.witness {
                    settings.witness = Some(witness);
                }
            }
            _ => {}
        }
    }

    let mut seen_controllers = BTreeSet::new();
    for spec in raw_hosts {
        let ep = parse_controller_endpoint(spec, default_port)?;
        if seen_controllers.insert(ep.identity_key()) {
            if settings.controllers.len() >= MAX_HA_CONTROLLERS {
                return Err(HaConfigError::TooManyControllers {
                    count: settings.controllers.len() + 1,
                    max: MAX_HA_CONTROLLERS,
                });
            }
            settings.controllers.push(ep);
        }
    }

    settings.validate()?;
    Ok(settings)
}

/// Maximum configuration file size read by [`parse_ha_settings_from_config`] (`1 MiB`).
const MAX_HA_CONFIG_BYTES: u64 = 1 << 20;

/// Parse HA settings from a `slurm.conf` or unified `.toml` configuration file.
///
/// Returns `None` if the file cannot be read, exceeds `1 MiB`, contains no controller entries,
/// or fails HA validation.
#[must_use]
pub fn parse_ha_settings_from_config(path: &std::path::Path) -> Option<HaSettings> {
    use std::io::Read as _;
    let mut text = String::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX_HA_CONFIG_BYTES + 1)
        .read_to_string(&mut text)
        .ok()?;
    if text.len() as u64 > MAX_HA_CONFIG_BYTES {
        return None;
    }
    if path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"))
    {
        crate::unified::parse_toml_ha_settings(&text)
    } else {
        parse_slurm_conf_ha_settings(&text)
    }
}

/// Parse validated [`HaSettings`] from `slurm.conf` text (supporting `SlurmctldHost`,
/// `ControlMachine`/`ControlAddr`, `BackupController`/`BackupAddr`, `SlurmctldPort`, and
/// `SlurmctldParameters`, with `\#` escape and line-continuation handling).
#[must_use]
pub fn parse_slurm_conf_ha_settings(text: &str) -> Option<HaSettings> {
    let mut owned: Vec<(String, String)> = Vec::new();
    let mut control_machine: Option<String> = None;
    let mut control_addr: Option<String> = None;
    let mut backup_controller: Option<String> = None;
    let mut backup_addr: Option<String> = None;
    let mut logical = String::new();

    for raw in text.lines() {
        let stripped = crate::syntax::without_comment(raw);
        let trimmed = stripped.trim_end();
        if let Some(prefix) = trimmed.strip_suffix('\\') {
            logical.push_str(prefix);
            logical.push(' ');
            continue;
        }
        logical.push_str(trimmed);
        let line = std::mem::take(&mut logical);
        if line.trim().is_empty() {
            continue;
        }
        let Ok(kv_pairs) = crate::syntax::pairs(line.trim()) else {
            continue;
        };
        for (key, value) in kv_pairs {
            match key.to_ascii_lowercase().as_str() {
                "slurmctldhost" | "slurmctldport" | "slurmctldparameters" => {
                    owned.push((key, value));
                }
                "controlmachine" => control_machine = Some(value),
                "controladdr" | "slurmctldaddr" => control_addr = Some(value),
                "backupcontroller" => backup_controller = Some(value),
                "backupaddr" => backup_addr = Some(value),
                _ => {}
            }
        }
    }
    if !logical.trim().is_empty()
        && let Ok(kv_pairs) = crate::syntax::pairs(logical.trim())
    {
        for (key, value) in kv_pairs {
            match key.to_ascii_lowercase().as_str() {
                "slurmctldhost" | "slurmctldport" | "slurmctldparameters" => {
                    owned.push((key, value));
                }
                "controlmachine" => control_machine = Some(value),
                "controladdr" | "slurmctldaddr" => control_addr = Some(value),
                "backupcontroller" => backup_controller = Some(value),
                "backupaddr" => backup_addr = Some(value),
                _ => {}
            }
        }
    }
    for (host, addr) in [
        (control_machine, control_addr),
        (backup_controller, backup_addr),
    ] {
        if let Some(host) = host {
            let spec = match addr {
                Some(addr) if !host.contains('(') => format!("{host}({addr})"),
                _ => host,
            };
            owned.push(("SlurmctldHost".to_owned(), spec));
        }
    }
    let refs: Vec<(&str, &str)> = owned
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    parse_ha_directives(&refs).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_multi_controller_directives_and_deduplicates() {
        let directives = [
            ("SlurmctldPort", "6820-6822"),
            ("SlurmctldHost", "ctl1(10.0.0.1)"),
            ("SlurmctldHost", "ctl2:6825"),
            ("SlurmctldHost", "ctl1(10.0.0.1:6820)"),
            ("SlurmctldHost", "ctl3([::1]:6821)"),
            (
                "SlurmctldParameters",
                "enable_configless,ha_lease_ms=4000,ha_heartbeat_ms=500,read_replicas=rep1:6830;rep2:6830,rep3:6830,rep1:6830,ha_witness=wit1:6840",
            ),
        ];
        let parsed = parse_ha_directives(&directives);
        assert!(parsed.is_ok(), "unexpected error: {parsed:?}");
        let Ok(cfg) = parsed else {
            return;
        };
        assert_eq!(cfg.controllers.len(), 3);
        assert_eq!(cfg.controllers[0].connect_addr(), "10.0.0.1:6820");
        assert_eq!(cfg.controllers[1].connect_addr(), "ctl2:6825");
        assert_eq!(cfg.controllers[2].connect_addr(), "[::1]:6821");
        assert_eq!(cfg.lease_ms, 4000);
        assert_eq!(cfg.heartbeat_ms, 500);
        assert_eq!(
            cfg.read_replicas,
            vec!["rep1:6830", "rep2:6830", "rep3:6830"]
        );
        assert_eq!(cfg.witness.as_deref(), Some("wit1:6840"));
    }

    #[test]
    fn rejects_invalid_timing_ports_duplicates_and_bounds() {
        assert_eq!(
            parse_ha_directives(&[("SlurmctldParameters", "ha_lease_ms=4000")]),
            Err(HaConfigError::EmptyControllers)
        );
        assert!(matches!(
            parse_ha_directives(&[
                ("SlurmctldHost", "ctl1"),
                (
                    "SlurmctldParameters",
                    "ha_lease_ms=1000,ha_heartbeat_ms=1000"
                ),
            ]),
            Err(HaConfigError::HeartbeatNotLessThanLease { .. })
        ));
        assert!(matches!(
            parse_ha_directives(&[("SlurmctldHost", "ctl1:0")]),
            Err(HaConfigError::InvalidPort(_))
        ));
        assert!(matches!(
            parse_ha_directives(&[("SlurmctldHost", "ctl1()")]),
            Err(HaConfigError::InvalidController(_))
        ));
        assert!(matches!(
            parse_ha_directives(&[("SlurmctldHost", "ctl1(10.0.0.1")]),
            Err(HaConfigError::InvalidController(_))
        ));

        let dup_cfg = HaSettings {
            controllers: vec![
                ControllerEndpoint {
                    host: "ctl1".into(),
                    addr: None,
                    port: 6817,
                },
                ControllerEndpoint {
                    host: "CTL1".into(),
                    addr: None,
                    port: 6817,
                },
            ],
            ..HaSettings::default()
        };
        assert!(matches!(
            dup_cfg.validate(),
            Err(HaConfigError::DuplicateController(_))
        ));

        let dup_rep = HaSettings {
            controllers: vec![ControllerEndpoint {
                host: "ctl1".into(),
                addr: None,
                port: 6817,
            }],
            read_replicas: vec!["r1:6820".into(), "R1:6820".into()],
            ..HaSettings::default()
        };
        assert!(matches!(
            dup_rep.validate(),
            Err(HaConfigError::DuplicateReadReplica(_))
        ));

        let too_many_ctls = (0..=MAX_HA_CONTROLLERS)
            .map(|i| ControllerEndpoint {
                host: format!("ctl{i}"),
                addr: None,
                port: 6817,
            })
            .collect();
        assert!(matches!(
            HaSettings {
                controllers: too_many_ctls,
                ..HaSettings::default()
            }
            .validate(),
            Err(HaConfigError::TooManyControllers { .. })
        ));

        let too_many_reps = (0..=MAX_HA_READ_REPLICAS)
            .map(|i| format!("rep{i}:6820"))
            .collect();
        assert!(matches!(
            HaSettings {
                controllers: vec![ControllerEndpoint {
                    host: "ctl1".into(),
                    addr: None,
                    port: 6817,
                }],
                read_replicas: too_many_reps,
                ..HaSettings::default()
            }
            .validate(),
            Err(HaConfigError::TooManyReadReplicas { .. })
        ));
    }

    #[test]
    fn validates_pipe_separated_replicas_and_slurmctld_parameters() {
        let parsed = parse_ha_directives(&[
            ("SlurmctldHost", "ctl1"),
            (
                "SlurmctldParameters",
                "read_replicas=r1:6820|r2:6820,ha_heartbeat_ms=250,ha_lease_ms=1000",
            ),
        ]);
        assert!(parsed.is_ok(), "unexpected error: {parsed:?}");
        let Ok(cfg) = parsed else {
            return;
        };
        assert_eq!(cfg.read_replicas, vec!["r1:6820", "r2:6820"]);
        assert_eq!(
            validate_slurmctld_parameters("ha_lease_ms=2000,ha_heartbeat_ms=500"),
            None
        );
        assert_eq!(
            validate_slurmctld_parameters("enable_configless"),
            Some((false, "has no effect in purr"))
        );
        assert!(matches!(
            validate_slurmctld_parameters("ha_lease_ms=500,ha_heartbeat_ms=500"),
            Some((true, _))
        ));
        assert!(matches!(
            validate_slurmctld_parameters("ha_lease_ms=notanumber"),
            Some((true, _))
        ));
    }
}
