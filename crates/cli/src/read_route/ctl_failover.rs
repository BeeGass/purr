// GUARDRAIL-ALLOW(DESIGN-PARSE-DONT-VALIDATE): owner=T16.1.2 reason=CLI slurm.conf and env endpoint parsing validates raw OS string slices at boundary
//! Ordered multi-controller failover and causal `min_seq` barrier resolution for CLI RPCs.
//!
//! Single-controller defaults resolve to `[primary_socket]` with zero extra file reads or retry
//! overhead. When multiple `SlurmctldHost` entries, `BackupController`, `PURR_CONTROLLER_ENDPOINTS`,
//! or `PURR_HA_RUN_DIRS` are configured, [`ordered_controller_endpoints`] returns the deduplicated
//! ordered candidate list and [`FailoverPolicy`] governs bounded failover retries and
//! `NotLeader` redirect validation.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use purr_conf::{
    ControllerEndpoint, DEFAULT_CONTROLLER_PORT, DEFAULT_HA_HEARTBEAT_MS, DEFAULT_HA_LEASE_MS,
    HaSettings, parse_controller_endpoint, parse_ha_directives,
};
use purr_core::msg::ApiError;
use purr_net::paths;
use purr_net::retry::{DEFAULT_MAX_HOPS, Redirect, RedirectTracker};

use super::{ReadTarget, ReplicaStatus, select_read_target};

/// Comma-separated controller endpoints (Unix socket paths, run dirs, or `host:port`).
pub const CONTROLLER_ENDPOINTS_VAR: &str = "PURR_CONTROLLER_ENDPOINTS";

/// Comma-separated ordered run directories holding controller Unix sockets (`ctl.sock`).
pub const HA_RUN_DIRS_VAR: &str = "PURR_HA_RUN_DIRS";

/// Optional `u64` causal sequence barrier for read-your-writes routing.
pub const CAUSAL_MIN_SEQ_VAR: &str = "PURR_CAUSAL_MIN_SEQ";

/// Default backoff delay between failover retry rounds.
pub const DEFAULT_RETRY_BACKOFF: Duration = Duration::from_millis(25);

/// Default per-endpoint timeout budget during multi-controller failover.
pub const DEFAULT_FAILOVER_TIMEOUT: Duration = Duration::from_secs(5);

const MAX_CONFIG_BYTES: u64 = 1 << 20;

static OBSERVED_CAUSAL_SEQ: AtomicU64 = AtomicU64::new(0);

/// One candidate controller endpoint in failover priority order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControllerCandidate {
    /// Raw endpoint string (socket path, run-dir socket path, or `host:port`).
    pub endpoint: String,
    /// Local Unix socket path when reachable directly on this host.
    pub socket: Option<PathBuf>,
    /// Optional logical controller host name from `SlurmctldHost` / `BackupController`.
    pub host: Option<String>,
}

/// Failover policy governing multi-controller candidate retries and causal read barriers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FailoverPolicy {
    /// Ordered candidate controller sockets or logical addresses (Primary first).
    pub endpoints: Vec<String>,
    /// Maximum attempts across the candidate list before returning the final error.
    pub max_attempts: usize,
    /// Optional causal minimum sequence required on read-replica queries.
    pub causal_min_seq: Option<u64>,
    /// Per-endpoint patience before advancing to the next candidate on connection failure.
    pub per_endpoint_timeout: Duration,
    /// Backoff delay between full candidate rounds when all endpoints are temporarily down.
    pub retry_backoff: Duration,
}

impl FailoverPolicy {
    /// Construct a default failover policy from ordered `endpoints` and optional `causal_min_seq`.
    #[must_use]
    pub fn new(endpoints: Vec<String>, causal_min_seq: Option<u64>) -> Self {
        let max_attempts = endpoints.len().max(1).saturating_mul(3);
        Self {
            endpoints,
            max_attempts,
            causal_min_seq,
            per_endpoint_timeout: DEFAULT_FAILOVER_TIMEOUT,
            retry_backoff: DEFAULT_RETRY_BACKOFF,
        }
    }

