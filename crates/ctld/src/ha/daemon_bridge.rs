//! Daemon-level HA bridge wiring `HaSettings` to live TCP replication and store WAL syncing.
//!
//! When single-controller defaults are active (one controller, no read replicas, and no witness),
//! [`is_ha_enabled`] returns `false` and [`DaemonHaBridge::start_if_enabled`] spawns zero threads
//! and binds zero sockets. When HA is configured, [`DaemonHaBridge`] starts [`HaReplicaNode`] and
//! optionally replicates durable controller store files (`key`, `ids`, `snap-*.bin`, `wal-*.log`,
//! `history-*.log`, `history-*.idx`, `nodes-*.log`) over authenticated `PHAR` frames.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::{SocketAddr, TcpListener};
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use purr_conf::HaSettings;

use crate::ha::HaRole;
use crate::ha::service::{
    CheckedStoreSyncSink, ClientHaResponse, HaNodeConfig, HaPromotionPolicy, HaReplicaNode,
    HaSocketHandle, PeerEndpoint,
};

/// Magic prefix tagging store-file replication payloads inside [`purr_store::ha::HaWalEnvelope`].
pub const STORE_SYNC_MAGIC: [u8; 4] = *b"PHSF";

/// Fixed binary header size for a [`StoreSyncFrame`]:
/// `magic(4) + flags(1) + name_len(2) + offset(8) + file_len(8) + data_len(4)`.
pub const STORE_SYNC_HEADER: usize = 27;

/// Chunk size (64 KiB) used when scanning and replicating controller store files.
pub const STORE_SYNC_CHUNK_BYTES: usize = 64 << 10;

/// Maximum serialized byte payload accepted inside a single [`StoreSyncFrame`] (2 MiB).
pub const MAX_STORE_CHUNK_BYTES: usize = 2 << 20;

/// Maximum allowed store file name length in bytes.
pub const MAX_STORE_NAME_BYTES: usize = 128;

/// Default interval in milliseconds between primary store scans when WAL syncing is active.
pub const DEFAULT_WAL_SYNC_INTERVAL_MS: u64 = 25;

/// Default bounded wait in milliseconds for [`HaSyncMode::Quorum`] replication acknowledgements.
pub const DEFAULT_QUORUM_SYNC_TIMEOUT_MS: u64 = 500;

/// Number of WAL scan cycles between periodic full-file re-verifications from offset `0`.
const FULL_VERIFY_EVERY_SCANS: u64 = 64;

/// Replication durability mode for an active HA primary controller.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HaSyncMode {
    /// Persist locally and notify the HA WAL replicator immediately in the background (default).
    #[default]
    AsyncPush,
    /// Block publication of durable store tickets until committed WAL bytes replicate to quorum.
    Quorum,
}

/// Positional write into a WAL or append-only history file with `sync_data`.
pub const FLAG_POSITIONAL: u8 = 0;
/// Single-frame atomic replace (`create_new` temp + `sync_all` + `rename` + `sync_dir`).
pub const FLAG_ATOMIC_SINGLE: u8 = 1;
/// Intermediate chunk written into a hidden staging file before atomic rename.
pub const FLAG_ATOMIC_PART: u8 = 2;
/// Final chunk written into the staging file followed by `sync_all`, `rename`, and `sync_dir`.
pub const FLAG_ATOMIC_COMMIT: u8 = 3;

const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0100_0000_01b3;

/// Errors emitted while validating, starting, or applying [`DaemonHaBridge`] operations.
#[non_exhaustive]
#[derive(Debug)]
pub enum BridgeError {
    /// Failed to bind or start the underlying HA TCP service or background thread.
    Io(io::Error),
    /// A [`StoreSyncFrame`] failed magic, bounds, filename, or encoding checks.
    InvalidFrame(String),
    /// Refused to overwrite a symlink or disallowed store path.
    UnsafePath(PathBuf),
}

impl fmt::Display for BridgeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "HA daemon bridge I/O error: {err}"),
            Self::InvalidFrame(msg) => write!(f, "invalid HA store sync frame: {msg}"),
            Self::UnsafePath(path) => {
                write!(f, "unsafe HA store sync path refused: {}", path.display())
            }
        }
    }
}

impl std::error::Error for BridgeError {}

impl From<io::Error> for BridgeError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Return `true` when `settings` enables multi-controller HA, read replicas, or a witness.
#[must_use]
pub fn is_ha_enabled(settings: &HaSettings) -> bool {
    settings.controllers.len() > 1
        || !settings.read_replicas.is_empty()
        || settings.witness.is_some()
}

/// Typed configuration for booting one daemon's [`DaemonHaBridge`].
// EXHAUSTIVE-CLOSED-DOMAIN: daemon HA bridge bootstrap parameters
// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=T16.1.1 reason=orthogonal HA startup role and replication toggles (initial_leader, accept_store_sync, replicate_store)
#[derive(Clone, Debug)]
pub struct DaemonHaConfig {
    /// Logical identifier of this controller node.
    pub node_id: String,
    /// Local TCP bind address for `PHAR`/`PHAC` HA traffic (e.g., `127.0.0.1:0`).
    pub bind_addr: String,
    /// Peer controller and witness endpoints (excluding self).
    pub peers: Vec<PeerEndpoint>,
    /// Configured read-replica endpoints advertised for causal reads.
    pub read_replicas: Vec<String>,
    /// Shared secret authenticating peer `PHAR` frames.
    pub mac_key: Vec<u8>,
    /// Leader lease duration in milliseconds.
    pub lease_ms: u64,
    /// Leader heartbeat interval in milliseconds.
    pub heartbeat_ms: u64,
    /// Bounded wait in milliseconds for causal `ReadQuery { min_seq }` catch-up.
    pub read_wait_ms: u64,
    /// Start immediately as epoch-1 Primary when `true`.
    pub initial_leader: bool,
    /// Standby election promotion policy.
    pub promotion_policy: HaPromotionPolicy,
    /// Total voting members (`0` defaults to `peers.len() + 1`).
    pub total_voters: usize,
    /// Optional controller store directory (`StateSaveLocation`) for durable file replication.
    pub state_dir: Option<PathBuf>,
    /// Enable incoming `PHSF` store-file sync sink on startup (typically `true` on standbys).
    pub accept_store_sync: bool,
    /// Enable background primary store scanner replicating changes into `peers`.
    pub replicate_store: bool,
    /// Poll interval in milliseconds for primary store scanning (`10..=500`).
    pub wal_sync_interval_ms: u64,
    /// Replication durability mode (`AsyncPush` default or `Quorum` opt-in).
    pub ha_sync_mode: HaSyncMode,
}

/// Collect non-local HA peer endpoints (including optional witness) and total voter count.
#[must_use]
pub fn collect_ha_peers(
    settings: &HaSettings,
    local_id: &str,
    bind_addr: &str,
) -> (Vec<PeerEndpoint>, usize) {
    let mut peers = Vec::new();
    for ctl in &settings.controllers {
        let addr = ctl.connect_addr();
        if ctl.host.eq_ignore_ascii_case(local_id) || addr == bind_addr {
            continue;
        }
        peers.push(PeerEndpoint {
            id: ctl.host.clone(),
            addr,
        });
    }
    if let Some(witness) = &settings.witness
        && !peers.iter().any(|p| p.addr == *witness)
        && *witness != bind_addr
    {
        peers.push(PeerEndpoint {
            id: "witness".to_owned(),
            addr: witness.clone(),
        });
    }
    let total_voters = settings
        .controllers
        .len()
        .saturating_add(usize::from(settings.witness.is_some()));
    (peers, total_voters)
}

