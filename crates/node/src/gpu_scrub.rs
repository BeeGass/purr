//! An exclusive node and a durable, host-bound obligation to clean it.
//! No user task starts before verified clearance. A failed exit readback
//! keeps the intent even after the ordinary run directory is collected.
//!
//! Enrollment is anchored to the spool `epoch` inode via the
//! `user.purr.gpu-scrub-enrolled-v1` extended attribute and recorded inside
//! `Binding` and `Intent`, so deleting all three scrub state files while
//! leaving `epoch` intact fails closed instead of re-enrolling fresh.
//! Existing pre-xattr v1 enrollments lacking both the xattr and embedded
//! `epoch` field remain readable for backward compatibility until migrated
//! offline; they are never silently downgraded once anchored.
mod site;

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use purr_core::cluster::NodeParams;
use purr_core::gpu_scrub::Policy;
use purr_core::ids::Run;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::proto::Order;
use crate::spool;

const ANCHOR: &str = "user.purr.gpu-scrub-enrolled-v1";
const EPOCH: &str = "epoch";
const BINDING: &str = "gpu-scrub-binding-v1";
const INTENT: &str = "gpu-scrub-intent-v1";
const RECEIPT: &str = "gpu-scrub-receipt-v1";
const LOCK: &str = "gpu-scrub-lock";
const WITNESS: &str = "gpu-scrub-owner-v1";
const ATTESTATION_SCOPE: &str = "site_program_verified";
const MAX_RECORD_BYTES: u64 = 1 << 20;
const MAX_EPOCH_BYTES: u64 = 4096;
pub(crate) const MARKER: &str = "gpu-scrub-managed";
pub(crate) const FAILED: &str = "gpu-scrub-failed";

/// Process-local telemetry snapshot for GPU clearance operations.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "E10-WAVE2: ScrubMetrics snapshot API awaiting Wave 2 daemon/telemetry wiring"
    )
)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ScrubMetrics {
    pub(crate) successes: u64,
    pub(crate) dirty_readbacks: u64,
    pub(crate) malformed_replies: u64,
    pub(crate) timeouts: u64,
    pub(crate) busy_lock_hits: u64,
    pub(crate) recoveries: u64,
}

static SUCCESSES: AtomicU64 = AtomicU64::new(0);
static DIRTY_READBACKS: AtomicU64 = AtomicU64::new(0);
static MALFORMED_REPLIES: AtomicU64 = AtomicU64::new(0);
static TIMEOUTS: AtomicU64 = AtomicU64::new(0);
static BUSY_LOCK_HITS: AtomicU64 = AtomicU64::new(0);
static RECOVERIES: AtomicU64 = AtomicU64::new(0);

/// Returns a snapshot of GPU clearance counters accumulated in this process.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "E10-WAVE2: ScrubMetrics snapshot API awaiting Wave 2 daemon/telemetry wiring"
    )
)]
pub(crate) fn metrics() -> ScrubMetrics {
    ScrubMetrics {
        successes: SUCCESSES.load(Ordering::Relaxed),
        dirty_readbacks: DIRTY_READBACKS.load(Ordering::Relaxed),
        malformed_replies: MALFORMED_REPLIES.load(Ordering::Relaxed),
        timeouts: TIMEOUTS.load(Ordering::Relaxed),
        busy_lock_hits: BUSY_LOCK_HITS.load(Ordering::Relaxed),
        recoveries: RECOVERIES.load(Ordering::Relaxed),
    }
}

fn record_dirty_readback() {
    DIRTY_READBACKS.fetch_add(1, Ordering::Relaxed);
}

fn record_malformed_reply() {
    MALFORMED_REPLIES.fetch_add(1, Ordering::Relaxed);
}

fn record_timeout() {
    TIMEOUTS.fetch_add(1, Ordering::Relaxed);
}

fn record_busy_lock() {
    BUSY_LOCK_HITS.fetch_add(1, Ordering::Relaxed);
}

/// Only a supervisor that failed admission before the sole allocation
/// node started work can attest that retry cannot duplicate execution.
pub(crate) fn admission_failure(run: Run) -> String {
    format!("admission {} {}", run.job, run.attempt)
}

pub(crate) fn never_started(job: &Path, run: Run) -> bool {
    fs::read(job.join(FAILED)).is_ok_and(|bytes| bytes == admission_failure(run).as_bytes())
}

fn error(why: &str) -> io::Error {
    io::Error::other(format!("GPU clearance: {why}"))
}

fn trusted_uid() -> u32 {
    #[cfg(test)]
    {
        if let Some(uid) = test_uid::current() {
            return uid;
        }
    }
    0
}

fn is_trusted_caller() -> bool {
    #[cfg(test)]
    {
        if let Some(uid) = test_uid::current() {
            return rustix::process::geteuid().as_raw() == uid;
        }
    }
    rustix::process::geteuid().is_root()
}

fn hostname() -> io::Result<String> {
    rustix::system::uname()
        .nodename()
        .to_str()
        .map(str::to_owned)
        .map_err(io::Error::other)
}

fn machine() -> io::Result<String> {
    let id = fs::read_to_string("/etc/machine-id")?;
    let id = id.trim();
    if id.len() != 32 || !id.bytes().all(|n| n.is_ascii_hexdigit()) || id.bytes().all(|n| n == b'0')
    {
        return Err(error("unknown physical host"));
    }
    Ok(id.into())
}

fn boot() -> io::Result<String> {
    let id = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    if id.trim().len() != 36 {
        return Err(error("unknown boot identity"));
    }
    Ok(id)
}

fn nonce() -> io::Result<u128> {
    let mut bytes = [0u8; 16];
    purr_sys::os::random(&mut bytes)?;
    Ok(u128::from_le_bytes(bytes))
}

fn guard(dir: &Path) -> io::Result<()> {
    let uid = trusted_uid();
    if !is_trusted_caller() || !dir.is_absolute() {
        return Err(error("requires a trusted root-owned local spool"));
    }
    for part in dir.ancestors() {
        let meta = fs::symlink_metadata(part)?;
        let owner_ok = meta.uid() == 0 || (uid != 0 && meta.uid() == uid);
        let mode_ok = meta.mode() & 0o022 == 0 || (uid != 0 && meta.mode() & 0o1000 != 0);
        if !meta.is_dir() || !owner_ok || !mode_ok {
            return Err(error("untrusted component of cleanup spool path"));
        }
    }
    Ok(())
}

/// Exclusive `flock` lease that explicitly unlocks the kernel open file
/// description on drop before closing the descriptor, preventing a concurrent
/// thread's `fork()`-before-`execve()` window from holding the lock alive.
pub(super) struct LockLease(File);

impl std::ops::Deref for LockLease {
    type Target = File;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Drop for LockLease {
    fn drop(&mut self) {
        if let Err(_err) = self.0.unlock() {}
    }
}

fn lock(dir: &Path, name: &str) -> io::Result<File> {
    guard(dir)?;
    let uid = trusted_uid();
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir.join(name))?;
    let stat = file.metadata()?;
    if !stat.is_file() || stat.uid() != uid || stat.mode() & 0o077 != 0 || stat.nlink() != 1 {
        return Err(error("untrusted cleanup lock"));
    }
    file.try_lock().map_err(|_| {
        record_busy_lock();
        error("earlier owner or driver still active")
    })?;
    Ok(file)
}