    /// Build a [`FailoverPolicy`] from the current process environment and `primary_socket`.
    #[must_use]
    pub fn from_env(primary_socket: &Path, is_own: bool) -> Self {
        Self::from_env_with(primary_socket, is_own, &|name| std::env::var(name).ok())
    }

    /// Build a [`FailoverPolicy`] using an explicit environment lookup function.
    #[must_use]
    pub fn from_env_with(
        primary_socket: &Path,
        is_own: bool,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Self {
        let endpoints = ordered_controller_endpoints(primary_socket, is_own, env)
            .into_iter()
            .map(|c| c.endpoint)
            .collect();
        let min_seq = causal_min_seq_from_env(env).or_else(|| {
            let local = observed_causal_seq();
            (local > 0).then_some(local)
        });
        Self::new(endpoints, min_seq)
    }
}

/// Record a committed sequence number observed by this process as a monotonic causal watermark.
pub fn record_causal_seq(seq: u64) {
    let mut prev = OBSERVED_CAUSAL_SEQ.load(Ordering::Acquire);
    while seq > prev {
        match OBSERVED_CAUSAL_SEQ.compare_exchange_weak(
            prev,
            seq,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => break,
            Err(current) => prev = current,
        }
    }
}

/// Return the highest causal sequence recorded in this process.
#[must_use]
pub fn observed_causal_seq() -> u64 {
    OBSERVED_CAUSAL_SEQ.load(Ordering::Acquire)
}

/// Parse an optional `u64` causal sequence barrier from `PURR_CAUSAL_MIN_SEQ`.
#[must_use]
pub fn causal_min_seq_from_env(env: &dyn Fn(&str) -> Option<String>) -> Option<u64> {
    env(CAUSAL_MIN_SEQ_VAR)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse::<u64>().ok())
}

/// Select the freshest read target meeting the causal barrier from `PURR_CAUSAL_MIN_SEQ` (or the
/// process-local watermark), falling back to `primary` if replicas lag.
#[must_use]
pub fn select_failover_read_target(
    primary: &str,
    replicas: &[ReplicaStatus],
    env: &dyn Fn(&str) -> Option<String>,
    max_staleness_seq: u64,
) -> ReadTarget {
    let barrier = causal_min_seq_from_env(env).unwrap_or_else(observed_causal_seq);
    select_read_target(primary, replicas, barrier, max_staleness_seq)
}

/// Return ordered, deduplicated controller candidates from env vars, `slurm.conf`/`.toml`, and
/// `primary_socket`.
///
/// When `is_own` is `false`, returns only `primary_socket` so explicit remote cluster targets are
/// never redirected using local HA environment variables.
#[must_use]
pub fn ordered_controller_endpoints(
    primary_socket: &Path,
    is_own: bool,
    env: &dyn Fn(&str) -> Option<String>,
) -> Vec<ControllerCandidate> {
    if !is_own {
        return vec![local_socket_candidate(primary_socket.to_path_buf(), None)];
    }

    let mut out = Vec::new();
    let mut seen_sockets = BTreeSet::new();
    let mut seen_endpoints = BTreeSet::new();
    let run_dir = primary_socket.parent().unwrap_or_else(|| Path::new("."));

    let has_run_dir_env = env(paths::RUN_DIR_VAR).is_some_and(|v| !v.trim().is_empty());
    let mut env_candidates = Vec::new();

    if let Some(raw) = env(CONTROLLER_ENDPOINTS_VAR) {
        for item in raw.split(',') {
            let trimmed = item.trim();
            if trimmed.is_empty() {
                continue;
            }
            env_candidates.push(classify_endpoint_token(trimmed, run_dir));
        }
    }
    if let Some(raw) = env(HA_RUN_DIRS_VAR) {
        for item in raw.split(',') {
            let trimmed = item.trim();
            if trimmed.is_empty() {
                continue;
            }
            let sock = paths::controller(Path::new(trimmed));
            env_candidates.push(local_socket_candidate(sock, None));
        }
    }

    let prefer_env = !has_run_dir_env && !env_candidates.is_empty();
    if !prefer_env {
        push_unique(
            &mut out,
            &mut seen_sockets,
            &mut seen_endpoints,
            local_socket_candidate(primary_socket.to_path_buf(), None),
        );
    }
    for cand in env_candidates {
        push_unique(&mut out, &mut seen_sockets, &mut seen_endpoints, cand);
    }

    let conf_path = env("SLURM_CONF")
        .filter(|p| !p.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            let sys_sock = paths::controller(Path::new(paths::SYSTEM_RUN_DIR));
            (primary_socket == sys_sock).then(|| PathBuf::from("/etc/slurm/slurm.conf"))
        });
    if let Some(path) = conf_path
        && let Some(settings) = parse_ha_settings_from_config(&path)
    {
        for ctl in settings.controllers {
            let cand = candidate_from_controller_endpoint(&ctl, run_dir);
            push_unique(&mut out, &mut seen_sockets, &mut seen_endpoints, cand);
        }
    }

    if out.is_empty() {
        out.push(local_socket_candidate(primary_socket.to_path_buf(), None));
    }
    out
}