impl DaemonHaConfig {
    /// Derive a [`DaemonHaConfig`] from validated [`HaSettings`], returning `None` when HA is
    /// disabled (single controller, no read replicas, no witness).
    #[must_use]
    pub fn from_ha_settings(
        settings: &HaSettings,
        local_id: &str,
        bind_addr: String,
        mac_key: Vec<u8>,
        initial_leader: bool,
        promotion_policy: HaPromotionPolicy,
        state_dir: Option<PathBuf>,
    ) -> Option<Self> {
        if !is_ha_enabled(settings) {
            return None;
        }
        let (peers, total_voters) = collect_ha_peers(settings, local_id, &bind_addr);
        let read_wait_ms = settings.heartbeat_ms.saturating_mul(2).clamp(100, 1_000);
        let has_store = state_dir.is_some() && !peers.is_empty();
        Some(Self {
            node_id: local_id.to_owned(),
            bind_addr,
            peers,
            read_replicas: settings.read_replicas.clone(),
            mac_key,
            lease_ms: settings.lease_ms,
            heartbeat_ms: settings.heartbeat_ms,
            read_wait_ms,
            initial_leader,
            promotion_policy,
            total_voters,
            state_dir,
            accept_store_sync: !initial_leader && has_store,
            replicate_store: initial_leader && has_store,
            wal_sync_interval_ms: DEFAULT_WAL_SYNC_INTERVAL_MS,
            ha_sync_mode: HaSyncMode::AsyncPush,
        })
    }
}

/// One replicated chunk or atomic replacement of a controller store file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreSyncFrame {
    /// Mode flag (`FLAG_POSITIONAL`, `FLAG_ATOMIC_SINGLE`, `FLAG_ATOMIC_PART`, or `FLAG_ATOMIC_COMMIT`).
    pub flags: u8,
    /// Validated store filename relative to `state_dir`.
    pub file_name: String,
    /// Byte offset inside the target file.
    pub offset: u64,
    /// Observed total length of the source file on the primary.
    pub file_len: u64,
    /// Raw bytes for this chunk.
    pub data: Vec<u8>,
}

impl StoreSyncFrame {
    fn validate_target(&self) -> Result<(), BridgeError> {
        let kind = classify_store_file(&self.file_name).ok_or_else(|| {
            BridgeError::InvalidFrame(format!("disallowed store filename '{}'", self.file_name))
        })?;
        // An interrupted in-place update could turn a reservation into a smaller valid number.
        if kind == StoreFileKind::Ids
            && (self.flags != FLAG_ATOMIC_SINGLE
                || self.offset != 0
                || self.data.is_empty()
                || self.file_len != self.data.len() as u64)
        {
            return Err(BridgeError::InvalidFrame(
                "job-number fence requires one complete atomic replacement".to_owned(),
            ));
        }
        Ok(())
    }

    /// Serialize this frame with [`STORE_SYNC_MAGIC`] header.
    ///
    /// # Errors
    ///
    /// Returns [`BridgeError::InvalidFrame`] if `file_name` is disallowed/oversized, `flags` is
    /// unknown, `data` exceeds [`MAX_STORE_CHUNK_BYTES`], or an `ids` update is not atomic.
    pub fn encode(&self) -> Result<Vec<u8>, BridgeError> {
        self.validate_target()?;
        if self.flags > FLAG_ATOMIC_COMMIT {
            return Err(BridgeError::InvalidFrame(format!(
                "unknown store sync flag {}",
                self.flags
            )));
        }
        if self.data.len() > MAX_STORE_CHUNK_BYTES {
            return Err(BridgeError::InvalidFrame(format!(
                "store sync chunk too large ({} bytes)",
                self.data.len()
            )));
        }
        let name_bytes = self.file_name.as_bytes();
        let name_len = u16::try_from(name_bytes.len())
            .map_err(|_| BridgeError::InvalidFrame("store filename too long".to_owned()))?;
        let data_len = u32::try_from(self.data.len())
            .map_err(|_| BridgeError::InvalidFrame("store sync data too large".to_owned()))?;
        let total = STORE_SYNC_HEADER
            .saturating_add(name_bytes.len())
            .saturating_add(self.data.len());
        let mut out = Vec::with_capacity(
            total.min(STORE_SYNC_HEADER + MAX_STORE_NAME_BYTES + MAX_STORE_CHUNK_BYTES),
        );
        out.extend_from_slice(&STORE_SYNC_MAGIC);
        out.push(self.flags);
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&self.offset.to_le_bytes());
        out.extend_from_slice(&self.file_len.to_le_bytes());
        out.extend_from_slice(&data_len.to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(&self.data);
        Ok(out)
    }

