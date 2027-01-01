//! Opt-in HA standby/primary bootstrap and live `DaemonHaBridge` lifecycle for Linux daemons.
//!
//! Default single-controller configurations (one `SlurmctldHost`, no read replicas, no witness,
//! and no `PURR_HA_*` environment variables) return [`HaBootPlan::Disabled`] immediately with
//! zero background threads, zero extra sockets, and zero state files written.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use purr_conf::{
    DEFAULT_HA_HEARTBEAT_MS, DEFAULT_HA_LEASE_MS, HaSettings, Loaded, parse_ha_settings_from_config,
};
use purr_core::cluster::CommitMode;
use purr_ctld::ha::daemon_bridge::{HaSyncMode, collect_ha_peers};
use purr_ctld::ha::service::HaPromotionPolicy;
use purr_ctld::ha::{DaemonHaBridge, DaemonHaConfig, HaRole, PeerEndpoint, is_ha_enabled};
use purr_net::poll::{Poller, Waker};
use rustix::process::Signal;

const HA_ROLE_VAR: &str = "PURR_HA_ROLE";
const HA_BIND_ADDR_VAR: &str = "PURR_HA_BIND_ADDR";
const HA_PEERS_VAR: &str = "PURR_HA_PEERS";
const HA_READ_REPLICAS_VAR: &str = "PURR_HA_READ_REPLICAS";
const HA_KEY_FILE_VAR: &str = "PURR_HA_KEY_FILE";
const HA_STANDBY_PRIMARY_SOCKET_VAR: &str = "PURR_HA_STANDBY_PRIMARY_SOCKET";
const HA_FAILOVER_GRACE_MS_VAR: &str = "PURR_HA_FAILOVER_GRACE_MS";
const HA_WAL_SYNC_MS_VAR: &str = "PURR_HA_WAL_SYNC_MS";
const HA_SYNC_MODE_VAR: &str = "PURR_HA_SYNC_MODE";

const DEFAULT_FAILOVER_GRACE_MS: u64 = 30;
const MAX_FAILOVER_GRACE_MS: u64 = 60_000;
const INITIAL_DISCOVERY_WAIT: Duration = Duration::from_secs(2);
const WATCHDOG_POLL: Duration = Duration::from_millis(5);
const MAX_KEY_FILE_BYTES: u64 = 4096;

/// Requested daemon HA role at startup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HaStartRole {
    Primary,
    Standby,
    Replica,
}

/// Result of inspecting config and environment for HA startup.
pub(super) enum HaBootPlan {
    /// Single-controller mode: zero extra threads or sockets.
    Disabled,
    /// Boot `purr_ctld::run` immediately as active primary, keeping any live bridge alive.
    Active(Option<DaemonHaBridge>),
    /// Hold off on `purr_ctld::run` until quorum election or primary socket failure triggers
    /// promotion (or stay read-only when `read_only_replica` is set).
    Standby(StandbyPlan),
}

impl HaBootPlan {
    /// A shared-store standby can take over without a replication notifier.
    /// Only a standalone controller can depend on its own runtime files.
    pub(super) fn commit_mode(&self, configured: CommitMode) -> CommitMode {
        match self {
            Self::Disabled => configured,
            Self::Active(_) | Self::Standby(_) => CommitMode::Disk,
        }
    }
}

/// State carried while a standby or read-only replica waits for failover or shutdown.
pub(super) struct StandbyPlan {
    bridge: Option<DaemonHaBridge>,
    primary_socket: Option<PathBuf>,
    grace: Duration,
    run_dir: PathBuf,
    state_dir: PathBuf,
    wal_sync_ms: u64,
    read_only_replica: bool,
}

/// Outcome of waiting in standby mode.
pub(super) enum PromotionOutcome {
    /// Terminated cleanly due to `SIGTERM`/`SIGINT` or node-thread exit before promoting.
    Shutdown,
    /// Promoted to active primary; carry the optional live bridge while `purr_ctld::run` runs.
    Promoted(Option<DaemonHaBridge>),
}

/// Prepare HA bootstrap state before starting `purr_ctld::run`.
pub(super) fn prepare(
    config_path: Option<&Path>,
    loaded: &Loaded,
    node_name: &str,
    run_dir: &Path,
    state_dir: &Path,
) -> Result<HaBootPlan, String> {
    let env = |name: &str| std::env::var(name).ok();
    let ha_settings = config_path.and_then(parse_ha_settings_from_config);
    prepare_with_env(
        ha_settings.as_ref(),
        loaded,
        node_name,
        run_dir,
        state_dir,
        &env,
    )
}