/// Return ordered local Unix socket paths suitable for `Target::connect` failover.
#[must_use]
pub fn failover_sockets(
    primary_socket: &Path,
    is_own: bool,
    env: &dyn Fn(&str) -> Option<String>,
) -> Vec<PathBuf> {
    let mut sockets = Vec::new();
    let mut seen = BTreeSet::new();
    for cand in ordered_controller_endpoints(primary_socket, is_own, env) {
        if let Some(sock) = cand.socket
            && seen.insert(sock.clone())
        {
            sockets.push(sock);
        }
    }
    if sockets.is_empty() {
        sockets.push(primary_socket.to_path_buf());
    }
    sockets
}

/// Convenience wrapper reading failover sockets from the current process environment.
#[must_use]
pub fn failover_sockets_for(primary_socket: &Path, is_own: bool) -> Vec<PathBuf> {
    failover_sockets(primary_socket, is_own, &|name| std::env::var(name).ok())
}

/// Parse a `NotLeader` refusal from `err`, returning `(epoch, optional_leader_addr)`.
///
/// Matches the wire phrasing emitted by `WriteRejected::NotLeader`:
/// `"not leader at epoch <E>; leader is <addr>"` or `"not leader at epoch <E>; leader unknown"`.
#[must_use]
pub fn not_leader_hint(err: &ApiError) -> Option<(u64, Option<String>)> {
    let detail = err.detail.as_deref()?;
    let lower = detail.to_ascii_lowercase();
    if !lower.contains("not leader") {
        return None;
    }
    let epoch = lower
        .split_once("epoch ")
        .and_then(|(_, tail)| {
            let digits: String = tail.chars().take_while(char::is_ascii_digit).collect();
            digits.parse::<u64>().ok()
        })
        .unwrap_or(0);
    let leader = detail
        .split_once("leader is ")
        .map(|(_, tail)| tail.trim().trim_end_matches(';').trim())
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Some((epoch, leader))
}

/// Choose the next validated local socket to dial after a `NotLeader` refusal.
///
/// Fails closed (returns `None`) if a redirect hint loops, regresses epoch, exceeds
/// [`DEFAULT_MAX_HOPS`], or no configured untried socket remains. Untrusted hints outside
/// `candidates` are never followed directly.
#[must_use]
pub fn select_next_redirect_socket(
    tracker: &mut RedirectTracker,
    candidates: &[PathBuf],
    tried: &BTreeSet<PathBuf>,
    epoch: u64,
    leader_hint: Option<&str>,
) -> Option<(PathBuf, Duration)> {
    if let Some(hint) = leader_hint
        && let Some(matched) = candidates.iter().find(|sock| {
            sock.to_string_lossy() == hint
                || sock
                    .parent()
                    .is_some_and(|parent| parent.to_string_lossy() == hint)
        })
    {
        let target = matched.to_string_lossy().into_owned();
        let delay = tracker
            .follow(&Redirect {
                epoch,
                leader_addr: target,
            })
            .ok()?;
        return Some((matched.clone(), delay));
    }
    let next = candidates.iter().find(|sock| !tried.contains(*sock))?;
    let delay = tracker
        .follow(&Redirect {
            epoch,
            leader_addr: next.to_string_lossy().into_owned(),
        })
        .ok()?;
    Some((next.clone(), delay))
}