    /// Decode and validate a [`StoreSyncFrame`] payload.
    ///
    /// # Errors
    ///
    /// Returns [`BridgeError::InvalidFrame`] if magic, header length, flags, filename, UTF-8, or
    /// payload length are invalid, or an `ids` update is not atomic.
    pub fn decode(bytes: &[u8]) -> Result<Self, BridgeError> {
        if bytes.len() < STORE_SYNC_HEADER {
            return Err(BridgeError::InvalidFrame("truncated header".to_owned()));
        }
        if bytes[..4] != STORE_SYNC_MAGIC {
            return Err(BridgeError::InvalidFrame("bad magic".to_owned()));
        }
        let flags = bytes[4];
        if flags > FLAG_ATOMIC_COMMIT {
            return Err(BridgeError::InvalidFrame(format!(
                "unknown store sync flag {flags}"
            )));
        }
        let name_len_raw: [u8; 2] = bytes[5..7]
            .try_into()
            .map_err(|_| BridgeError::InvalidFrame("truncated name_len".to_owned()))?;
        let offset_raw: [u8; 8] = bytes[7..15]
            .try_into()
            .map_err(|_| BridgeError::InvalidFrame("truncated offset".to_owned()))?;
        let file_len_raw: [u8; 8] = bytes[15..23]
            .try_into()
            .map_err(|_| BridgeError::InvalidFrame("truncated file_len".to_owned()))?;
        let data_len_raw: [u8; 4] = bytes[23..27]
            .try_into()
            .map_err(|_| BridgeError::InvalidFrame("truncated data_len".to_owned()))?;
        let name_len = usize::from(u16::from_le_bytes(name_len_raw));
        let offset = u64::from_le_bytes(offset_raw);
        let file_len = u64::from_le_bytes(file_len_raw);
        let data_len = u32::from_le_bytes(data_len_raw) as usize;
        if name_len == 0 || name_len > MAX_STORE_NAME_BYTES {
            return Err(BridgeError::InvalidFrame(format!(
                "invalid name length {name_len}"
            )));
        }
        if data_len > MAX_STORE_CHUNK_BYTES {
            return Err(BridgeError::InvalidFrame(format!(
                "chunk too large ({data_len} bytes)"
            )));
        }
        let name_end = STORE_SYNC_HEADER
            .checked_add(name_len)
            .ok_or_else(|| BridgeError::InvalidFrame("name length overflow".to_owned()))?;
        let data_end = name_end
            .checked_add(data_len)
            .ok_or_else(|| BridgeError::InvalidFrame("data length overflow".to_owned()))?;
        if bytes.len() != data_end {
            return Err(BridgeError::InvalidFrame(
                "frame length mismatch".to_owned(),
            ));
        }
        let file_name = std::str::from_utf8(&bytes[STORE_SYNC_HEADER..name_end])
            .map_err(|_| BridgeError::InvalidFrame("non-UTF-8 filename".to_owned()))?
            .to_owned();
        let frame = Self {
            flags,
            file_name,
            offset,
            file_len,
            data: bytes[name_end..data_end].to_vec(),
        };
        frame.validate_target()?;
        Ok(frame)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StoreFileKind {
    Key,
    Ids,
    Snap,
    Wal,
    HistoryLog,
    HistoryIdx,
    Nodes,
}

impl StoreFileKind {
    const fn priority(self) -> u8 {
        match self {
            Self::Key => 0,
            // A former early-mode primary can have reserved job numbers beyond the WAL.
            // The standby must receive their original owner and floor before replay data.
            Self::Ids => 1,
            Self::Snap => 2,
            Self::Wal => 3,
            Self::HistoryLog | Self::HistoryIdx => 4,
            Self::Nodes => 5,
        }
    }

    const fn is_atomic(self) -> bool {
        matches!(self, Self::Key | Self::Ids | Self::Snap | Self::HistoryIdx)
    }
}

fn classify_store_file(name: &str) -> Option<StoreFileKind> {
    if !(1..=MAX_STORE_NAME_BYTES).contains(&name.len())
        || name.starts_with('.')
        || name.contains(['/', '\\', '\0'])
        || name.contains("..")
    {
        return None;
    }
    if name == "key" {
        return Some(StoreFileKind::Key);
    }
    if name == "ids" {
        return Some(StoreFileKind::Ids);
    }
    let numbered = |prefix: &str, suffix: &str| {
        name.strip_prefix(prefix)
            .and_then(|rest| rest.strip_suffix(suffix))
            .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
    };
    if numbered("snap-", ".bin") {
        Some(StoreFileKind::Snap)
    } else if numbered("wal-", ".log") {
        Some(StoreFileKind::Wal)
    } else if numbered("history-", ".log") {
        Some(StoreFileKind::HistoryLog)
    } else if numbered("history-", ".idx") {
        Some(StoreFileKind::HistoryIdx)
    } else if numbered("nodes-", ".log") {
        Some(StoreFileKind::Nodes)
    } else {
        None
    }
}

/// Validate that `name` is an allowed single-segment controller store file (never `lock`).
#[must_use]
pub fn is_replicable_store_file(name: &str) -> bool {
    classify_store_file(name).is_some()
}

/// Apply one encoded [`StoreSyncFrame`] into `state_dir`, ignoring non-`PHSF` payloads.
///
/// Returns `Ok(true)` if a `PHSF` frame was applied, or `Ok(false)` if `payload` does not start
/// with [`STORE_SYNC_MAGIC`].
///
/// # Errors
///
/// Returns [`BridgeError`] if `payload` is malformed, targets a symlink or unsafe path, or any
/// directory/file write or fsync fails.
pub fn apply_store_sync_frame(state_dir: &Path, payload: &[u8]) -> Result<bool, BridgeError> {
    if !payload.starts_with(&STORE_SYNC_MAGIC) {
        return Ok(false);
    }
    let frame = StoreSyncFrame::decode(payload)?;
    ensure_store_dir(state_dir)?;
    let target = state_dir.join(&frame.file_name);
    refuse_symlink(&target)?;
    match frame.flags {
        FLAG_POSITIONAL => {
            write_positional(&target, frame.offset, frame.file_len, &frame.data)?;
        }
        FLAG_ATOMIC_SINGLE => {
            let tmp = staging_path(state_dir, &frame.file_name);
            remove_if_exists(&tmp)?;
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)?;
            file.write_all(&frame.data)?;
            finalize_atomic(file, &tmp, &target, state_dir)?;
        }
        FLAG_ATOMIC_PART => {
            let tmp = staging_path(state_dir, &frame.file_name);
            refuse_symlink(&tmp)?;
            if frame.offset == 0 {
                remove_if_exists(&tmp)?;
            } else {
                require_staging_offset(&tmp, frame.offset)?;
            }
            write_positional(&tmp, frame.offset, frame.file_len, &frame.data)?;
        }
        FLAG_ATOMIC_COMMIT => {
            let tmp = staging_path(state_dir, &frame.file_name);
            refuse_symlink(&tmp)?;
            if frame.offset == 0 {
                remove_if_exists(&tmp)?;
            } else {
                require_staging_offset(&tmp, frame.offset)?;
            }
            let exact_len = frame
                .offset
                .checked_add(frame.data.len() as u64)
                .ok_or_else(|| BridgeError::InvalidFrame("atomic commit offset overflow".into()))?;
            let file = write_positional_keep_open(&tmp, frame.offset, exact_len, &frame.data)?;
            file.set_len(exact_len)?;
            finalize_atomic(file, &tmp, &target, state_dir)?;
        }
        _ => {
            return Err(BridgeError::InvalidFrame(format!(
                "unknown store sync flag {}",
                frame.flags
            )));
        }
    }
    Ok(true)
}

fn staging_path(state_dir: &Path, file_name: &str) -> PathBuf {
    state_dir.join(format!(".{file_name}.ha-tmp"))
}

fn ensure_store_dir(dir: &Path) -> Result<(), BridgeError> {
    if !dir.exists() {
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    Ok(())
}

fn refuse_symlink(path: &Path) -> Result<(), BridgeError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(BridgeError::UnsafePath(path.to_owned())),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(BridgeError::Io(err)),
    }
}

fn remove_if_exists(path: &Path) -> Result<(), BridgeError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(BridgeError::Io(err)),
    }
}

fn require_staging_offset(tmp: &Path, expected_offset: u64) -> Result<(), BridgeError> {
    let meta = fs::symlink_metadata(tmp).map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            BridgeError::InvalidFrame(format!(
                "missing atomic staging file for non-zero offset {expected_offset}"
            ))
        } else {
            BridgeError::Io(err)
        }
    })?;
    if meta.len() < expected_offset {
        return Err(BridgeError::InvalidFrame(format!(
            "non-contiguous atomic staging offset {expected_offset} > {}",
            meta.len()
        )));
    }
    Ok(())
}

fn write_positional(
    target: &Path,
    offset: u64,
    file_len: u64,
    data: &[u8],
) -> Result<(), BridgeError> {
    let file = write_positional_keep_open(target, offset, file_len, data)?;
    file.sync_data()?;
    Ok(())
}

fn write_positional_keep_open(
    target: &Path,
    offset: u64,
    file_len: u64,
    data: &[u8],
) -> Result<File, BridgeError> {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(target)?;
    if !data.is_empty() {
        file.write_all_at(data, offset)?;
    }
    let current_len = file.metadata()?.len();
    if current_len < file_len {
        file.set_len(file_len)?;
    }
    Ok(file)
}

fn finalize_atomic(
    file: File,
    tmp: &Path,
    target: &Path,
    state_dir: &Path,
) -> Result<(), BridgeError> {
    file.sync_all()?;
    drop(file);
    fs::rename(tmp, target)?;
    sync_dir(state_dir)
}