fn prepare_with_env(
    ha_settings: Option<&HaSettings>,
    loaded: &Loaded,
    node_name: &str,
    run_dir: &Path,
    state_dir: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<HaBootPlan, String> {
    let role_override = parse_role_var(env(HA_ROLE_VAR))?;
    let primary_socket = non_empty(env(HA_STANDBY_PRIMARY_SOCKET_VAR)).map(PathBuf::from);
    let grace_ms = parse_u64_var(env(HA_FAILOVER_GRACE_MS_VAR), DEFAULT_FAILOVER_GRACE_MS)?
        .min(MAX_FAILOVER_GRACE_MS);
    let wal_sync_ms = parse_u64_var(
        env(HA_WAL_SYNC_MS_VAR),
        purr_ctld::ha::daemon_bridge::DEFAULT_WAL_SYNC_INTERVAL_MS,
    )?
    .clamp(10, 500);

    let settings_ha = ha_settings.is_some_and(is_ha_enabled);
    let env_ha = role_override.is_some()
        || primary_socket.is_some()
        || non_empty(env(HA_BIND_ADDR_VAR)).is_some()
        || !parse_peers_var(env(HA_PEERS_VAR))?.is_empty()
        || !parse_csv_var(env(HA_READ_REPLICAS_VAR)).is_empty();
    if !settings_ha && !env_ha {
        return Ok(HaBootPlan::Disabled);
    }

    let role = resolve_role(
        role_override,
        primary_socket.as_deref(),
        ha_settings,
        node_name,
    );
    let bridge_cfg = build_bridge_config(ha_settings, loaded, node_name, state_dir, role, env)?;

    let bridge = DaemonHaBridge::start_if_enabled(bridge_cfg).map_err(|e| e.to_string())?;
    if let Some(active_bridge) = &bridge {
        write_marker(&run_dir.join("ha.addr"), active_bridge.listen_addr());
        eprintln!(
            "purr: ha: listening on {} (role={}, epoch={})",
            active_bridge.listen_addr(),
            role_label(role),
            active_bridge.epoch()
        );
    }

    match role {
        HaStartRole::Primary => {
            write_marker(&run_dir.join("ha.state"), "primary");
            Ok(HaBootPlan::Active(bridge))
        }
        HaStartRole::Standby | HaStartRole::Replica => {
            write_marker(&run_dir.join("ha.state"), role_label(role));
            Ok(HaBootPlan::Standby(StandbyPlan {
                bridge,
                primary_socket,
                grace: Duration::from_millis(grace_ms),
                run_dir: run_dir.to_path_buf(),
                state_dir: state_dir.to_path_buf(),
                wal_sync_ms,
                read_only_replica: role == HaStartRole::Replica,
            }))
        }
    }
}

/// Wait in standby (or read-only replica) mode until failover promotion or shutdown.
pub(super) fn wait_for_promotion(
    mut plan: StandbyPlan,
    signals: &Waker,
    node: Option<&JoinHandle<io::Result<()>>>,
) -> Result<PromotionOutcome, String> {
    let poller = Poller::new().map_err(|e| e.to_string())?;
    poller.add(signals, 0, false).map_err(|e| e.to_string())?;
    let mut ready = Vec::new();
    let started_at = Instant::now();
    let mut saw_primary_alive = false;
    let mut down_since: Option<Instant> = None;

    if let Some(sock) = &plan.primary_socket {
        eprintln!(
            "purr: ha: standby watching primary socket {}",
            sock.display()
        );
    }

    loop {
        if node.is_some_and(JoinHandle::is_finished) {
            if let Some(bridge) = plan.bridge.take() {
                bridge.stop();
            }
            return Ok(PromotionOutcome::Shutdown);
        }

        if !plan.read_only_replica
            && let Some(bridge) = &plan.bridge
            && bridge.role() == HaRole::Leader
        {
            bridge.disable_store_sync_sink();
            bridge
                .enable_wal_replicator(plan.state_dir.clone(), plan.wal_sync_ms)
                .map_err(|e| format!("cannot promote without WAL replication: {e}"))?;
            write_marker(&plan.run_dir.join("ha.state"), "primary");
            eprintln!(
                "purr: ha: promoted to quorum primary at epoch {}",
                bridge.epoch()
            );
            return Ok(PromotionOutcome::Promoted(plan.bridge.take()));
        }

        if !plan.read_only_replica
            && let Some(sock) = &plan.primary_socket
        {
            if let Ok(stream) = UnixStream::connect(sock) {
                drop(stream);
                saw_primary_alive = true;
                down_since = None;
            } else {
                let now = Instant::now();
                let since = *down_since.get_or_insert(now);
                let required = if saw_primary_alive {
                    plan.grace
                } else {
                    INITIAL_DISCOVERY_WAIT.max(plan.grace)
                };
                if now.saturating_duration_since(since) >= required
                    && (saw_primary_alive
                        || now.saturating_duration_since(started_at) >= INITIAL_DISCOVERY_WAIT)
                {
                    eprintln!(
                        "purr: ha: primary socket {} unavailable; promoting standby",
                        sock.display()
                    );
                    if let Some(bridge) = plan.bridge.take() {
                        bridge.disable_store_sync_sink();
                        bridge.stop();
                    }
                    write_marker(&plan.run_dir.join("ha.state"), "primary");
                    return Ok(PromotionOutcome::Promoted(None));
                }
            }
        }

        ready.clear();
        poller
            .wait(Some(WATCHDOG_POLL), &mut ready)
            .map_err(|e| e.to_string())?;
        if !ready.is_empty() {
            signals.clear();
            let arrived = purr_sys::signal::take();
            let has = |sig: Signal| arrived & (1 << sig.as_raw()) != 0;
            if has(Signal::TERM) || has(Signal::INT) {
                if let Some(bridge) = plan.bridge.take() {
                    bridge.stop();
                }
                return Ok(PromotionOutcome::Shutdown);
            }
        }
    }
}

fn role_label(role: HaStartRole) -> &'static str {
    match role {
        HaStartRole::Primary => "primary",
        HaStartRole::Standby => "standby",
        HaStartRole::Replica => "replica",
    }
}