/// Return a fresh [`RedirectTracker`] initialized at `current_socket` with [`DEFAULT_MAX_HOPS`].
#[must_use]
pub fn new_redirect_tracker(current_socket: &Path) -> RedirectTracker {
    RedirectTracker::new(
        current_socket.to_string_lossy().into_owned(),
        DEFAULT_MAX_HOPS,
    )
}

/// Parse HA settings from a `slurm.conf` or unified `.toml` configuration file.
///
/// Returns `None` if the file cannot be read, contains no controller entries, or fails HA
/// validation.
#[must_use]
pub fn parse_ha_settings_from_config(path: &Path) -> Option<HaSettings> {
    let mut text = String::new();
    File::open(path)
        .ok()?
        .take(MAX_CONFIG_BYTES + 1)
        .read_to_string(&mut text)
        .ok()?;
    if text.len() as u64 > MAX_CONFIG_BYTES {
        return None;
    }
    if path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"))
    {
        parse_toml_ha_section(&text)
    } else {
        parse_slurm_conf_ha_settings(&text)
    }
}

/// Parse ordered `host:port` controller endpoints from `slurm.conf` text.
#[must_use]
pub fn parse_slurm_conf_ha_endpoints(text: &str) -> Vec<String> {
    parse_slurm_conf_ha_settings(text).map_or_else(Vec::new, |cfg| {
        cfg.controllers
            .into_iter()
            .map(|c| c.connect_addr())
            .collect()
    })
}

/// Parse validated [`HaSettings`] from `slurm.conf` text (supporting `SlurmctldHost`,
/// `ControlMachine`/`ControlAddr`, `BackupController`/`BackupAddr`, `SlurmctldPort`, and
/// `SlurmctldParameters`).
#[must_use]
pub fn parse_slurm_conf_ha_settings(text: &str) -> Option<HaSettings> {
    let mut owned: Vec<(String, String)> = Vec::new();
    let mut control_machine: Option<String> = None;
    let mut control_addr: Option<String> = None;
    let mut backup_controller: Option<String> = None;
    let mut backup_addr: Option<String> = None;

    for logical_line in join_continuations(text) {
        let stripped = strip_comment(&logical_line);
        if stripped.trim().is_empty() {
            continue;
        }
        for (key, value) in split_key_value_pairs(stripped) {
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

    if let Some(host) = control_machine {
        let spec = match control_addr {
            Some(addr) if !host.contains('(') => format!("{host}({addr})"),
            _ => host,
        };
        owned.push(("SlurmctldHost".to_owned(), spec));
    }
    if let Some(host) = backup_controller {
        let spec = match backup_addr {
            Some(addr) if !host.contains('(') => format!("{host}({addr})"),
            _ => host,
        };
        owned.push(("SlurmctldHost".to_owned(), spec));
    }

    let refs: Vec<(&str, &str)> = owned
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    parse_ha_directives(&refs).ok()
}

fn parse_toml_ha_section(text: &str) -> Option<HaSettings> {
    let mut in_ha = false;
    let mut settings = HaSettings {
        controllers: Vec::new(),
        lease_ms: DEFAULT_HA_LEASE_MS,
        heartbeat_ms: DEFAULT_HA_HEARTBEAT_MS,
        read_replicas: Vec::new(),
        witness: None,
    };

    for raw_line in text.lines() {
        let line = strip_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_ha = line.trim_matches(['[', ']']).trim() == "ha";
            continue;
        }
        if !in_ha {
            continue;
        }
        let Some((raw_key, raw_val)) = line.split_once('=') else {
            continue;
        };
        let key = raw_key.trim();
        let val = raw_val.trim();
        match key {
            "controllers" => {
                for item in parse_toml_array_items(val) {
                    if let Some(ep) = parse_toml_controller_item(&item) {
                        settings.controllers.push(ep);
                    }
                }
            }
            "read_replicas" => {
                for item in parse_toml_array_items(val) {
                    let clean = unquote(&item);
                    if !clean.is_empty() {
                        settings.read_replicas.push(clean);
                    }
                }
            }
            "lease_ms" => {
                if let Ok(ms) = val.parse::<u64>() {
                    settings.lease_ms = ms;
                }
            }
            "heartbeat_ms" => {
                if let Ok(ms) = val.parse::<u64>() {
                    settings.heartbeat_ms = ms;
                }
            }
            "witness" => {
                let clean = unquote(val);
                if !clean.is_empty() {
                    settings.witness = Some(clean);
                }
            }
            _ => {}
        }
    }

    settings.validate().ok()?;
    Some(settings)
}

fn parse_toml_array_items(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    let Some(inner) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
        return Vec::new();
    };
    let mut items = Vec::new();
    let mut cur = String::new();
    let mut in_quote = false;
    let mut brace_depth = 0_usize;
    for ch in inner.chars() {
        match ch {
            '"' => {
                in_quote = !in_quote;
                cur.push(ch);
            }
            '{' if !in_quote => {
                brace_depth += 1;
                cur.push(ch);
            }
            '}' if !in_quote => {
                brace_depth = brace_depth.saturating_sub(1);
                cur.push(ch);
            }
            ',' if !in_quote && brace_depth == 0 => {
                let item = cur.trim().to_owned();
                if !item.is_empty() {
                    items.push(item);
                }
                cur.clear();
            }
            _ => cur.push(ch),
        }
    }
    let last = cur.trim().to_owned();
    if !last.is_empty() {
        items.push(last);
    }
    items
}