fn sync_dir(dir: &Path) -> Result<(), BridgeError> {
    let handle = File::open(dir)?;
    handle.sync_all()?;
    Ok(())
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash = FNV_OFFSET_BASIS;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

fn all_zeros(bytes: &[u8]) -> bool {
    bytes.iter().all(|&b| b == 0)
}

struct ReplicatorSync {
    wake: bool,
    dirty_gen: u64,
    replicated_gen: u64,
}

// Confirm only the generation captured before the scan. A writer may have
// requested another one while files were in flight.
fn confirmed_generation(previous: u64, target: u64, complete: bool) -> u64 {
    if complete {
        previous.max(target)
    } else {
        previous
    }
}

struct ReplicatorState {
    stop: AtomicBool,
    running: AtomicBool,
    sync: Mutex<ReplicatorSync>,
    wake_cond: Condvar,
    ack_cond: Condvar,
}

impl ReplicatorState {
    const fn new() -> Self {
        Self {
            stop: AtomicBool::new(false),
            running: AtomicBool::new(false),
            sync: Mutex::new(ReplicatorSync {
                wake: false,
                dirty_gen: 0,
                replicated_gen: 0,
            }),
            wake_cond: Condvar::new(),
            ack_cond: Condvar::new(),
        }
    }

    fn lock_sync(&self) -> std::sync::MutexGuard<'_, ReplicatorSync> {
        self.sync
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn signal_stop(&self) {
        self.stop.store(true, Ordering::Release);
        let mut guard = self.lock_sync();
        guard.wake = true;
        self.wake_cond.notify_all();
        self.ack_cond.notify_all();
    }

    fn notify_commit(&self) -> u64 {
        let mut guard = self.lock_sync();
        guard.dirty_gen = guard.dirty_gen.saturating_add(1);
        guard.wake = true;
        let target = guard.dirty_gen;
        self.wake_cond.notify_all();
        target
    }

    fn take_target_gen(&self) -> u64 {
        let mut guard = self.lock_sync();
        guard.wake = false;
        guard.dirty_gen
    }

    fn finish_scan(&self, target_gen: u64, complete: bool) {
        let mut guard = self.lock_sync();
        let confirmed = confirmed_generation(guard.replicated_gen, target_gen, complete);
        if confirmed > guard.replicated_gen {
            guard.replicated_gen = confirmed;
            self.ack_cond.notify_all();
        }
    }

    fn wait_quorum_replicated(&self, timeout: Duration) -> bool {
        if self.stop.load(Ordering::Acquire) || !self.running.load(Ordering::Acquire) {
            return false;
        }
        let mut guard = self.lock_sync();
        let Some(target) = guard.dirty_gen.checked_add(1) else {
            return false;
        };
        guard.dirty_gen = target;
        guard.wake = true;
        self.wake_cond.notify_all();
        let deadline = Instant::now() + timeout;
        loop {
            if guard.replicated_gen >= target {
                return true;
            }
            if self.stop.load(Ordering::Acquire) || !self.running.load(Ordering::Acquire) {
                return false;
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            if remaining.is_zero() {
                return false;
            }
            let (next_guard, wait_res) = self
                .ack_cond
                .wait_timeout(guard, remaining)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard = next_guard;
            if wait_res.timed_out() && guard.replicated_gen < target {
                return false;
            }
        }
    }

    fn wait_interval(&self, interval: Duration) {
        let mut guard = self.lock_sync();
        if !guard.wake && !self.stop.load(Ordering::Acquire) {
            let (next_guard, _timeout) = self
                .wake_cond
                .wait_timeout(guard, interval)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard = next_guard;
        }
        guard.wake = false;
    }
}

/// Lightweight cloneable handle waking [`DaemonHaBridge`]'s WAL replicator immediately after
/// a local store commit or waiting for quorum replication.
#[derive(Clone)]
pub struct HaStoreNotifier {
    state: Arc<ReplicatorState>,
}

impl fmt::Debug for HaStoreNotifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HaStoreNotifier")
            .field("running", &self.state.running.load(Ordering::Acquire))
            .finish_non_exhaustive()
    }
}

impl HaStoreNotifier {
    /// Wake the WAL replicator immediately so newly persisted store bytes are pushed without
    /// waiting for the background poll interval.
    pub fn notify_commit(&self) {
        let _gen = self.state.notify_commit();
    }

    /// Trigger an immediate replication scan and wait up to `timeout` for all changes
    /// committed prior to this call to replicate to the HA quorum.
    #[must_use]
    pub fn wait_quorum_replicated(&self, timeout: Duration) -> bool {
        self.state.wait_quorum_replicated(timeout)
    }
}

/// Active process-local HA notifier registered for a controller `state_dir`.
#[derive(Clone, Debug)]
pub struct ActiveHaNotifier {
    /// Cloneable store-to-replicator wake/wait handle.
    pub notifier: HaStoreNotifier,
    /// Replication durability mode (`AsyncPush` or `Quorum`).
    pub sync_mode: HaSyncMode,
    /// Bounded timeout used when waiting for quorum replication.
    pub quorum_timeout: Duration,
}

static ACTIVE_NOTIFIERS: OnceLock<Mutex<BTreeMap<PathBuf, ActiveHaNotifier>>> = OnceLock::new();

fn active_notifier_map() -> &'static Mutex<BTreeMap<PathBuf, ActiveHaNotifier>> {
    ACTIVE_NOTIFIERS.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn canonical_state_dir(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
        && let Ok(canon_parent) = fs::canonicalize(parent)
    {
        return canon_parent.join(name);
    }
    path.to_path_buf()
}

/// Register the active [`HaStoreNotifier`] for `state_dir` so `purr-ctld` attaches it
/// automatically when opening `purr_store::Store`.
#[must_use]
pub fn register_active_notifier(
    state_dir: &Path,
    notifier: HaStoreNotifier,
    sync_mode: HaSyncMode,
    quorum_timeout: Duration,
) -> PathBuf {
    let key = canonical_state_dir(state_dir);
    let mut map = active_notifier_map()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    map.insert(
        key.clone(),
        ActiveHaNotifier {
            notifier,
            sync_mode,
            quorum_timeout,
        },
    );
    key
}

/// Look up the active [`ActiveHaNotifier`] registered for `state_dir`, if any.
#[must_use]
pub fn active_notifier(state_dir: &Path) -> Option<ActiveHaNotifier> {
    let canon = canonical_state_dir(state_dir);
    let map = active_notifier_map()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    map.get(&canon).or_else(|| map.get(state_dir)).cloned()
}

fn unregister_active_notifier(key: &Path, state: &Arc<ReplicatorState>) {
    let mut map = active_notifier_map()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if map
        .get(key)
        .is_some_and(|entry| Arc::ptr_eq(&entry.notifier.state, state))
    {
        map.remove(key);
    }
}

/// Live handle owning a daemon's [`HaSocketHandle`] and optional WAL store replicator thread.
pub struct DaemonHaBridge {
    node: Arc<HaSocketHandle>,
    accept_sync: Arc<AtomicBool>,
    read_replicas: Vec<String>,
    ha_sync_mode: HaSyncMode,
    replicator_state: Arc<ReplicatorState>,
    replicator: Mutex<Option<JoinHandle<()>>>,
    registered_dir: Mutex<Option<PathBuf>>,
}

impl DaemonHaBridge {
    /// Start a live [`DaemonHaBridge`] according to `config`.
    ///
    /// # Errors
    ///
    /// Returns [`BridgeError`] if binding the TCP listener, starting [`HaReplicaNode`], or
    /// spawning the optional WAL store replicator thread fails.
    pub fn start(config: DaemonHaConfig) -> Result<Self, BridgeError> {
        let listener = TcpListener::bind(&config.bind_addr)?;
        Self::start_with_listener(config, listener)
    }