fn read_record_payload(dir: &Path, name: &str) -> io::Result<Option<Vec<u8>>> {
    let path = dir.join(name);
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(&path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.mode() & 0o077 != 0
        || meta.nlink() != 1
        || meta.len() > MAX_RECORD_BYTES
    {
        return Err(error("invalid cleanup record"));
    }
    guard(dir)?;
    if meta.uid() != trusted_uid() {
        return Err(error("invalid cleanup record"));
    }
    let mut bytes = Vec::new();
    file.take(MAX_RECORD_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_RECORD_BYTES {
        return Err(error("invalid cleanup record"));
    }
    let (digest, payload) = bytes
        .split_at_checked(32)
        .ok_or_else(|| error("truncated cleanup record"))?;
    if Sha256::digest(payload).as_slice() != digest {
        return Err(error("damaged cleanup record"));
    }
    Ok(Some(payload.to_vec()))
}

fn decode_exact<T: DeserializeOwned>(payload: &[u8]) -> io::Result<T> {
    let (value, rest) =
        postcard::take_from_bytes(payload).map_err(|_| error("damaged cleanup record"))?;
    if !rest.is_empty() {
        return Err(error("trailing cleanup data"));
    }
    Ok(value)
}

fn path_exists_or_link(path: &Path) -> bool {
    !matches!(fs::symlink_metadata(path), Err(e) if e.kind() == io::ErrorKind::NotFound)
}

type EpochState = ([u8; 16], Option<[u8; 16]>);

fn epoch_state(dir: &Path, require_owner: bool) -> io::Result<Option<EpochState>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(dir.join(EPOCH))
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.mode() & 0o022 != 0
        || meta.nlink() != 1
        || meta.len() > MAX_EPOCH_BYTES
    {
        return Err(error("invalid spool identity"));
    }
    if require_owner {
        guard(dir)?;
        if meta.uid() != trusted_uid() {
            return Err(error("invalid spool identity"));
        }
    }
    let mut bytes = Vec::new();
    (&file)
        .take(MAX_EPOCH_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)?;
    let epoch: [u8; 16] = bytes
        .try_into()
        .map_err(|_| error("missing enrolled spool identity"))?;
    let mut marker = [0_u8; 16];
    let anchor = match rustix::fs::fgetxattr(&file, ANCHOR, &mut marker[..]) {
        Ok(16) => Some(marker),
        Ok(_) => return Err(error("damaged GPU enrollment anchor")),
        Err(rustix::io::Errno::NODATA | rustix::io::Errno::OPNOTSUPP) => None,
        Err(e) => return Err(e.into()),
    };
    if let Some(anchored) = anchor
        && anchored != epoch
    {
        return Err(error("GPU enrollment anchor mismatch"));
    }
    Ok(Some((epoch, anchor)))
}

fn anchor_epoch(dir: &Path, expected: [u8; 16]) -> io::Result<()> {
    #[cfg(test)]
    fault::check(fault::Point::AnchorBeforeSet, EPOCH)?;
    guard(dir)?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(dir.join(EPOCH))?;
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.uid() != trusted_uid()
        || meta.mode() & 0o022 != 0
        || meta.nlink() != 1
        || meta.len() > MAX_EPOCH_BYTES
    {
        return Err(error("invalid spool identity"));
    }
    let mut bytes = Vec::new();
    (&file)
        .take(MAX_EPOCH_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)?;
    let current: [u8; 16] = bytes
        .try_into()
        .map_err(|_| error("missing enrolled spool identity"))?;
    if current != expected {
        return Err(error("enrolled spool identity changed"));
    }
    let mut marker = [0_u8; 16];
    match rustix::fs::fgetxattr(&file, ANCHOR, &mut marker[..]) {
        Ok(16) if marker == expected => {}
        Ok(_) => return Err(error("GPU enrollment anchor mismatch")),
        Err(rustix::io::Errno::NODATA) => {
            rustix::fs::fsetxattr(&file, ANCHOR, &expected, rustix::fs::XattrFlags::CREATE)?;
            file.sync_all()?;
        }
        Err(e) => return Err(e.into()),
    }
    #[cfg(test)]
    fault::check(fault::Point::AnchorAfterSet, EPOCH)?;
    Ok(())
}

fn persist<T: Serialize>(dir: &Path, name: &str, value: &T) -> io::Result<()> {
    #[cfg(test)]
    fault::check(fault::Point::PersistBeforeWrite, name)?;
    let path = dir.join(name);
    let payload = postcard::to_stdvec(value).map_err(io::Error::other)?;
    let mut bytes = Sha256::digest(&payload).to_vec();
    bytes.extend_from_slice(&payload);
    spool::write(&path, &bytes)?;
    #[cfg(test)]
    fault::check(fault::Point::PersistBeforeDirSync, name)?;
    spool::sync_dir(dir)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Device {
    file: String,
    number: (u32, u32),
    uuid: String,
    capacity: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct LegacyBinding {
    node: String,
    machine: String,
    policy: Policy,
    devices: Vec<Device>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Binding {
    node: String,
    machine: String,
    policy: Policy,
    devices: Vec<Device>,
    epoch: [u8; 16],
}

fn validate_binding_fields(
    node: &str,
    machine_id: &str,
    policy: &Policy,
    devices: &[Device],
    name: &str,
) -> io::Result<()> {
    if node != name
        || !purr_core::equipment::name(name)
        || machine_id != machine()?
        || policy.host != hostname()?
        || !policy.valid()
        || devices.len() != policy.files.len()
    {
        return Err(error("node or enrolled host identity changed"));
    }
    let mut uuids = BTreeSet::new();
    let mut numbers = BTreeSet::new();
    for (file, d) in policy.files.iter().zip(devices) {
        if file != &d.file
            || site::device(file)? != d.number
            || !numbers.insert(d.number)
            || !uuids.insert(&d.uuid)
            || !purr_core::equipment::name(&d.uuid)
            || d.capacity == 0
        {
            return Err(error("invalid or changed whole-device binding"));
        }
    }
    let _ = site::trusted(policy)?;
    Ok(())
}

impl Binding {
    fn validate(&self, name: &str) -> io::Result<()> {
        validate_binding_fields(&self.node, &self.machine, &self.policy, &self.devices, name)
    }

    fn as_legacy(&self) -> LegacyBinding {
        LegacyBinding {
            node: self.node.clone(),
            machine: self.machine.clone(),
            policy: self.policy.clone(),
            devices: self.devices.clone(),
        }
    }
}

impl LegacyBinding {
    fn validate(&self, name: &str) -> io::Result<()> {
        validate_binding_fields(&self.node, &self.machine, &self.policy, &self.devices, name)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum StoredBinding {
    Anchored(Binding),
    /// Pre-xattr v1 enrollment lacking both the `epoch` xattr anchor and the
    /// embedded `epoch` field. Supported for backward compatibility only when
    /// no anchor exists on the `epoch` inode.
    Legacy(LegacyBinding),
}

impl StoredBinding {
    fn policy(&self) -> &Policy {
        match self {
            Self::Anchored(b) => &b.policy,
            Self::Legacy(b) => &b.policy,
        }
    }

    fn validate(&self, name: &str) -> io::Result<()> {
        match self {
            Self::Anchored(b) => b.validate(name),
            Self::Legacy(b) => b.validate(name),
        }
    }

    fn matches(&self, candidate: &Binding) -> bool {
        match self {
            Self::Anchored(b) => b == candidate,
            Self::Legacy(b) => *b == candidate.as_legacy(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Phase {
    Preparing,
    Live,
    Cleaning,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct LegacyIntent {
    binding: LegacyBinding,
    run: Run,
    uid: u32,
    generation: u128,
    boot: String,
    group: PathBuf,
    phase: Phase,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Intent {
    binding: Binding,
    run: Run,
    uid: u32,
    generation: u128,
    boot: String,
    group: PathBuf,
    phase: Phase,
    epoch: [u8; 16],
}

/// Site-program verification metadata saved in `gpu-scrub-receipt-v1`.
///
/// `attestation_scope` is always `"site_program_verified"`, reflecting that
/// clearance rests on locally executed trusted site programs rather than
/// hardware cryptographic attestation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ReceiptProof {
    devices_cleared: u32,
    examined_bytes: u64,
    dirty_bytes: u64,
    clients: u64,
    host_mappings: u64,
    erase_elapsed_us: u64,
    verify_elapsed_us: u64,
    program_sha256: [u8; 32],
    verify_sha256: [u8; 32],
    attestation_scope: String,
}

impl ReceiptProof {
    fn from_clear(proof: site::ClearProof) -> Self {
        Self {
            devices_cleared: proof.devices_cleared,
            examined_bytes: proof.examined_bytes,
            dirty_bytes: proof.dirty_bytes,
            clients: proof.clients,
            host_mappings: proof.host_mappings,
            erase_elapsed_us: proof.erase_elapsed_us,
            verify_elapsed_us: proof.verify_elapsed_us,
            program_sha256: proof.program_sha256,
            verify_sha256: proof.verify_sha256,
            attestation_scope: ATTESTATION_SCOPE.to_owned(),
        }
    }

    fn validate(&self, device_count: usize) -> io::Result<()> {
        if self.attestation_scope != ATTESTATION_SCOPE
            || self.devices_cleared as usize != device_count
            || self.dirty_bytes != 0
            || self.clients != 0
            || self.host_mappings != 0
            || self.examined_bytes == 0
        {
            return Err(error("invalid clearance receipt metadata"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Receipt {
    intent: Intent,
    proof: ReceiptProof,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct LegacyReceipt {
    intent: LegacyIntent,
    proof: ReceiptProof,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ActiveIntent {
    Anchored(Intent),
    Legacy(LegacyIntent),
}

struct ScrubContext<'a> {
    node: &'a str,
    machine: &'a str,
    policy: &'a Policy,
    run: Run,
    uid: u32,
    generation: u128,
}

fn validate_owner_fields(
    dir: &Path,
    run: Run,
    uid: u32,
    generation: u128,
    boot_id: &str,
    group: &Path,
    expected_witness: &ActiveIntent,
) -> io::Result<()> {
    let name = group.file_name().and_then(|s| s.to_str());
    let plain = format!("job_{}", run.job);
    let full = format!("{plain}.{}", run.attempt);
    if !group.starts_with(crate::cgroup::MOUNT)
        || name.is_none_or(|n| n != plain && n != full)
        || matches!(uid, 0 | u32::MAX)
        || generation == 0
        || boot_id.trim().len() != 36
    {
        return Err(error("ambiguous cleanup owner or cgroup"));
    }
    let job = dir.join(spool::run_name(run));
    // The controller may already have acknowledged a failed report.
    // In that case its transient run directory has been collected,
    // but the durable host binding and global obligation must remain.
    if job.try_exists()? {
        let owner = crate::proto::Facts::read(&fs::read_to_string(job.join(spool::RECORD))?)
            .map(|f| f.owner);
        let watching =
            crate::proto::Watching::read(&fs::read_to_string(job.join(spool::SHEPHERD))?);
        let anchored = expected_witness.is_anchored();
        if owner != Some(uid)
            || watching.group.as_deref() != Some(group)
            || !job.join(MARKER).try_exists()?
            || load_intent(&job, WITNESS, Some(anchored))?.as_ref() != Some(expected_witness)
        {
            return Err(error("owner, generation or supervised cgroup changed"));
        }
    }
    Ok(())
}

fn check_empty(boot_id: &str, group: &Path, recovery: bool) -> io::Result<()> {
    #[cfg(test)]
    if test_uid::skip_cgroup_check() {
        return Ok(());
    }
    if boot_id != boot()? {
        return if recovery {
            Ok(())
        } else {
            Err(error("boot identity changed"))
        };
    }
    if recovery && !group.try_exists()? {
        return Ok(());
    }
    let events = fs::read_to_string(group.join("cgroup.events"))?;
    if !events.lines().any(|l| l == "populated 0") {
        return Err(error("previous owner still has live processes"));
    }
    Ok(())
}

impl ActiveIntent {
    fn is_anchored(&self) -> bool {
        matches!(self, Self::Anchored(_))
    }

    fn run(&self) -> Run {
        match self {
            Self::Anchored(i) => i.run,
            Self::Legacy(i) => i.run,
        }
    }

    fn phase(&self) -> Phase {
        match self {
            Self::Anchored(i) => i.phase,
            Self::Legacy(i) => i.phase,
        }
    }

    fn set_phase(&mut self, phase: Phase) {
        match self {
            Self::Anchored(i) => i.phase = phase,
            Self::Legacy(i) => i.phase = phase,
        }
    }

    fn node(&self) -> &str {
        match self {
            Self::Anchored(i) => &i.binding.node,
            Self::Legacy(i) => &i.binding.node,
        }
    }

    fn devices(&self) -> &[Device] {
        match self {
            Self::Anchored(i) => &i.binding.devices,
            Self::Legacy(i) => &i.binding.devices,
        }
    }

    fn devices_mut(&mut self) -> &mut [Device] {
        match self {
            Self::Anchored(i) => &mut i.binding.devices,
            Self::Legacy(i) => &mut i.binding.devices,
        }
    }

    fn context(&self) -> ScrubContext<'_> {
        match self {
            Self::Anchored(i) => ScrubContext {
                node: &i.binding.node,
                machine: &i.binding.machine,
                policy: &i.binding.policy,
                run: i.run,
                uid: i.uid,
                generation: i.generation,
            },
            Self::Legacy(i) => ScrubContext {
                node: &i.binding.node,
                machine: &i.binding.machine,
                policy: &i.binding.policy,
                run: i.run,
                uid: i.uid,
                generation: i.generation,
            },
        }
    }

    fn binding_matches(&self, stored: &StoredBinding) -> bool {
        match (self, stored) {
            (Self::Anchored(i), StoredBinding::Anchored(b)) => i.binding == *b,
            (Self::Legacy(i), StoredBinding::Legacy(b)) => i.binding == *b,
            _ => false,
        }
    }

    fn validate_binding(&self, name: &str) -> io::Result<()> {
        match self {
            Self::Anchored(i) => {
                if i.epoch != i.binding.epoch {
                    return Err(error("enrolled spool identity changed"));
                }
                i.binding.validate(name)
            }
            Self::Legacy(i) => i.binding.validate(name),
        }
    }

    fn validate_owner(&self, dir: &Path) -> io::Result<()> {
        let mut expected = self.clone();
        expected.set_phase(Phase::Preparing);
        match self {
            Self::Anchored(i) => {
                if i.epoch != i.binding.epoch {
                    return Err(error("enrolled spool identity changed"));
                }
                let Some((ep, Some(anchor))) = epoch_state(dir, true)? else {
                    return Err(error("missing GPU enrollment anchor"));
                };
                if ep != i.epoch || anchor != i.epoch {
                    return Err(error("enrolled spool identity changed"));
                }
                validate_owner_fields(
                    dir,
                    i.run,
                    i.uid,
                    i.generation,
                    &i.boot,
                    &i.group,
                    &expected,
                )
            }
            Self::Legacy(i) => validate_owner_fields(
                dir,
                i.run,
                i.uid,
                i.generation,
                &i.boot,
                &i.group,
                &expected,
            ),
        }
    }

    fn empty(&self, recovery: bool) -> io::Result<()> {
        match self {
            Self::Anchored(i) => check_empty(&i.boot, &i.group, recovery),
            Self::Legacy(i) => check_empty(&i.boot, &i.group, recovery),
        }
    }

    fn persist_to(&self, dir: &Path, name: &str) -> io::Result<()> {
        match self {
            Self::Anchored(i) => persist(dir, name, i),
            Self::Legacy(i) => persist(dir, name, i),
        }
    }

    fn persist_receipt(&self, dir: &Path, proof: ReceiptProof) -> io::Result<()> {
        proof.validate(self.devices().len())?;
        match self {
            Self::Anchored(i) => persist(
                dir,
                RECEIPT,
                &Receipt {
                    intent: i.clone(),
                    proof,
                },
            ),
            Self::Legacy(i) => persist(
                dir,
                RECEIPT,
                &LegacyReceipt {
                    intent: i.clone(),
                    proof,
                },
            ),
        }
    }

    fn receipt_matches(&self, dir: &Path) -> io::Result<bool> {
        let Some(payload) = read_record_payload(dir, RECEIPT)? else {
            return Ok(false);
        };
        match self {
            Self::Anchored(expected) => {
                let receipt: Receipt = decode_exact(&payload)?;
                receipt.proof.validate(expected.binding.devices.len())?;
                Ok(receipt.intent == *expected)
            }
            Self::Legacy(expected) => {
                if let Ok((receipt, rest)) = postcard::take_from_bytes::<LegacyReceipt>(&payload)
                    && rest.is_empty()
                {
                    receipt.proof.validate(expected.binding.devices.len())?;
                    return Ok(receipt.intent == *expected);
                }
                let bare: LegacyIntent = decode_exact(&payload)?;
                Ok(bare == *expected)
            }
        }
    }
}

fn load_intent(
    dir: &Path,
    name: &str,
    expect_anchored: Option<bool>,
) -> io::Result<Option<ActiveIntent>> {
    let Some(payload) = read_record_payload(dir, name)? else {
        return Ok(None);
    };
    if expect_anchored != Some(false)
        && let Ok((intent, rest)) = postcard::take_from_bytes::<Intent>(&payload)
        && rest.is_empty()
    {
        if intent.epoch != intent.binding.epoch {
            return Err(error("enrolled spool identity changed"));
        }
        return Ok(Some(ActiveIntent::Anchored(intent)));
    }
    if expect_anchored != Some(true)
        && let Ok((intent, rest)) = postcard::take_from_bytes::<LegacyIntent>(&payload)
        && rest.is_empty()
    {
        return Ok(Some(ActiveIntent::Legacy(intent)));
    }
    Err(error("damaged cleanup record"))
}

/// A missing binding is consistent only with a first enrollment when the
/// `epoch` inode carries no enrollment xattr and neither `INTENT` nor `RECEIPT`
/// exists. Deleting all three scrub files while leaving `epoch` intact fails
/// closed.
fn binding(dir: &Path) -> io::Result<Option<StoredBinding>> {
    let raw = read_record_payload(dir, BINDING)?;
    let ep_state = epoch_state(dir, raw.is_some())?;
    let Some(payload) = raw else {
        if ep_state.is_some_and(|(_, anchor)| anchor.is_some())
            || path_exists_or_link(&dir.join(INTENT))
            || path_exists_or_link(&dir.join(RECEIPT))
        {
            return Err(error("missing GPU enrollment record"));
        }
        return Ok(None);
    };
    let Some((ep, anchor)) = ep_state else {
        return Err(error("missing enrolled spool identity"));
    };
    if let Ok((bound, rest)) = postcard::take_from_bytes::<Binding>(&payload)
        && rest.is_empty()
    {
        if anchor != Some(ep) {
            return Err(error("missing GPU enrollment anchor"));
        }
        if bound.epoch != ep {
            return Err(error("enrolled spool identity changed"));
        }
        return Ok(Some(StoredBinding::Anchored(bound)));
    }
    if anchor.is_none() {
        let legacy: LegacyBinding = decode_exact(&payload)?;
        return Ok(Some(StoredBinding::Legacy(legacy)));
    }
    Err(error("damaged cleanup record"))
}

/// Enrollment persists across controller changes. An ordinary alias or
/// the removal of a policy must never open a still-enrolled device.
pub(crate) fn enrolled(dir: &Path, node: &str) -> io::Result<bool> {
    let Some(bound) = binding(dir)? else {
        return Ok(false);
    };
    bound.validate(node)?;
    Ok(true)
}

pub(crate) fn pending(dir: &Path) -> io::Result<Option<Run>> {
    let bound = binding(dir)?;
    let expect_anchored = bound
        .as_ref()
        .map(|b| matches!(b, StoredBinding::Anchored(_)));
    let Some(intent) = load_intent(dir, INTENT, expect_anchored)? else {
        return Ok(None);
    };
    intent.validate_owner(dir)?;
    Ok(Some(intent.run()))
}

/// Guard the node itself as well as the selected partition. A controller
/// may be replaced while an earlier supervisor still owns a transaction.
pub(crate) fn selected(
    dir: &Path,
    node: &str,
    partition: &str,
    params: &NodeParams,
    enrolled: bool,
) -> io::Result<bool> {
    if params.gpu_scrub.is_empty() && !enrolled {
        return Ok(false);
    }
    let host = hostname()?;
    let Some(policy) = params.gpu_scrub.get(node) else {
        if enrolled
            || params
                .gpu_scrub
                .values()
                .any(|p| p.partition == partition || p.host.eq_ignore_ascii_case(&host))
        {
            return Err(error("unprotected alias for a guarded GPU node"));
        }
        return Ok(false);
    };
    guard(dir)?;
    if !policy.valid()
        || policy.partition != partition
        || policy.host != host
        || !params.constrain_devices
    {
        return Err(error("host, device isolation or partition mismatch"));
    }
    if let Some(bound) = binding(dir)? {
        bound.validate(node)?;
        if bound.policy() != policy {
            return Err(error("enrolled GPU policy changed"));
        }
    } else if enrolled {
        return Err(error("missing GPU enrollment record"));
    }
    if pending(dir)?.is_some() {
        return Err(error("an earlier clearance is incomplete"));
    }
    Ok(true)
}

pub(crate) struct Claim {
    dir: PathBuf,
    intent: ActiveIntent,
    _lock: LockLease,
}

impl Claim {
    pub(crate) fn acquire(
        job: &Path,
        order: &Order,
        group: Option<&Path>,
    ) -> io::Result<Option<Self>> {
        let rank = order.launch.rank as usize;
        let info = &order.launch.info;
        let peer = &info.peers[rank];
        let Some(policy) = order.params.gpu_scrub.get(&peer.name) else {
            return Ok(None);
        };
        let dir = job.parent().ok_or_else(|| error("missing cleanup spool"))?;
        let lease = LockLease(lock(dir, LOCK)?);
        let enrolled = binding(dir)?;
        let group = group.ok_or_else(|| error("device fencing requires a job cgroup"))?;
        if !selected(
            dir,
            &peer.name,
            &info.partition,
            &order.params,
            enrolled.is_some(),
        )? || !job.join(MARKER).try_exists()?
            || !order.slices.is_empty()
            || info.alloc.guest
            || info.spec.tenant.is_some()
            || info.spec.res.gpu_consent().is_some()
            || matches!(info.spec.cred.uid, 0 | u32::MAX)
            || order
                .params
                .hardware
                .iter()
                .any(|p| p.partition == info.partition)
        {
            return Err(error("unsupported isolated, privileged or shared context"));
        }
        let Some((current_epoch, _)) = epoch_state(dir, true)? else {
            return Err(error("missing enrolled spool identity"));
        };
        let devices = site::inventory(policy, order)?;
        let candidate_binding = Binding {
            policy: policy.clone(),
            node: peer.name.clone(),
            machine: machine()?,
            devices,
            epoch: current_epoch,
        };
        let is_legacy = matches!(enrolled, Some(StoredBinding::Legacy(_)));
        let mut intent = if is_legacy {
            ActiveIntent::Legacy(LegacyIntent {
                binding: candidate_binding.as_legacy(),
                run: info.run,
                uid: info.spec.cred.uid,
                generation: nonce()?,
                boot: boot()?,
                group: group.to_owned(),
                phase: Phase::Preparing,
            })
        } else {
            ActiveIntent::Anchored(Intent {
                binding: candidate_binding,
                run: info.run,
                uid: info.spec.cred.uid,
                generation: nonce()?,
                boot: boot()?,
                group: group.to_owned(),
                phase: Phase::Preparing,
                epoch: current_epoch,
            })
        };
        intent.empty(false)?;
        {
            let (node, machine_id, pol, run, uid, generation) = {
                let ctx = intent.context();
                (
                    ctx.node.to_owned(),
                    ctx.machine.to_owned(),
                    ctx.policy.clone(),
                    ctx.run,
                    ctx.uid,
                    ctx.generation,
                )
            };
            let ctx = ScrubContext {
                node: &node,
                machine: &machine_id,
                policy: &pol,
                run,
                uid,
                generation,
            };
            site::identify(dir, &ctx, intent.devices_mut())?;
        }
        intent.validate_binding(&peer.name)?;
        if binding(dir)? != enrolled {
            return Err(error("GPU enrollment changed during inspection"));
        }
        match (&enrolled, &intent) {
            (Some(bound), ActiveIntent::Anchored(current)) if !bound.matches(&current.binding) => {
                return Err(error("physical GPU inventory changed"));
            }
            (Some(StoredBinding::Legacy(bound)), ActiveIntent::Legacy(current))
                if *bound != current.binding =>
            {
                return Err(error("physical GPU inventory changed"));
            }
            (Some(_), _) => {}
            (None, ActiveIntent::Anchored(current)) => {
                anchor_epoch(dir, current_epoch)?;
                persist(dir, BINDING, &current.binding)?;
            }
            (None, ActiveIntent::Legacy(_)) => {
                return Err(error("unexpected legacy enrollment state"));
            }
        }
        intent.persist_to(job, WITNESS)?;
        intent.persist_to(dir, INTENT)?;
        let mut claim = Self {
            dir: dir.to_owned(),
            intent,
            _lock: lease,
        };
        #[cfg(test)]
        fault::check(fault::Point::BeforeEnterClear, "enter")?;
        let _ = claim.clear("enter")?;
        #[cfg(test)]
        fault::check(fault::Point::BeforeLiveTransition, "live")?;
        claim.transition(Phase::Live)?;
        Ok(Some(claim))
    }

    fn check(&self) -> io::Result<()> {
        self.intent.validate_owner(&self.dir)?;
        let anchored = self.intent.is_anchored();
        if load_intent(&self.dir, INTENT, Some(anchored))?.as_ref() != Some(&self.intent) {
            return Err(error("owner or durable enrollment changed"));
        }
        let Some(bound) = binding(&self.dir)? else {
            return Err(error("owner or durable enrollment changed"));
        };
        if !self.intent.binding_matches(&bound) {
            return Err(error("owner or durable enrollment changed"));
        }
        self.intent.validate_binding(self.intent.node())
    }

    fn transition(&mut self, phase: Phase) -> io::Result<()> {
        self.check()?;
        self.intent.set_phase(phase);
        self.intent.persist_to(&self.dir, INTENT)
    }

    fn clear(&self, phase: &str) -> io::Result<ReceiptProof> {
        self.check()?;
        let ctx = self.intent.context();
        let mut total = site::ClearProof::default();
        for device in self.intent.devices() {
            let proof = site::clear(&self.dir, &ctx, device, phase)?;
            total.absorb(proof);
            #[cfg(test)]
            fault::check(
                fault::Point::AfterDeviceClear,
                &format!("{phase}:{}", device.file),
            )?;
        }
        self.check()?;
        Ok(ReceiptProof::from_clear(total))
    }

    fn finish(mut self, recovery: bool) -> io::Result<()> {
        self.check()?;
        self.intent.empty(recovery)?;
        #[cfg(test)]
        fault::check(fault::Point::BeforeCleaningTransition, "cleaning")?;
        self.transition(Phase::Cleaning)?;
        let proof = self.clear(if recovery { "recover" } else { "leave" })?;
        self.intent.empty(recovery)?;
        #[cfg(test)]
        fault::check(fault::Point::BeforeReceiptPersist, RECEIPT)?;
        self.intent.persist_receipt(&self.dir, proof)?;
        #[cfg(test)]
        fault::check(fault::Point::BeforeIntentRemove, INTENT)?;
        fs::remove_file(self.dir.join(INTENT))?;
        #[cfg(test)]
        fault::check(fault::Point::BeforeFinalDirSync, "dir")?;
        spool::sync_dir(&self.dir)?;
        SUCCESSES.fetch_add(1, Ordering::Relaxed);
        if recovery {
            RECOVERIES.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }

    pub(crate) fn release(self) -> io::Result<()> {
        self.finish(false)
    }
}

pub(crate) fn recover(dir: &Path, node: &str, run: Run) -> io::Result<()> {
    let lease = LockLease(lock(dir, LOCK)?);
    let bound = binding(dir)?;
    let expect_anchored = bound
        .as_ref()
        .map(|b| matches!(b, StoredBinding::Anchored(_)));
    let intent =
        load_intent(dir, INTENT, expect_anchored)?.ok_or_else(|| error("lost pending cleanup"))?;
    intent.validate_binding(node)?;
    if intent.run() != run {
        return Err(error("ambiguous cleanup owner or cgroup"));
    }
    Claim {
        dir: dir.to_owned(),
        intent,
        _lock: lease,
    }
    .finish(true)
}

pub(crate) fn confirmed(dir: &Path, job: &Path, run: Run, success: bool) -> io::Result<()> {
    if pending(dir)?.is_some() {
        return Err(error("unresolved clearance obligation"));
    }
    let bound = binding(dir)?;
    let expect_anchored = bound
        .as_ref()
        .map(|b| matches!(b, StoredBinding::Anchored(_)));
    let Some(mut owner) = load_intent(job, WITNESS, expect_anchored)? else {
        return if success {
            Err(error("missing owner record"))
        } else {
            Ok(())
        };
    };
    if owner.phase() != Phase::Preparing {
        return Err(error("invalid owner record"));
    }
    owner.set_phase(Phase::Cleaning);
    if owner.run() != run || !owner.receipt_matches(dir)? {
        return Err(error("missing clearance receipt for the supervised owner"));
    }
    Ok(())
}

#[cfg(test)]
pub(super) mod test_uid {
    use std::cell::Cell;

    thread_local! {
        static UID: Cell<Option<u32>> = const { Cell::new(None) };
        static SKIP_CGROUP: Cell<bool> = const { Cell::new(false) };
    }

    pub(super) struct Guard;

    impl Drop for Guard {
        fn drop(&mut self) {
            UID.with(|slot| slot.set(None));
            SKIP_CGROUP.with(|slot| slot.set(false));
        }
    }

    pub(super) fn set(uid: u32) -> Guard {
        UID.with(|slot| slot.set(Some(uid)));
        SKIP_CGROUP.with(|slot| slot.set(true));
        Guard
    }

    pub(super) fn current() -> Option<u32> {
        UID.with(Cell::get)
    }

    pub(super) fn skip_cgroup_check() -> bool {
        SKIP_CGROUP.with(Cell::get)
    }
}

#[cfg(test)]
pub(super) mod fault {
    use std::cell::RefCell;
    use std::io;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum Point {
        AnchorBeforeSet,
        AnchorAfterSet,
        PersistBeforeWrite,
        PersistBeforeDirSync,
        BeforeEnterClear,
        AfterDeviceClear,
        BeforeLiveTransition,
        BeforeCleaningTransition,
        BeforeReceiptPersist,
        BeforeIntentRemove,
        BeforeFinalDirSync,
        BeforeExec,
    }

    type Hook = Box<dyn FnMut(Point, &str) -> io::Result<()>>;

    thread_local! {
        static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    pub(super) struct Guard;

    impl Drop for Guard {
        fn drop(&mut self) {
            HOOK.with(|slot| *slot.borrow_mut() = None);
        }
    }

    pub(super) fn install(hook: impl FnMut(Point, &str) -> io::Result<()> + 'static) -> Guard {
        HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
        Guard
    }

    pub(super) fn check(point: Point, detail: &str) -> io::Result<()> {
        HOOK.with(|slot| {
            if let Some(hook) = slot.borrow_mut().as_mut() {
                hook(point, detail)
            } else {
                Ok(())
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use purr_core::cluster::{DeviceConfig, SelectBy, Sharing};
    use purr_core::ids::{GresIdx, JobId, NodeIdx};
    use purr_core::job::{Alloc, DeviceAlloc, NodeAlloc};
    use purr_core::msg::Peer;
    use purr_core::msg::{Launch, RunInfo};
    use purr_core::spec::{Cred, JobSpec};
    use purr_core::time::{Span, Time};
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Arc;

    fn xattr_supported(dir: &Path) -> bool {
        let probe = File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(dir.join(EPOCH))
            .unwrap();
        match rustix::fs::fsetxattr(
            &probe,
            "user.purr.probe",
            b"1",
            rustix::fs::XattrFlags::CREATE,
        ) {
            Ok(()) => {
                rustix::fs::fremovexattr(&probe, "user.purr.probe").unwrap();
                true
            }
            Err(rustix::io::Errno::OPNOTSUPP) => {
                println!("skipped: filesystem does not support user xattrs");
                false
            }
            Err(e) => panic!("xattr probe failed: {e}"),
        }
    }

    struct Harness {
        root: tempfile::TempDir,
        spool: PathBuf,
        job: PathBuf,
        group: PathBuf,
        order: Order,
        epoch: [u8; 16],
        prog_sha: [u8; 32],
        verify_sha: [u8; 32],
        _uid_guard: test_uid::Guard,
    }

    fn setup(cards: usize) -> Option<Harness> {
        let uid = rustix::process::geteuid().as_raw();
        let uid_guard = test_uid::set(uid);
        let root = tempfile::tempdir_in("/tmp").unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let spool = root.path().join("spool");
        spool::make_dir(&spool, 0o700).unwrap();
        let ep = spool::epoch(&spool).unwrap();
        if !xattr_supported(&spool) {
            return None;
        }
        let prog = root.path().join("erase");
        let verify = root.path().join("verify");
        let prog_body = b"#!/bin/sh\nexit 0\n";
        let verify_body = b"#!/bin/sh\necho verify\n";
        fs::write(&prog, prog_body).unwrap();
        fs::write(&verify, verify_body).unwrap();
        fs::set_permissions(&prog, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&verify, fs::Permissions::from_mode(0o700)).unwrap();
        let run = Run {
            job: JobId(77),
            attempt: 0,
        };
        let job = spool.join(spool::run_name(run));
        spool::make_dir(&job, 0o700).unwrap();
        spool::write(&job.join(MARKER), b"1").unwrap();
        let group = PathBuf::from(crate::cgroup::MOUNT).join(format!("job_{}", run.job));
        let facts = crate::proto::Facts {
            owner: 1001,
            ..crate::proto::Facts::default()
        };
        spool::write(&job.join(spool::RECORD), facts.write().as_bytes()).unwrap();
        let watching = crate::proto::Watching {
            group: Some(group.clone()),
            ..crate::proto::Watching::default()
        };
        spool::write(&job.join(spool::SHEPHERD), watching.write().as_bytes()).unwrap();

        let files: Vec<String> = (0..cards).map(|i| format!("/dev/nvidia{i}")).collect();
        let devices: Vec<DeviceConfig> = files
            .iter()
            .map(|f| DeviceConfig {
                kind: "gpu".into(),
                model: None,
                file: Some(f.clone()),
                units: 1,
                shared_as: None,
            })
            .collect();
        let held: Vec<DeviceAlloc> = (0..cards)
            .map(|i| DeviceAlloc {
                kind: GresIdx(0),
                device: i as u16,
                units: 1,
            })
            .collect();
        let policy = Policy {
            partition: "clean".into(),
            host: hostname().unwrap(),
            files,
            program: prog.to_str().unwrap().into(),
            verify: verify.to_str().unwrap().into(),
            seconds: 5,
        };
        let mut params = NodeParams {
            constrain_devices: true,
            ..NodeParams::default()
        };
        params.gpu_scrub.insert("n1".into(), policy);
        let spec = JobSpec {
            cred: Cred {
                uid: 1001,
                gid: 1001,
                groups: vec![1001],
            },
            ..JobSpec::default()
        };
        let alloc = Alloc {
            nodes: vec![NodeAlloc {
                devices: held,
                ..NodeAlloc::default()
            }],
            ..Alloc::default()
        };
        let info = Arc::new(RunInfo {
            run,
            cluster: "test".into(),
            partition: "clean".into(),
            array: None,
            spec: Arc::new(spec),
            alloc: Arc::new(alloc),
            peers: vec![Peer {
                node: NodeIdx(0),
                name: "n1".into(),
                addr: "127.0.0.1".into(),
                port: 0,
                devices,
                network: (String::new(), String::new()),
            }],
            gres_names: vec!["gpu".into()],
            select: SelectBy::Core,
            started: Time(0),
            limit: Span::from_secs(60),
            mem: None,
            sharing: Sharing::default(),
            resume_from: None,
        });
        let order = Order {
            launch: Launch {
                rank: 0,
                info,
                script: None,
                env: Vec::new(),
            },
            run_dir: root.path().join("run"),
            params,
            cgroups: None,
            topology: crate::hardware::Topology::default(),
            gpus: Vec::new(),
            slices: Vec::new(),
        };
        Some(Harness {
            root,
            spool,
            job,
            group,
            order,
            epoch: ep,
            prog_sha: Sha256::digest(prog_body).into(),
            verify_sha: Sha256::digest(verify_body).into(),
            _uid_guard: uid_guard,
        })
    }

    fn stub_site(
        fail_action: Option<(&'static str, &'static str, &'static str)>,
    ) -> site::test_hooks::Guard {
        site::test_hooks::install(
            |path| {
                let minor: u32 = path
                    .strip_prefix("/dev/nvidia")
                    .ok_or_else(|| error("unexpected device"))?
                    .parse()
                    .map_err(|_| error("bad minor"))?;
                Ok((195, minor))
            },
            move |action, phase, d, args| {
                if let Some((fa, fp, ff)) = fail_action
                    && action == fa
                    && phase == fp
                    && (ff.is_empty() || d.file == ff)
                {
                    return Err(error("injected exec failure"));
                }
                let header = args.join(" ");
                let suffix = match action {
                    "identify" => {
                        let id = d.file.rsplit('/').next().unwrap_or("g");
                        format!(" GPU-{id} 4096 whole 0 0\n")
                    }
                    "erase" => "\n".to_owned(),
                    "verify" => " 4096 0 0 0\n".to_owned(),
                    _ => return Err(error("unexpected action")),
                };
                Ok(format!("{header}{suffix}"))
            },
        )
    }

    #[test]
    fn happy_path_records_rich_receipt_and_metrics() {
        let Some(h) = setup(2) else {
            return;
        };
        let _site = stub_site(None);
        let before = metrics();
        let claim = Claim::acquire(&h.job, &h.order, Some(&h.group))
            .unwrap()
            .unwrap();
        assert_eq!(pending(&h.spool).unwrap(), Some(h.order.launch.info.run));
        claim.release().unwrap();
        assert_eq!(pending(&h.spool).unwrap(), None);
        confirmed(&h.spool, &h.job, h.order.launch.info.run, true).unwrap();
        let after = metrics();
        assert!(after.successes > before.successes);

        let payload = read_record_payload(&h.spool, RECEIPT).unwrap().unwrap();
        let receipt: Receipt = decode_exact(&payload).unwrap();
        assert_eq!(receipt.intent.epoch, h.epoch);
        assert_eq!(receipt.intent.binding.epoch, h.epoch);
        assert_eq!(receipt.proof.devices_cleared, 2);
        assert_eq!(receipt.proof.examined_bytes, 8192);
        assert_eq!(receipt.proof.dirty_bytes, 0);
        assert_eq!(receipt.proof.clients, 0);
        assert_eq!(receipt.proof.host_mappings, 0);
        assert_eq!(receipt.proof.program_sha256, h.prog_sha);
        assert_eq!(receipt.proof.verify_sha256, h.verify_sha);
        assert_eq!(receipt.proof.attestation_scope, "site_program_verified");
    }

    #[test]
    fn deleted_all_three_files_with_epoch_intact_fails_closed() {
        let Some(h) = setup(1) else {
            return;
        };
        anchor_epoch(&h.spool, h.epoch).unwrap();
        assert!(!h.spool.join(BINDING).exists());
        assert!(!h.spool.join(INTENT).exists());
        assert!(!h.spool.join(RECEIPT).exists());
        let err = enrolled(&h.spool, "n1").unwrap_err();
        assert!(
            err.to_string().contains("missing GPU enrollment record"),
            "{err}"
        );
        assert!(pending(&h.spool).is_err());
        assert!(selected(&h.spool, "n1", "clean", &h.order.params, false).is_err());
    }

    #[test]
    fn symlink_and_fifo_records_are_rejected() {
        let Some(h) = setup(1) else {
            return;
        };
        let target = h.root.path().join("outside");
        fs::write(&target, b"x").unwrap();
        for name in [BINDING, INTENT, RECEIPT, EPOCH] {
            let path = h.spool.join(name);
            let backup = h.root.path().join(format!("{name}.bak"));
            if path.exists() {
                fs::rename(&path, &backup).unwrap();
            }
            std::os::unix::fs::symlink(&target, &path).unwrap();
            assert!(enrolled(&h.spool, "n1").is_err(), "symlink {name}");
            fs::remove_file(&path).unwrap();
            rustix::fs::mknodat(
                rustix::fs::CWD,
                &path,
                rustix::fs::FileType::Fifo,
                rustix::fs::Mode::from_raw_mode(0o600),
                0,
            )
            .unwrap();
            assert!(enrolled(&h.spool, "n1").is_err(), "fifo {name}");
            fs::remove_file(&path).unwrap();
            if backup.exists() {
                fs::rename(&backup, &path).unwrap();
            }
        }
    }

    #[test]
    fn fault_injection_covers_all_interruption_points() {
        // 1. binding -> intent
        if let Some(h) = setup(1) {
            let _site = stub_site(None);
            let _fault = fault::install(|pt, name| {
                if pt == fault::Point::PersistBeforeWrite && name == INTENT {
                    return Err(error("crash between binding and intent"));
                }
                Ok(())
            });
            assert!(Claim::acquire(&h.job, &h.order, Some(&h.group)).is_err());
            assert!(h.spool.join(BINDING).exists());
            assert!(!h.spool.join(INTENT).exists());
            assert!(enrolled(&h.spool, "n1").unwrap());
            assert!(confirmed(&h.spool, &h.job, h.order.launch.info.run, true).is_err());
        }
        // 2. intent -> enter
        if let Some(h) = setup(1) {
            let _site = stub_site(None);
            let _fault = fault::install(|pt, _| {
                if pt == fault::Point::BeforeEnterClear {
                    return Err(error("crash between intent and enter"));
                }
                Ok(())
            });
            assert!(Claim::acquire(&h.job, &h.order, Some(&h.group)).is_err());
            assert!(h.spool.join(INTENT).exists());
            assert_eq!(pending(&h.spool).unwrap(), Some(h.order.launch.info.run));
        }
        // 3. verify -> live
        if let Some(h) = setup(1) {
            let _site = stub_site(None);
            let _fault = fault::install(|pt, _| {
                if pt == fault::Point::BeforeLiveTransition {
                    return Err(error("crash between verify and live"));
                }
                Ok(())
            });
            assert!(Claim::acquire(&h.job, &h.order, Some(&h.group)).is_err());
            let intent = load_intent(&h.spool, INTENT, Some(true)).unwrap().unwrap();
            assert_eq!(intent.phase(), Phase::Preparing);
        }
        // 4. cleaning -> leave multi-card partial erase (card 0 cleared, card 1 fails)
        if let Some(h) = setup(2) {
            let _site = stub_site(Some(("erase", "recover", "/dev/nvidia1")));
            let claim = Claim::acquire(&h.job, &h.order, Some(&h.group))
                .unwrap()
                .unwrap();
            drop(claim);
            let before = metrics();
            assert!(recover(&h.spool, "n1", h.order.launch.info.run).is_err());
            let saved = load_intent(&h.spool, INTENT, Some(true)).unwrap().unwrap();
            assert_eq!(saved.phase(), Phase::Cleaning);
            assert!(!h.spool.join(RECEIPT).exists());
            let _site = stub_site(None);
            recover(&h.spool, "n1", h.order.launch.info.run).unwrap();
            assert!(!h.spool.join(INTENT).exists());
            assert!(metrics().recoveries > before.recoveries);
        }
        // 5. clear -> receipt
        if let Some(h) = setup(1) {
            let _site = stub_site(None);
            let claim = Claim::acquire(&h.job, &h.order, Some(&h.group))
                .unwrap()
                .unwrap();
            drop(claim);
            let _fault = fault::install(|pt, _| {
                if pt == fault::Point::BeforeReceiptPersist {
                    return Err(error("crash between clear and receipt"));
                }
                Ok(())
            });
            assert!(recover(&h.spool, "n1", h.order.launch.info.run).is_err());
            assert!(h.spool.join(INTENT).exists());
            assert!(!h.spool.join(RECEIPT).exists());
        }
        // 6. receipt -> remove intent (recovery replays and completes cleanly)
        if let Some(h) = setup(1) {
            let _site = stub_site(None);
            let claim = Claim::acquire(&h.job, &h.order, Some(&h.group))
                .unwrap()
                .unwrap();
            drop(claim);
            {
                let _fault = fault::install(|pt, _| {
                    if pt == fault::Point::BeforeIntentRemove {
                        return Err(error("crash between receipt and remove intent"));
                    }
                    Ok(())
                });
                assert!(recover(&h.spool, "n1", h.order.launch.info.run).is_err());
            }
            assert!(h.spool.join(RECEIPT).exists());
            assert!(h.spool.join(INTENT).exists());
            assert!(confirmed(&h.spool, &h.job, h.order.launch.info.run, true).is_err());
            recover(&h.spool, "n1", h.order.launch.info.run).unwrap();
            assert!(!h.spool.join(INTENT).exists());
            confirmed(&h.spool, &h.job, h.order.launch.info.run, true).unwrap();
        }
    }

    #[test]
    fn dirty_malformed_timeout_and_busy_lock_metrics_increment() {
        let before = metrics();
        // Busy lock
        if let Some(h) = setup(1) {
            let held = lock(&h.spool, LOCK).unwrap();
            assert!(lock(&h.spool, LOCK).is_err());
            drop(held);
        } else {
            return;
        }
        // Timeout
        if let Some(h) = setup(1) {
            let _site = site::test_hooks::install(
                |_| Ok((195, 0)),
                |_, _, _, _| Err(io::Error::other("hardware driver timed out")),
            );
            assert!(Claim::acquire(&h.job, &h.order, Some(&h.group)).is_err());
        }
        // Dirty readback
        if let Some(h) = setup(1) {
            let _site = site::test_hooks::install(
                |_| Ok((195, 0)),
                |action, _, _, args| {
                    let header = args.join(" ");
                    let suffix = match action {
                        "identify" => " GPU-0 4096 whole 0 0\n",
                        "erase" => "\n",
                        "verify" => " 4096 1 0 0\n",
                        _ => "",
                    };
                    Ok(format!("{header}{suffix}"))
                },
            );
            assert!(Claim::acquire(&h.job, &h.order, Some(&h.group)).is_err());
        }
        // Malformed reply
        if let Some(h) = setup(1) {
            let _site = site::test_hooks::install(
                |_| Ok((195, 0)),
                |action, _, _, args| {
                    let header = args.join(" ");
                    let suffix = match action {
                        "identify" => " GPU-0 4096 whole 0 0\n",
                        "erase" => " unexpected-extra\n",
                        _ => "\n",
                    };
                    Ok(format!("{header}{suffix}"))
                },
            );
            assert!(Claim::acquire(&h.job, &h.order, Some(&h.group)).is_err());
        }
        let after = metrics();
        assert!(after.busy_lock_hits > before.busy_lock_hits);
        assert!(after.timeouts > before.timeouts);
        assert!(after.dirty_readbacks > before.dirty_readbacks);
        assert!(after.malformed_replies > before.malformed_replies);
    }

    #[test]
    fn legacy_v1_enrollment_loads_without_xattr_but_rejects_stripped_v2_anchor() {
        let Some(h) = setup(1) else {
            return;
        };
        let _site = stub_site(None);
        let policy = h.order.params.gpu_scrub.get("n1").unwrap().clone();
        let legacy = LegacyBinding {
            node: "n1".into(),
            machine: machine().unwrap(),
            policy,
            devices: vec![Device {
                file: "/dev/nvidia0".into(),
                number: (195, 0),
                uuid: "GPU-nvidia0".into(),
                capacity: 4096,
            }],
        };
        persist(&h.spool, BINDING, &legacy).unwrap();
        assert!(enrolled(&h.spool, "n1").unwrap());
        assert!(matches!(
            binding(&h.spool).unwrap(),
            Some(StoredBinding::Legacy(_))
        ));
        // Now write a v2 binding without anchoring epoch -> must fail closed.
        let v2 = Binding {
            node: legacy.node,
            machine: legacy.machine,
            policy: legacy.policy,
            devices: legacy.devices,
            epoch: h.epoch,
        };
        persist(&h.spool, BINDING, &v2).unwrap();
        let err = binding(&h.spool).unwrap_err();
        assert!(
            err.to_string().contains("missing GPU enrollment anchor"),
            "{err}"
        );
    }

    #[test]
    fn only_the_current_admission_can_certify_non_execution() {
        let dir = tempfile::tempdir().unwrap();
        let run = Run {
            job: JobId(4),
            attempt: 1,
        };
        let path = dir.path().join(FAILED);
        assert!(!never_started(dir.path(), run));
        for bytes in [
            "1",
            "cleanup",
            "admission 4 0",
            "admission 3 1",
            "admission 4 1 extra",
        ] {
            fs::write(&path, bytes).unwrap();
            assert!(!never_started(dir.path(), run));
        }
        fs::write(path, admission_failure(run)).unwrap();
        assert!(never_started(dir.path(), run));
    }
}