fn resolve_role(
    role_override: Option<HaStartRole>,
    primary_socket: Option<&Path>,
    ha_settings: Option<&HaSettings>,
    node_name: &str,
) -> HaStartRole {
    if let Some(role) = role_override {
        return role;
    }
    if primary_socket.is_some() {
        return HaStartRole::Standby;
    }
    if let Some(settings) = ha_settings
        && settings.controllers.len() > 1
        && let Some(pos) = settings
            .controllers
            .iter()
            .position(|c| c.host.eq_ignore_ascii_case(node_name))
        && pos > 0
    {
        return HaStartRole::Standby;
    }
    HaStartRole::Primary
}

fn build_bridge_config(
    ha_settings: Option<&HaSettings>,
    loaded: &Loaded,
    node_name: &str,
    state_dir: &Path,
    role: HaStartRole,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<DaemonHaConfig>, String> {
    let bind_env = non_empty(env(HA_BIND_ADDR_VAR));
    let mut peers = parse_peers_var(env(HA_PEERS_VAR))?;
    let mut read_replicas = parse_csv_var(env(HA_READ_REPLICAS_VAR));
    let wal_sync_ms = parse_u64_var(
        env(HA_WAL_SYNC_MS_VAR),
        purr_ctld::ha::daemon_bridge::DEFAULT_WAL_SYNC_INTERVAL_MS,
    )?
    .clamp(10, 500);
    let explicit_bind = bind_env.is_some();
    let bind_addr = bind_env.or_else(|| {
        let settings = ha_settings?;
        loaded.daemon.key_file.as_ref()?;
        let me = settings
            .controllers
            .iter()
            .find(|c| c.host.eq_ignore_ascii_case(node_name))?;
        (me.port != loaded.daemon.controller_port).then(|| me.connect_addr())
    });
    let Some(bind_addr) = bind_addr else {
        return Ok(None);
    };

    let key_path = non_empty(env(HA_KEY_FILE_VAR))
        .map(PathBuf::from)
        .or_else(|| loaded.daemon.key_file.clone());
    let Some(key_path) = key_path else {
        if explicit_bind {
            return Err(
                "PURR_HA_BIND_ADDR requires PURR_HA_KEY_FILE or a private KeyFile in purr.conf"
                    .to_owned(),
            );
        }
        return Ok(None);
    };
    let mac_key = read_ha_key_file(&key_path)?;

    let mut lease_ms = DEFAULT_HA_LEASE_MS;
    let mut heartbeat_ms = DEFAULT_HA_HEARTBEAT_MS;
    let mut total_voters = 0_usize;

    if let Some(settings) = ha_settings {
        lease_ms = settings.lease_ms;
        heartbeat_ms = settings.heartbeat_ms;
        if peers.is_empty() {
            (peers, total_voters) = collect_ha_peers(settings, node_name, &bind_addr);
        }
        for rep in &settings.read_replicas {
            if !read_replicas.iter().any(|existing| existing == rep) {
                read_replicas.push(rep.clone());
            }
        }
    }
    if total_voters == 0 {
        total_voters = peers.len().saturating_add(1);
    }

    let initial_leader = role == HaStartRole::Primary;
    let promotion_policy = if role == HaStartRole::Standby && total_voters >= 3 {
        HaPromotionPolicy::Automatic
    } else {
        HaPromotionPolicy::FollowerOnly
    };
    let ha_sync_mode = parse_sync_mode_var(env(HA_SYNC_MODE_VAR))?;
    let has_peers = !peers.is_empty();
    let read_wait_ms = heartbeat_ms.saturating_mul(2).clamp(100, 1_000);
    Ok(Some(DaemonHaConfig {
        node_id: node_name.to_owned(),
        bind_addr,
        peers,
        read_replicas,
        mac_key,
        lease_ms,
        heartbeat_ms,
        read_wait_ms,
        initial_leader,
        promotion_policy,
        total_voters,
        state_dir: Some(state_dir.to_path_buf()),
        accept_store_sync: !initial_leader && has_peers,
        replicate_store: initial_leader && has_peers,
        wal_sync_interval_ms: wal_sync_ms,
        ha_sync_mode,
    }))
}

fn read_ha_key_file(path: &Path) -> Result<Vec<u8>, String> {
    let meta =
        fs::symlink_metadata(path).map_err(|e| format!("HA key file {}: {e}", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!(
            "HA key file {} must be a regular file",
            path.display()
        ));
    }
    if meta.mode() & 0o077 != 0 {
        return Err(format!(
            "HA key file {} must not be readable or writable by group or others (expected mode 0600)",
            path.display()
        ));
    }
    if meta.len() == 0 || meta.len() > MAX_KEY_FILE_BYTES {
        return Err(format!(
            "HA key file {} size must be between 1 and {MAX_KEY_FILE_BYTES} bytes",
            path.display()
        ));
    }
    let raw = fs::read(path).map_err(|e| format!("HA key file {}: {e}", path.display()))?;
    let trimmed = raw
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map_or(&[][..], |last| &raw[..=last]);
    if trimmed.is_empty() {
        return Err(format!("HA key file {} is empty", path.display()));
    }
    Ok(trimmed.to_vec())
}

fn write_marker(path: &Path, value: &str) {
    let tmp = path.with_extension("new");
    let _res = remove_marker(&tmp);
    let written = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(&tmp)
        .and_then(|mut f| {
            f.write_all(value.as_bytes())?;
            f.sync_all()
        })
        .and_then(|()| fs::rename(&tmp, path));
    if let Err(err) = written {
        eprintln!("purr: ha: failed to write {}: {err}", path.display());
    }
}

fn remove_marker(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

fn parse_role_var(value: Option<String>) -> Result<Option<HaStartRole>, String> {
    let Some(raw) = non_empty(value) else {
        return Ok(None);
    };
    match raw.to_ascii_lowercase().as_str() {
        "primary" | "leader" => Ok(Some(HaStartRole::Primary)),
        "standby" | "backup" => Ok(Some(HaStartRole::Standby)),
        "replica" | "read_replica" | "read-replica" => Ok(Some(HaStartRole::Replica)),
        _ => Err(format!(
            "invalid {HA_ROLE_VAR} value '{raw}' (expected primary, standby, or replica)"
        )),
    }
}

fn parse_sync_mode_var(value: Option<String>) -> Result<HaSyncMode, String> {
    let Some(raw) = non_empty(value) else {
        return Ok(HaSyncMode::AsyncPush);
    };
    match raw.to_ascii_lowercase().as_str() {
        "async" | "async_push" | "async-push" => Ok(HaSyncMode::AsyncPush),
        "quorum" | "sync" => Ok(HaSyncMode::Quorum),
        _ => Err(format!(
            "invalid {HA_SYNC_MODE_VAR} value '{raw}' (expected async or quorum)"
        )),
    }
}

fn parse_u64_var(value: Option<String>, default: u64) -> Result<u64, String> {
    let Some(raw) = non_empty(value) else {
        return Ok(default);
    };
    raw.parse::<u64>()
        .map_err(|_| format!("invalid integer HA setting '{raw}'"))
}

fn parse_csv_var(value: Option<String>) -> Vec<String> {
    let Some(raw) = value else {
        return Vec::new();
    };
    raw.split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect()
}

fn parse_peers_var(value: Option<String>) -> Result<Vec<PeerEndpoint>, String> {
    let mut peers = Vec::new();
    for (idx, item) in parse_csv_var(value).into_iter().enumerate() {
        let (id, addr) = if let Some((left, right)) = item.split_once('=') {
            let id = left.trim();
            let addr = right.trim();
            if id.is_empty() || addr.is_empty() {
                return Err(format!("invalid {HA_PEERS_VAR} entry '{item}'"));
            }
            (id.to_owned(), addr.to_owned())
        } else {
            (format!("peer-{}", idx + 1), item)
        };
        if !addr.contains(':') {
            return Err(format!(
                "invalid {HA_PEERS_VAR} address '{addr}' (expected host:port)"
            ));
        }
        peers.push(PeerEndpoint { id, addr });
    }
    Ok(peers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn single_controller_returns_disabled_with_zero_overhead()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let loaded = purr_conf::single_node("n1", 4, 1, 4000, 0);
        let env_fn = |_k: &str| None;
        let plan = prepare_with_env(None, &loaded, "n1", dir.path(), dir.path(), &env_fn)?;
        assert!(matches!(plan, HaBootPlan::Disabled));
        assert_eq!(plan.commit_mode(CommitMode::Fast), CommitMode::Fast);
        assert!(!dir.path().join("ha.state").exists());
        assert!(!dir.path().join("ha.addr").exists());
        Ok(())
    }

    #[test]
    fn shared_store_roles_use_disk_even_without_a_bridge() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        let loaded = purr_conf::single_node("n1", 4, 1, 4000, 0);
        for role in ["primary", "standby"] {
            let env = |k: &str| (k == HA_ROLE_VAR).then(|| role.to_owned());
            let plan = prepare_with_env(None, &loaded, "n1", dir.path(), dir.path(), &env)?;
            for mode in [CommitMode::Crash, CommitMode::Fast] {
                assert_eq!(plan.commit_mode(mode), CommitMode::Disk);
            }
        }
        Ok(())
    }

    #[test]
    fn parses_peers_roles_and_multi_controller_role_selection()
    -> Result<(), Box<dyn std::error::Error>> {
        let peers = parse_peers_var(Some("ctl2=127.0.0.1:16818, [::1]:16819".to_owned()))?;
        assert_eq!(peers.len(), 2);
        assert_eq!(peers[0].id, "ctl2");
        assert_eq!(peers[0].addr, "127.0.0.1:16818");
        assert_eq!(peers[1].id, "peer-2");
        assert_eq!(peers[1].addr, "[::1]:16819");
        assert!(parse_peers_var(Some("bad-no-port".to_owned())).is_err());
        assert!(parse_peers_var(Some("=127.0.0.1:16818".to_owned())).is_err());

        let dir = tempfile::tempdir()?;
        let conf = dir.path().join("slurm.conf");
        fs::write(
            &conf,
            "ClusterName=ha\n\
             SlurmctldHost=ctl1(127.0.0.1:16817)\n\
             BackupController=ctl2\n\
             BackupAddr=127.0.0.1\n\
             SlurmctldParameters=ha_lease_ms=1000,ha_heartbeat_ms=100\n",
        )?;
        let settings = parse_ha_settings_from_config(&conf);
        assert!(settings.is_some());
        assert_eq!(
            resolve_role(None, None, settings.as_ref(), "ctl1"),
            HaStartRole::Primary
        );
        assert_eq!(
            resolve_role(None, None, settings.as_ref(), "ctl2"),
            HaStartRole::Standby
        );

        let mut map = BTreeMap::new();
        map.insert(HA_BIND_ADDR_VAR.to_owned(), "127.0.0.1:0".to_owned());
        let env_missing_key = |k: &str| map.get(k).cloned();
        let loaded = purr_conf::single_node("ctl1", 4, 1, 4000, 0);
        let err = prepare_with_env(
            settings.as_ref(),
            &loaded,
            "ctl1",
            dir.path(),
            dir.path(),
            &env_missing_key,
        );
        assert!(err.is_err());

        assert_eq!(parse_sync_mode_var(None)?, HaSyncMode::AsyncPush);
        assert_eq!(
            parse_sync_mode_var(Some("async".to_owned()))?,
            HaSyncMode::AsyncPush
        );
        assert_eq!(
            parse_sync_mode_var(Some("quorum".to_owned()))?,
            HaSyncMode::Quorum
        );
        assert!(parse_sync_mode_var(Some("invalid".to_owned())).is_err());
        Ok(())
    }
}