    /// Start a live [`DaemonHaBridge`] using an already-bound `listener`.
    ///
    /// # Errors
    ///
    /// Returns [`BridgeError`] if starting [`HaReplicaNode`] or spawning the optional WAL store
    /// replicator thread fails.
    pub fn start_with_listener(
        config: DaemonHaConfig,
        listener: TcpListener,
    ) -> Result<Self, BridgeError> {
        let accept_sync = Arc::new(AtomicBool::new(config.accept_store_sync));
        let wal_sink: Option<CheckedStoreSyncSink> = if config.accept_store_sync
            && let Some(dir) = config.state_dir.clone()
        {
            let flag = Arc::clone(&accept_sync);
            Some(Arc::new(move |payload: &[u8]| {
                if !flag.load(Ordering::Acquire) {
                    return true;
                }
                match apply_store_sync_frame(&dir, payload) {
                    Ok(_) => true,
                    Err(err) => {
                        eprintln!("purr: ha: store sync apply failed: {err}");
                        false
                    }
                }
            }))
        } else {
            None
        };

        let ha_cfg = HaNodeConfig {
            id: config.node_id,
            bind_addr: config.bind_addr,
            peers: config.peers,
            mac_key: config.mac_key,
            lease_ms: config.lease_ms,
            heartbeat_ms: config.heartbeat_ms,
            read_wait_ms: config.read_wait_ms,
            initial_leader: config.initial_leader,
            promotion_policy: config.promotion_policy,
            total_voters: config.total_voters,
        };
        let node = Arc::new(HaReplicaNode::start_with_listener_and_checked_sink(
            ha_cfg, listener, wal_sink,
        )?);
        let bridge = Self {
            node,
            accept_sync,
            read_replicas: config.read_replicas,
            ha_sync_mode: config.ha_sync_mode,
            replicator_state: Arc::new(ReplicatorState::new()),
            replicator: Mutex::new(None),
            registered_dir: Mutex::new(None),
        };
        if config.replicate_store
            && let Some(dir) = config.state_dir
        {
            bridge.enable_wal_replicator(dir, config.wal_sync_interval_ms)?;
        }
        Ok(bridge)
    }

    /// Start a bridge only when `config` is `Some`; returns `Ok(None)` with zero overhead when
    /// single-controller defaults apply.
    ///
    /// # Errors
    ///
    /// Returns [`BridgeError`] if `config` is `Some` and startup fails.
    pub fn start_if_enabled(config: Option<DaemonHaConfig>) -> Result<Option<Self>, BridgeError> {
        match config {
            Some(cfg) => Self::start(cfg).map(Some),
            None => Ok(None),
        }
    }

    /// Bound TCP address (`ip:port`) serving `PHAR` and `PHAC` traffic.
    #[must_use]
    pub fn listen_addr(&self) -> &str {
        self.node.listen_addr()
    }

    /// Bound [`SocketAddr`] of the HA listener.
    #[must_use]
    pub fn socket_addr(&self) -> SocketAddr {
        self.node.socket_addr()
    }

    /// Configured read-replica endpoints.
    #[must_use]
    pub fn read_replicas(&self) -> &[String] {
        &self.read_replicas
    }

    /// Current HA role of this daemon node.
    #[must_use]
    pub fn role(&self) -> HaRole {
        self.node.role()
    }

    /// Current leader election epoch.
    #[must_use]
    pub fn epoch(&self) -> u64 {
        self.node.epoch()
    }

    /// Highest replicated sequence applied locally.
    #[must_use]
    pub fn applied_seq(&self) -> u64 {
        self.node.applied_seq()
    }

    /// Highest replicated sequence known committed.
    #[must_use]
    pub fn committed_seq(&self) -> u64 {
        self.node.committed_seq()
    }

    /// Known leader TCP socket address, if learned.
    #[must_use]
    pub fn leader_addr(&self) -> Option<String> {
        self.node.leader_addr()
    }

    /// Return a lightweight cloneable notifier wired to this bridge's WAL replicator.
    #[must_use]
    pub fn store_notifier(&self) -> HaStoreNotifier {
        HaStoreNotifier {
            state: Arc::clone(&self.replicator_state),
        }
    }

    /// Return the configured replication durability mode.
    #[must_use]
    pub const fn ha_sync_mode(&self) -> HaSyncMode {
        self.ha_sync_mode
    }

    /// Disable the incoming `PHSF` store-file sync sink so late replication frames cannot
    /// overwrite a promoted controller's active store.
    pub fn disable_store_sync_sink(&self) {
        self.accept_sync.store(false, Ordering::Release);
    }

    /// Submit a payload directly through this node's replicated quorum commit pipeline.
    #[must_use]
    pub fn commit_payload(&self, payload: Vec<u8>) -> ClientHaResponse {
        self.node.commit_internal(payload)
    }

    /// Spawn the background store scanner that replicates `state_dir` files over `PHAR` while
    /// this node holds leadership.
    ///
    /// # Errors
    ///
    /// Returns [`BridgeError::Io`] if spawning the replicator thread fails.
    pub fn enable_wal_replicator(
        &self,
        state_dir: PathBuf,
        interval_ms: u64,
    ) -> Result<(), BridgeError> {
        let Ok(mut slot) = self.replicator.lock() else {
            return Err(BridgeError::Io(io::Error::other(
                "HA replicator mutex poisoned",
            )));
        };
        if slot.is_some() {
            return Ok(());
        }
        let interval = Duration::from_millis(interval_ms.clamp(10, 500));
        let node = Arc::clone(&self.node);
        let state = Arc::clone(&self.replicator_state);
        state.running.store(true, Ordering::Release);
        {
            let mut guard = state.lock_sync();
            guard.wake = true;
            state.wake_cond.notify_all();
        }
        let key = register_active_notifier(
            &state_dir,
            self.store_notifier(),
            self.ha_sync_mode,
            Duration::from_millis(DEFAULT_QUORUM_SYNC_TIMEOUT_MS),
        );
        let handle = match thread::Builder::new()
            .name(format!("purr-ha-wal-{}", node.node_id()))
            .spawn(move || run_wal_replicator(node, state_dir, interval, state))
        {
            Ok(handle) => handle,
            Err(err) => {
                self.replicator_state
                    .running
                    .store(false, Ordering::Release);
                unregister_active_notifier(&key, &self.replicator_state);
                return Err(BridgeError::Io(err));
            }
        };
        let mut reg = self
            .registered_dir
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *reg = Some(key);
        *slot = Some(handle);
        Ok(())
    }

    /// Stop the store replicator and underlying [`HaReplicaNode`] cleanly (idempotent).
    pub fn stop(&self) {
        self.disable_store_sync_sink();
        let reg_key = match self.registered_dir.lock() {
            Ok(mut guard) => guard.take(),
            Err(poison) => poison.into_inner().take(),
        };
        if let Some(key) = reg_key {
            unregister_active_notifier(&key, &self.replicator_state);
        }
        self.replicator_state.signal_stop();
        let handle = match self.replicator.lock() {
            Ok(mut guard) => guard.take(),
            Err(poison) => poison.into_inner().take(),
        };
        if let Some(join) = handle
            && join.join().is_err()
        {
            // Continue shutting down the underlying HA socket handle.
        }
        self.node.stop();
    }
}

impl Drop for DaemonHaBridge {
    fn drop(&mut self) {
        self.stop();
    }
}

struct RunningGuard(Arc<ReplicatorState>);

impl Drop for RunningGuard {
    fn drop(&mut self) {
        self.0.running.store(false, Ordering::Release);
        let _guard = self.0.lock_sync();
        self.0.ack_cond.notify_all();
    }
}

struct ReplicatorCache {
    source: Option<(u64, u64)>,
    sent_chunks: BTreeMap<(String, u64), (u64, u64)>,
    sent_lengths: BTreeMap<String, u64>,
    sent_atomic: BTreeMap<String, (u64, u64)>,
    frontier_offsets: BTreeMap<String, u64>,
    buf: Vec<u8>,
}