fn parse_toml_controller_item(item: &str) -> Option<ControllerEndpoint> {
    let trimmed = item.trim();
    if let Some(inner) = trimmed.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
        let mut host = None;
        let mut addr = None;
        let mut port = DEFAULT_CONTROLLER_PORT;
        for part in inner.split(',') {
            let Some((k, v)) = part.split_once('=') else {
                continue;
            };
            match k.trim() {
                "host" => host = Some(unquote(v.trim())),
                "addr" => addr = Some(unquote(v.trim())),
                "port" => port = v.trim().parse::<u16>().ok()?,
                _ => {}
            }
        }
        return Some(ControllerEndpoint {
            host: host?,
            addr,
            port,
        });
    }
    parse_controller_endpoint(&unquote(trimmed), DEFAULT_CONTROLLER_PORT).ok()
}

fn unquote(text: &str) -> String {
    let trimmed = text.trim();
    trimmed
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| {
            trimmed
                .strip_prefix('\'')
                .and_then(|s| s.strip_suffix('\''))
        })
        .unwrap_or(trimmed)
        .to_owned()
}

fn join_continuations(text: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    for raw in text.lines() {
        let trimmed = raw.trim_end();
        if let Some(prefix) = trimmed.strip_suffix('\\') {
            current.push_str(prefix);
            current.push(' ');
        } else {
            current.push_str(trimmed);
            lines.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

fn strip_comment(line: &str) -> &str {
    let mut in_quote = false;
    for (idx, ch) in line.char_indices() {
        if ch == '"' {
            in_quote = !in_quote;
        } else if ch == '#' && !in_quote {
            return &line[..idx];
        }
    }
    line
}

fn split_key_value_pairs(line: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    let mut chars = line.chars().peekable();
    while let Some(&ch) = chars.peek() {
        if ch.is_whitespace() {
            let _ws = chars.next();
            continue;
        }
        let mut key = String::new();
        while let Some(&c) = chars.peek() {
            if c == '=' || c.is_whitespace() {
                break;
            }
            key.push(c);
            let _next = chars.next();
        }
        if chars.peek() != Some(&'=') {
            while let Some(&c) = chars.peek() {
                if c.is_whitespace() {
                    break;
                }
                let _skip = chars.next();
            }
            continue;
        }
        let _eq = chars.next();
        let mut val = String::new();
        if chars.peek() == Some(&'"') {
            let _open = chars.next();
            for c in chars.by_ref() {
                if c == '"' {
                    break;
                }
                val.push(c);
            }
        } else {
            while let Some(&c) = chars.peek() {
                if c.is_whitespace() {
                    break;
                }
                val.push(c);
                let _next = chars.next();
            }
        }
        if !key.is_empty() {
            pairs.push((key, val));
        }
    }
    pairs
}

fn classify_endpoint_token(token: &str, run_dir: &Path) -> ControllerCandidate {
    let has_sock_ext = Path::new(token)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("sock"));
    if token.starts_with('/') {
        let path = PathBuf::from(token);
        if has_sock_ext {
            return local_socket_candidate(path, None);
        }
        return local_socket_candidate(paths::controller(&path), None);
    }
    if has_sock_ext {
        return local_socket_candidate(PathBuf::from(token), None);
    }
    let host_part = if let Some(rest) = token.strip_prefix('[') {
        rest.split_once(']').map_or(token, |(h, _)| h)
    } else {
        token.rsplit_once(':').map_or(token, |(h, _)| h)
    };
    let tunnel_sock = run_dir
        .join("controllers")
        .join(format!("{host_part}.sock"));
    let socket = tunnel_sock.exists().then_some(tunnel_sock);
    ControllerCandidate {
        endpoint: token.to_owned(),
        socket,
        host: Some(host_part.to_owned()),
    }
}

fn candidate_from_controller_endpoint(
    ep: &ControllerEndpoint,
    run_dir: &Path,
) -> ControllerCandidate {
    let ctl_sock = run_dir
        .join("controllers")
        .join(format!("{}.sock", ep.host));
    let cluster_sock = paths::cluster(run_dir, &ep.host);
    let socket = if ctl_sock.exists() {
        Some(ctl_sock)
    } else if cluster_sock.exists() {
        Some(cluster_sock)
    } else {
        None
    };
    ControllerCandidate {
        endpoint: ep.connect_addr(),
        socket,
        host: Some(ep.host.clone()),
    }
}

fn local_socket_candidate(socket: PathBuf, host: Option<String>) -> ControllerCandidate {
    ControllerCandidate {
        endpoint: socket.display().to_string(),
        socket: Some(socket),
        host,
    }
}

fn push_unique(
    out: &mut Vec<ControllerCandidate>,
    seen_sockets: &mut BTreeSet<PathBuf>,
    seen_endpoints: &mut BTreeSet<String>,
    candidate: ControllerCandidate,
) {
    if let Some(sock) = &candidate.socket {
        if !seen_sockets.insert(sock.clone()) {
            return;
        }
        seen_endpoints.insert(candidate.endpoint.clone());
        out.push(candidate);
    } else if seen_endpoints.insert(candidate.endpoint.clone()) {
        out.push(candidate);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::os::unix::net::UnixListener;
    use std::thread;

    use purr_core::msg::{ErrorCode, PROTOCOL, Reply};
    use purr_core::view::{Answer, Query};
    use purr_net::{ClientMsg, Conn, Hello, ServerMsg};

    use crate::ctl::Target;

    #[test]
    fn cli_controller_transparent_ha_failover_orders_endpoints_and_barriers()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let r1 = dir.path().join("r1");
        let r2 = dir.path().join("r2");
        let controllers = r1.join("controllers");
        std::fs::create_dir_all(&controllers)?;
        let tunnel_b = controllers.join("ctl2.sock");
        std::fs::write(&tunnel_b, b"")?;

        let conf = dir.path().join("slurm.conf");
        std::fs::write(
            &conf,
            "ClusterName=ha\n\
             SlurmctldHost=ctl1(10.0.0.1:6820)\n\
             BackupController=ctl2\n\
             BackupAddr=10.0.0.2\n\
             SlurmctldPort=6820\n\
             SlurmctldParameters=ha_lease_ms=2000,ha_heartbeat_ms=200,read_replicas=rep1:6830\n",
        )?;

        let primary = paths::controller(&r1);
        let mut env_map = BTreeMap::new();
        env_map.insert(paths::RUN_DIR_VAR.to_owned(), r1.display().to_string());
        env_map.insert(
            HA_RUN_DIRS_VAR.to_owned(),
            format!("{},{}", r1.display(), r2.display()),
        );
        env_map.insert(
            CONTROLLER_ENDPOINTS_VAR.to_owned(),
            format!("{},ctl3:6822", primary.display()),
        );
        env_map.insert("SLURM_CONF".to_owned(), conf.display().to_string());
        env_map.insert(CAUSAL_MIN_SEQ_VAR.to_owned(), "42".to_owned());

        let env_fn = |k: &str| env_map.get(k).cloned();
        let ordered = ordered_controller_endpoints(&primary, true, &env_fn);
        assert_eq!(ordered[0].socket.as_deref(), Some(primary.as_path()));
        assert_eq!(ordered[1].endpoint, "ctl3:6822");
        assert_eq!(ordered[1].socket, None);
        assert_eq!(ordered[2].socket, Some(paths::controller(&r2)));
        assert_eq!(ordered[3].endpoint, "10.0.0.1:6820");
        assert_eq!(ordered[4].socket, Some(tunnel_b));

        // Explicit non-own target ignores HA env vars completely.
        let other = PathBuf::from("/other/ctl.sock");
        let isolated = ordered_controller_endpoints(&other, false, &env_fn);
        assert_eq!(isolated.len(), 1);
        assert_eq!(isolated[0].socket, Some(other));

        // Causal min_seq barrier prefers fresh replica and falls back to Primary when stale.
        let replicas = [
            ReplicaStatus {
                endpoint: "rep1:6830".into(),
                seq: 41,
            },
            ReplicaStatus {
                endpoint: "rep2:6830".into(),
                seq: 42,
            },
        ];
        assert_eq!(
            select_failover_read_target("ctl1:6820", &replicas, &env_fn, 0),
            ReadTarget {
                endpoint: "rep2:6830".into(),
                is_replica: true,
                lag_seq: 0,
            }
        );
        env_map.insert(CAUSAL_MIN_SEQ_VAR.to_owned(), "50".to_owned());
        let env_fn_updated = |k: &str| env_map.get(k).cloned();
        assert_eq!(
            select_failover_read_target("ctl1:6820", &replicas, &env_fn_updated, 2),
            ReadTarget {
                endpoint: "ctl1:6820".into(),
                is_replica: false,
                lag_seq: 0,
            }
        );

        // NotLeader hint parsing and redirect safety checks.
        let err_hint = ApiError::new(
            ErrorCode::Rejected,
            "not leader at epoch 3; leader is /tmp/b/ctl.sock",
        );
        assert_eq!(
            not_leader_hint(&err_hint),
            Some((3, Some("/tmp/b/ctl.sock".to_owned())))
        );
        let err_unknown =
            ApiError::new(ErrorCode::Rejected, "not leader at epoch 4; leader unknown");
        assert_eq!(not_leader_hint(&err_unknown), Some((4, None)));
        assert_eq!(
            not_leader_hint(&ApiError::new(ErrorCode::Invalid, "bad arg")),
            None
        );

        // Redirect tracker blocks loops and off-list untrusted hints.
        let sock_a = PathBuf::from("/tmp/a/ctl.sock");
        let sock_b = PathBuf::from("/tmp/b/ctl.sock");
        let candidates = vec![sock_a.clone(), sock_b.clone()];
        let mut tracker = new_redirect_tracker(&sock_a);
        let mut tried = BTreeSet::new();
        tried.insert(sock_a.clone());
        let first_hop = select_next_redirect_socket(
            &mut tracker,
            &candidates,
            &tried,
            2,
            Some("/tmp/b/ctl.sock"),
        );
        assert_eq!(
            first_hop.as_ref().map(|(p, _)| p.as_path()),
            Some(sock_b.as_path())
        );
        tried.insert(sock_b);
        // Loop back to sock_a must fail closed.
        assert!(
            select_next_redirect_socket(
                &mut tracker,
                &candidates,
                &tried,
                2,
                Some("/tmp/a/ctl.sock")
            )
            .is_none()
        );
        // Off-list untrusted socket must never be returned.
        let mut fresh_tracker = new_redirect_tracker(&sock_a);
        let mut only_a = BTreeSet::new();
        only_a.insert(sock_a);
        let fallback = select_next_redirect_socket(
            &mut fresh_tracker,
            &candidates,
            &only_a,
            2,
            Some("/tmp/evil/ctl.sock"),
        );
        assert_eq!(
            fallback.as_ref().map(|(p, _)| p.as_path()),
            Some(Path::new("/tmp/b/ctl.sock"))
        );

        Ok(())
    }

    #[test]
    fn cli_controller_transparent_ha_failover_follows_not_leader_and_dead_primary()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let dead_sock = dir.path().join("dead.sock");
        let standby_sock = dir.path().join("standby.sock");
        let leader_sock = dir.path().join("leader.sock");

        let standby_listener = UnixListener::bind(&standby_sock)?;
        let leader_listener = UnixListener::bind(&leader_sock)?;
        let leader_hint = leader_sock.display().to_string();

        let standby_thread = thread::spawn(move || -> std::io::Result<()> {
            let (stream, _) = standby_listener.accept()?;
            let mut conn = Conn::new(stream);
            let _hello: Option<Hello> = conn.recv()?;
            let _msg: Option<ClientMsg> = conn.recv()?;
            let refusal = ApiError::new(
                ErrorCode::Rejected,
                format!("not leader at epoch 2; leader is {leader_hint}"),
            );
            conn.send(&ServerMsg::Reply(Reply::Refused(refusal)))
        });
        let leader_thread = thread::spawn(move || -> std::io::Result<()> {
            let (stream, _) = leader_listener.accept()?;
            let mut conn = Conn::new(stream);
            let _hello: Option<Hello> = conn.recv()?;
            let _msg: Option<ClientMsg> = conn.recv()?;
            conn.send(&ServerMsg::Answer(Answer::Script(None)))
        });

        let target = Target::from_socket_for_test(dead_sock.clone());
        let mut ctl = target.connect_with_candidates(
            &[dead_sock, standby_sock, leader_sock],
            None,
            Duration::from_secs(2),
        )?;
        let answer = ctl.ask(Query::Ping)?;
        assert!(matches!(answer, Answer::Script(None)));
        standby_thread.join().map_err(|_| "standby panicked")??;
        leader_thread.join().map_err(|_| "leader panicked")??;
        let _ = PROTOCOL;
        Ok(())
    }

    #[test]
    fn parses_toml_ha_section_without_toml_crate() {
        let doc = "\
schema = 1
[ha]
controllers = [\"ctl1(10.0.0.1)\", { host = \"ctl2\", addr = \"10.0.0.2\", port = 6820 }]
lease_ms = 3000
heartbeat_ms = 300
read_replicas = [\"rep1:6830\", \"rep2:6830\"]
witness = \"wit:6840\"
";
        let cfg = parse_toml_ha_section(doc);
        assert!(cfg.is_some());
        if let Some(cfg) = cfg {
            assert_eq!(cfg.controllers.len(), 2);
            assert_eq!(cfg.controllers[0].connect_addr(), "10.0.0.1:6817");
            assert_eq!(cfg.controllers[1].connect_addr(), "10.0.0.2:6820");
            assert_eq!(cfg.lease_ms, 3000);
            assert_eq!(cfg.heartbeat_ms, 300);
            assert_eq!(cfg.read_replicas, vec!["rep1:6830", "rep2:6830"]);
            assert_eq!(cfg.witness.as_deref(), Some("wit:6840"));
        }
    }
}