impl ReplicatorCache {
    fn new() -> Self {
        Self {
            source: None,
            sent_chunks: BTreeMap::new(),
            sent_lengths: BTreeMap::new(),
            sent_atomic: BTreeMap::new(),
            frontier_offsets: BTreeMap::new(),
            buf: vec![0_u8; STORE_SYNC_CHUNK_BYTES],
        }
    }
}

fn run_wal_replicator(
    node: Arc<HaSocketHandle>,
    state_dir: PathBuf,
    interval: Duration,
    state: Arc<ReplicatorState>,
) {
    let _running = RunningGuard(Arc::clone(&state));
    let mut cache = ReplicatorCache::new();
    let max_backoff = interval.max(Duration::from_millis(250));
    let mut delay = interval;
    let mut scan_count = 0_u64;

    loop {
        if state.stop.load(Ordering::Acquire) {
            break;
        }
        let target_gen = state.take_target_gen();
        if node.role() == HaRole::Leader {
            let full_verify = scan_count.is_multiple_of(FULL_VERIFY_EVERY_SCANS);
            let ok =
                scan_and_replicate_once(&node, &state_dir, &mut cache, full_verify, &state.stop);
            state.finish_scan(target_gen, ok);
            if ok {
                delay = interval;
            } else {
                delay = delay.saturating_mul(2).min(max_backoff);
            }
            scan_count = scan_count.wrapping_add(1);
        } else {
            delay = interval;
        }
        state.wait_interval(delay);
    }
}

fn store_identity(dir: &Path) -> Option<(u64, u64)> {
    let meta = fs::metadata(dir).ok()?;
    meta.is_dir().then(|| (meta.dev(), meta.ino()))
}

fn scan_and_replicate_once(
    node: &HaSocketHandle,
    state_dir: &Path,
    cache: &mut ReplicatorCache,
    full_verify: bool,
    stop: &AtomicBool,
) -> bool {
    let Some(source) = store_identity(state_dir) else {
        return false;
    };
    if cache.source.is_some_and(|original| original != source) {
        return false;
    }
    let Ok(entries) = fs::read_dir(state_dir) else {
        return false;
    };
    let mut files = Vec::new();
    let mut saw_wal = false;
    for entry in entries {
        let Ok(entry) = entry else {
            return false;
        };
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let Some(kind) = classify_store_file(&name) else {
            continue;
        };
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            return false;
        };
        if !meta.is_file() {
            return false;
        }
        saw_wal |= kind == StoreFileKind::Wal && meta.len() > 0;
        files.push((kind.priority(), kind, name, path, meta.len()));
    }
    if saw_wal {
        cache.source = Some(source);
    }
    files.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.cmp(&b.2)));

    for (_prio, kind, name, path, file_len) in files {
        if stop.load(Ordering::Acquire) || node.role() != HaRole::Leader {
            return false;
        }
        let ok = if kind.is_atomic() {
            replicate_atomic_file(node, &name, &path, file_len, &mut cache.sent_atomic, stop)
        } else {
            replicate_positional_file(node, &name, &path, file_len, cache, full_verify, stop)
        };
        if !ok {
            return false;
        }
    }
    // Keys can be mirrored before the first segment exists, but they cannot
    // confirm that a WAL write was replicated.
    saw_wal
        && !stop.load(Ordering::Acquire)
        && node.role() == HaRole::Leader
        && store_identity(state_dir) == Some(source)
}

fn replicate_atomic_file(
    node: &HaSocketHandle,
    name: &str,
    path: &Path,
    file_len: u64,
    sent_atomic: &mut BTreeMap<String, (u64, u64)>,
    stop: &AtomicBool,
) -> bool {
    let Ok(bytes) = fs::read(path) else {
        return false;
    };
    let actual_len = bytes.len() as u64;
    if actual_len != file_len {
        return false;
    }
    let hash = fnv1a_64(&bytes);
    if sent_atomic.get(name) == Some(&(actual_len, hash)) {
        return true;
    }
    if bytes.len() <= STORE_SYNC_CHUNK_BYTES {
        let frame = StoreSyncFrame {
            flags: FLAG_ATOMIC_SINGLE,
            file_name: name.to_owned(),
            offset: 0,
            file_len,
            data: bytes,
        };
        if commit_store_frame(node, &frame) {
            sent_atomic.insert(name.to_owned(), (actual_len, hash));
            return true;
        }
        return false;
    }
    let mut offset = 0_usize;
    while offset < bytes.len() {
        if stop.load(Ordering::Acquire) || node.role() != HaRole::Leader {
            return false;
        }
        let end = offset
            .saturating_add(STORE_SYNC_CHUNK_BYTES)
            .min(bytes.len());
        let flags = if end == bytes.len() {
            FLAG_ATOMIC_COMMIT
        } else {
            FLAG_ATOMIC_PART
        };
        let frame = StoreSyncFrame {
            flags,
            file_name: name.to_owned(),
            offset: offset as u64,
            file_len: actual_len,
            data: bytes[offset..end].to_vec(),
        };
        if !commit_store_frame(node, &frame) {
            return false;
        }
        offset = end;
    }
    sent_atomic.insert(name.to_owned(), (actual_len, hash));
    true
}

fn replicate_positional_file(
    node: &HaSocketHandle,
    name: &str,
    path: &Path,
    file_len: u64,
    cache: &mut ReplicatorCache,
    full_verify: bool,
    stop: &AtomicBool,
) -> bool {
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let prev_len = cache.sent_lengths.get(name).copied();
    let is_known_wal = name.starts_with("wal-")
        && prev_len == Some(file_len)
        && file_len >= STORE_SYNC_CHUNK_BYTES as u64;
    let saved_frontier = cache.frontier_offsets.get(name).copied().unwrap_or(0);
    let use_frontier = is_known_wal && !full_verify && saved_frontier < file_len;
    let mut offset = if use_frontier { saved_frontier } else { 0_u64 };
    if offset > 0 && file.seek(SeekFrom::Start(offset)).is_err() {
        return false;
    }
    // Bound the read to the captured prefix. An append racing this scan must
    // neither starve later files nor count towards this generation.
    let mut prefix = file.take(file_len - offset);
    let mut sent_any = false;
    let mut last_nonzero_chunk = use_frontier.then_some(saved_frontier);

    loop {
        if stop.load(Ordering::Acquire) || node.role() != HaRole::Leader {
            return false;
        }
        let Ok(n) = prefix.read(&mut cache.buf) else {
            return false;
        };
        if n == 0 {
            if offset != file_len {
                return false;
            }
            break;
        }
        let chunk = &cache.buf[..n];
        let chunk_len = n as u64;
        let is_zero = all_zeros(chunk);
        let key = (name.to_owned(), offset);
        let prev = cache.sent_chunks.get(&key).copied();
        if is_zero {
            if prev.is_none() {
                offset = offset.saturating_add(chunk_len);
                continue;
            }
        } else {
            last_nonzero_chunk = Some(offset);
        }
        let hash = fnv1a_64(chunk);
        if prev == Some((chunk_len, hash)) {
            offset = offset.saturating_add(chunk_len);
            continue;
        }
        let frame = StoreSyncFrame {
            flags: FLAG_POSITIONAL,
            file_name: name.to_owned(),
            offset,
            file_len,
            data: chunk.to_vec(),
        };
        if !commit_store_frame(node, &frame) {
            return false;
        }
        cache.sent_chunks.insert(key, (chunk_len, hash));
        sent_any = true;
        offset = offset.saturating_add(chunk_len);
    }
    if !sent_any && prev_len != Some(file_len) {
        let frame = StoreSyncFrame {
            flags: FLAG_POSITIONAL,
            file_name: name.to_owned(),
            offset: 0,
            file_len,
            data: Vec::new(),
        };
        if !commit_store_frame(node, &frame) {
            return false;
        }
    }
    if let Some(frontier) = last_nonzero_chunk {
        cache.frontier_offsets.insert(name.to_owned(), frontier);
    } else {
        cache.frontier_offsets.remove(name);
    }
    cache.sent_lengths.insert(name.to_owned(), file_len);
    true
}

fn commit_store_frame(node: &HaSocketHandle, frame: &StoreSyncFrame) -> bool {
    let Ok(payload) = frame.encode() else {
        return false;
    };
    matches!(
        node.commit_internal(payload),
        ClientHaResponse::WriteAck { .. }
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use purr_conf::ControllerEndpoint;
    use tempfile::tempdir;

    mod scans;

    #[test]
    fn purr_daemon_ha_boot_and_bridge_disabled_for_single_controller() {
        let single = HaSettings {
            controllers: vec![ControllerEndpoint {
                host: "ctl1".into(),
                addr: Some("127.0.0.1".into()),
                port: 6817,
            }],
            ..HaSettings::default()
        };
        assert!(!is_ha_enabled(&single));
        assert!(
            DaemonHaConfig::from_ha_settings(
                &single,
                "ctl1",
                "127.0.0.1:6817".into(),
                b"secret".to_vec(),
                true,
                HaPromotionPolicy::FollowerOnly,
                None,
            )
            .is_none()
        );
        let started = DaemonHaBridge::start_if_enabled(None);
        assert!(matches!(started, Ok(None)));

        let multi = HaSettings {
            controllers: vec![
                ControllerEndpoint {
                    host: "ctl1".into(),
                    addr: Some("127.0.0.1".into()),
                    port: 16817,
                },
                ControllerEndpoint {
                    host: "ctl2".into(),
                    addr: Some("127.0.0.1".into()),
                    port: 16818,
                },
            ],
            read_replicas: vec!["127.0.0.1:16820".into()],
            witness: Some("127.0.0.1:16830".into()),
            lease_ms: 2_000,
            heartbeat_ms: 200,
        };
        assert!(is_ha_enabled(&multi));
        let cfg = DaemonHaConfig::from_ha_settings(
            &multi,
            "ctl1",
            "127.0.0.1:16817".into(),
            b"secret".to_vec(),
            true,
            HaPromotionPolicy::FollowerOnly,
            None,
        );
        assert!(cfg.is_some());
        if let Some(cfg) = cfg {
            assert_eq!(cfg.total_voters, 3);
            assert_eq!(cfg.peers.len(), 2);
            assert_eq!(cfg.peers[0].id, "ctl2");
            assert_eq!(cfg.peers[1].id, "witness");
            assert_eq!(cfg.read_replicas, vec!["127.0.0.1:16820"]);
        }
    }

    #[test]
    fn store_sync_frame_validation_round_trip_and_symlink_rejection()
    -> Result<(), Box<dyn std::error::Error>> {
        assert!(is_replicable_store_file("key"));
        assert!(is_replicable_store_file("wal-000000000001.log"));
        assert!(is_replicable_store_file("snap-000000000010.bin"));
        assert!(is_replicable_store_file("history-000000000001.log"));
        assert!(is_replicable_store_file("history-000000000001.idx"));
        assert!(is_replicable_store_file("nodes-000000000001.log"));

        for bad in [
            "",
            "lock",
            "../wal-000000000001.log",
            "sub/wal-000000000001.log",
            ".hidden",
            "wal-abc.log",
            "notes.txt",
        ] {
            assert!(!is_replicable_store_file(bad), "should reject {bad}");
        }

        let frame = StoreSyncFrame {
            flags: FLAG_POSITIONAL,
            file_name: "wal-000000000001.log".into(),
            offset: 24,
            file_len: 1024,
            data: b"committed-wal-record".to_vec(),
        };
        let encoded = frame.encode()?;
        assert_eq!(StoreSyncFrame::decode(&encoded)?, frame);

        let dir = tempdir()?;
        assert!(apply_store_sync_frame(dir.path(), &encoded)?);
        let written = fs::read(dir.path().join("wal-000000000001.log"))?;
        assert_eq!(written.len(), 1024);
        assert_eq!(&written[24..44], b"committed-wal-record");
        assert!(!apply_store_sync_frame(dir.path(), b"OTHER_PAYLOAD")?);

        // Symlink destination must be refused.
        let outside = dir.path().join("outside");
        fs::write(&outside, b"untouched")?;
        std::os::unix::fs::symlink(&outside, dir.path().join("key"))?;
        let key_frame = StoreSyncFrame {
            flags: FLAG_ATOMIC_SINGLE,
            file_name: "key".into(),
            offset: 0,
            file_len: 4,
            data: b"evil".to_vec(),
        }
        .encode()?;
        assert!(matches!(
            apply_store_sync_frame(dir.path(), &key_frame),
            Err(BridgeError::UnsafePath(_))
        ));
        assert_eq!(fs::read(&outside)?, b"untouched");
        Ok(())
    }

    fn start_bridge_pair(
        primary_dir: &Path,
        standby_dir: &Path,
        key: &[u8],
        wal_sync_interval_ms: u64,
        primary_sync_mode: HaSyncMode,
    ) -> Result<(DaemonHaBridge, DaemonHaBridge), BridgeError> {
        let l1 = TcpListener::bind("127.0.0.1:0")?;
        let l2 = TcpListener::bind("127.0.0.1:0")?;
        let a1 = l1.local_addr()?.to_string();
        let a2 = l2.local_addr()?.to_string();
        let standby = DaemonHaBridge::start_with_listener(
            DaemonHaConfig {
                node_id: "ctl2".into(),
                bind_addr: a2.clone(),
                peers: vec![PeerEndpoint {
                    id: "ctl1".into(),
                    addr: a1.clone(),
                }],
                read_replicas: Vec::new(),
                mac_key: key.to_vec(),
                lease_ms: 5_000,
                heartbeat_ms: 100,
                read_wait_ms: 200,
                initial_leader: false,
                promotion_policy: HaPromotionPolicy::FollowerOnly,
                total_voters: 2,
                state_dir: Some(standby_dir.to_path_buf()),
                accept_store_sync: true,
                replicate_store: false,
                wal_sync_interval_ms,
                ha_sync_mode: HaSyncMode::AsyncPush,
            },
            l2,
        )?;
        let primary = DaemonHaBridge::start_with_listener(
            DaemonHaConfig {
                node_id: "ctl1".into(),
                bind_addr: a1,
                peers: vec![PeerEndpoint {
                    id: "ctl2".into(),
                    addr: a2,
                }],
                read_replicas: Vec::new(),
                mac_key: key.to_vec(),
                lease_ms: 5_000,
                heartbeat_ms: 100,
                read_wait_ms: 200,
                initial_leader: true,
                promotion_policy: HaPromotionPolicy::FollowerOnly,
                total_voters: 2,
                state_dir: Some(primary_dir.to_path_buf()),
                accept_store_sync: false,
                replicate_store: true,
                wal_sync_interval_ms,
                ha_sync_mode: primary_sync_mode,
            },
            l1,
        )?;
        Ok((primary, standby))
    }

    #[test]
    fn purr_daemon_ha_boot_and_bridge_replicates_preallocated_wal_changes()
    -> Result<(), Box<dyn std::error::Error>> {
        let primary_dir = tempdir()?;
        let standby_dir = tempdir()?;
        let key = b"daemon-bridge-test-mac-key-0001";

        // Pre-populate primary with key + 1 MiB zero-filled WAL file (matching purr-store).
        fs::write(primary_dir.path().join("key"), b"0123456789abcdef")?;
        let mut wal = vec![0_u8; 1 << 20];
        wal[..24].copy_from_slice(b"PURW_HEADER_BYTES_000001");
        fs::write(primary_dir.path().join("wal-000000000001.log"), &wal)?;

        let (primary, standby) = start_bridge_pair(
            primary_dir.path(),
            standby_dir.path(),
            key,
            20,
            HaSyncMode::AsyncPush,
        )?;

        // Overwrite inside the pre-allocated 1 MiB region (file length does not change).
        let wait_for = |pred: &dyn Fn() -> bool| -> bool {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while std::time::Instant::now() < deadline {
                if pred() {
                    return true;
                }
                thread::sleep(Duration::from_millis(20));
            }
            false
        };
        assert!(wait_for(&|| {
            fs::read(standby_dir.path().join("key")).ok().as_deref() == Some(b"0123456789abcdef")
                && fs::read(standby_dir.path().join("wal-000000000001.log")).is_ok_and(|bytes| {
                    bytes.len() == (1 << 20) && &bytes[..24] == b"PURW_HEADER_BYTES_000001"
                })
        }));

        let pf = OpenOptions::new()
            .write(true)
            .open(primary_dir.path().join("wal-000000000001.log"))?;
        pf.write_all_at(b"JOB_COMMIT_FRAME_42", 24)?;
        pf.sync_data()?;
        assert!(wait_for(&|| {
            fs::read(standby_dir.path().join("wal-000000000001.log"))
                .is_ok_and(|bytes| &bytes[24..43] == b"JOB_COMMIT_FRAME_42")
        }));

        // Once sink is disabled upon promotion, further frames never overwrite standby store.
        standby.disable_store_sync_sink();
        pf.write_all_at(b"LATE_FRAME_IGNORED!", 43)?;
        pf.sync_data()?;
        thread::sleep(Duration::from_millis(120));
        let final_bytes = fs::read(standby_dir.path().join("wal-000000000001.log"))?;
        assert_ne!(&final_bytes[43..62], b"LATE_FRAME_IGNORED!");

        primary.stop();
        standby.stop();
        Ok(())
    }

    #[test]
    fn event_driven_ha_replication_pushes_immediately_and_quorum_fences_dead_peer()
    -> Result<(), Box<dyn std::error::Error>> {
        let primary_dir = tempdir()?;
        let standby_dir = tempdir()?;
        let key = b"event-driven-ha-mac-key-00000001";

        let mut wal = vec![0_u8; 1 << 20];
        wal[..24].copy_from_slice(b"PURW_HEADER_BYTES_000002");
        fs::write(primary_dir.path().join("wal-000000000001.log"), &wal)?;

        let (primary, standby) = start_bridge_pair(
            primary_dir.path(),
            standby_dir.path(),
            key,
            500,
            HaSyncMode::Quorum,
        )?;

        let active = active_notifier(primary_dir.path()).ok_or("primary notifier registered")?;
        assert_eq!(active.sync_mode, HaSyncMode::Quorum);
        assert!(
            active
                .notifier
                .wait_quorum_replicated(Duration::from_secs(2))
        );

        // Write into the pre-allocated WAL with poll interval set to 500ms; event-driven wake
        // must push to standby far faster than the poll timer.
        let pf = OpenOptions::new()
            .write(true)
            .open(primary_dir.path().join("wal-000000000001.log"))?;
        pf.write_all_at(b"FAST_PUSH_FRAME_99", 24)?;
        pf.sync_data()?;
        let start = Instant::now();
        active.notifier.notify_commit();
        let deadline = start + Duration::from_secs(2);
        let mut replicated_at = None;
        while Instant::now() < deadline {
            if fs::read(standby_dir.path().join("wal-000000000001.log")).is_ok_and(|bytes| {
                bytes.len() == (1 << 20) && &bytes[24..42] == b"FAST_PUSH_FRAME_99"
            }) {
                replicated_at = Some(start.elapsed());
                break;
            }
            thread::yield_now();
        }
        let elapsed = replicated_at.ok_or("event-driven replication completed")?;
        assert!(
            elapsed < Duration::from_millis(200),
            "event-driven replication took {elapsed:?} despite 500ms poll interval"
        );
        eprintln!(
            "measured_event_driven_ha_replication_us={}",
            elapsed.as_micros()
        );

        // Quorum wait returns true while peer is live.
        pf.write_all_at(b"QUORUM_COMMIT_OK!!", 42)?;
        pf.sync_data()?;
        let q_start = Instant::now();
        assert!(
            active
                .notifier
                .wait_quorum_replicated(Duration::from_secs(1))
        );
        eprintln!(
            "measured_quorum_ha_replication_us={}",
            q_start.elapsed().as_micros()
        );
        let standby_bytes = fs::read(standby_dir.path().join("wal-000000000001.log"))?;
        assert_eq!(&standby_bytes[42..60], b"QUORUM_COMMIT_OK!!");

        // Stop standby; quorum wait must fail closed (fenced) before proceeding.
        standby.stop();
        pf.write_all_at(b"FENCED_NO_QUORUM!!", 60)?;
        pf.sync_data()?;
        assert!(
            !active
                .notifier
                .wait_quorum_replicated(Duration::from_millis(250)),
            "quorum wait must fail closed when peer is down"
        );

        primary.stop();
        assert!(active_notifier(primary_dir.path()).is_none());
        Ok(())
    }

    #[test]
    fn atomic_staging_rejects_missing_prefix_and_truncates_shrunken_retry() {
        let dir = tempdir().expect("tempdir");
        // Non-zero offset without prior offset=0 staging must be rejected (second-step trap).
        let orphan = StoreSyncFrame {
            flags: FLAG_ATOMIC_COMMIT,
            file_name: "snap-000000000001.bin".into(),
            offset: 8,
            file_len: 16,
            data: b"taildata".to_vec(),
        }
        .encode()
        .expect("encode orphan");
        assert!(apply_store_sync_frame(dir.path(), &orphan).is_err());

        // Interrupted larger staging file (L1 = 16) followed by shorter 2-part retry (L2 = 10)
        // must produce exact 10-byte target without leaking stale tail bytes.
        let stale_part = StoreSyncFrame {
            flags: FLAG_ATOMIC_PART,
            file_name: "snap-000000000001.bin".into(),
            offset: 0,
            file_len: 16,
            data: b"0123456789ABCDEF".to_vec(),
        }
        .encode()
        .expect("encode stale_part");
        assert_eq!(
            apply_store_sync_frame(dir.path(), &stale_part).ok(),
            Some(true)
        );

        let retry_p0 = StoreSyncFrame {
            flags: FLAG_ATOMIC_PART,
            file_name: "snap-000000000001.bin".into(),
            offset: 0,
            file_len: 10,
            data: b"hello".to_vec(),
        }
        .encode()
        .expect("encode retry_p0");
        let retry_p1 = StoreSyncFrame {
            flags: FLAG_ATOMIC_COMMIT,
            file_name: "snap-000000000001.bin".into(),
            offset: 5,
            file_len: 10,
            data: b"world".to_vec(),
        }
        .encode()
        .expect("encode retry_p1");
        assert_eq!(
            apply_store_sync_frame(dir.path(), &retry_p0).ok(),
            Some(true)
        );
        assert_eq!(
            apply_store_sync_frame(dir.path(), &retry_p1).ok(),
            Some(true)
        );
        assert_eq!(
            fs::read(dir.path().join("snap-000000000001.bin")).expect("read snap"),
            b"helloworld"
        );
    }
}
