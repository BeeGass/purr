//! Root-only adapter for the tenant policy callback, plus typed fabric provider
//! and credential-revocation contracts. Each reserved UID has a point-to-point
//! veth pair in two private network namespaces. The host namespace never contains
//! an endpoint. The gateway must already exist.
//!
//! To prevent a crash between veth creation and alias assignment from wedging
//! `pu<uid>`, activation creates the gateway peer under a deterministic
//! token-bound temporary name (`pt-<12 hex>`), sets the `purr-<token>` alias on
//! that temporary interface, and only then renames it to `pu<uid>`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::Ipv4Addr;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use purr_core::plugin::Hook;
use purr_core::tenant::{
    CredentialWithdrawal, FabricKind, FabricOp, FabricReply, FabricRequest, PKeyMembership,
    PKeyValue,
};
use purr_net::json::{Value, parse};
use purr_plugin::run::{self, Failure, Launch};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::OFlags;
use rustix::io::Errno;
use sha2::{Digest, Sha256};

const ENTER: &str = "/usr/bin/nsenter";
const IP: &str = "/usr/sbin/ip";
const NFT: &str = "/usr/sbin/nft";
const SS: &str = "/usr/bin/ss";

const COMMAND_TIMEOUT: Duration = Duration::from_secs(4);
const MAX_STDOUT_BYTES: usize = 1024 * 1024;
const MAX_REVOKER_STDOUT_BYTES: usize = 4096;
const MAX_STDERR_BYTES: usize = 64 * 1024;
const MAX_RECORD_BYTES: u64 = 4096;
const DEFAULT_POLICY_TIMEOUT: Duration = Duration::from_secs(5);

/// Controller-provided arguments follow a fixed, trusted site configuration.
pub const HELP: &str = "\
Usage: purr tenant-fabric --runtime DIR --gateway NAME --uids FIRST:COUNT
       --network BASE --tcp PORT[,PORT...] --identity DOMAIN/POLICY OPERATION ...
Called only by the tenant policy wrapper. BASE must be a private IPv4 /16
network address. NAME identifies an existing, trusted network namespace.
See docs/tenant-isolation.md for gateway setup, expiry and recovery.
";

/// Structured error taxonomy returned by fabric providers and revocation hooks.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FabricError {
    /// Executable or dependency failed [`purr_plugin::trust::check`].
    Untrusted(String),
    /// Request arguments or runtime metadata were invalid.
    InvalidRequest(String),
    /// Stored runtime record or in-memory table state was damaged or inconsistent.
    InvalidState(String),
    /// Slot or gateway link is occupied by another or unreconciled generation.
    Busy(String),
    /// Lease expiry window is expired or shorter than the safety allowance.
    Expired(String),
    /// Gateway namespace identity changed while a lease was active.
    GatewayChanged(String),
    /// Existing gateway link alias or kind does not match the lease token.
    OwnershipMismatch(String),
    /// Withdrawal could not verify removal of links or active TCP sessions.
    TeardownIncomplete(String),
    /// Activation began mutating state and then failed; revocation is required.
    PartialActivation(String),
    /// Requested fabric policy or PKey is unknown or unsupported.
    UnsupportedPolicy(String),
    /// Transport, spawn, timeout, or process exit failure invoking the provider.
    Transport(String),
    /// Provider explicitly refused the operation.
    Refused(String),
    /// Provider did not acknowledge the exact operation and generation.
    ProtocolMismatch(String),
    /// Underlying operating-system I/O error.
    Io(String),
}

impl fmt::Display for FabricError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Untrusted(d) => write!(f, "untrusted fabric component: {d}"),
            Self::InvalidRequest(d) => write!(f, "invalid fabric request: {d}"),
            Self::InvalidState(d) => write!(f, "invalid fabric state: {d}"),
            Self::Busy(d) => write!(f, "fabric slot busy: {d}"),
            Self::Expired(d) => write!(f, "fabric lease expired: {d}"),
            Self::GatewayChanged(d) => write!(f, "gateway changed: {d}"),
            Self::OwnershipMismatch(d) => write!(f, "gateway link ownership mismatch: {d}"),
            Self::TeardownIncomplete(d) => write!(f, "fabric teardown incomplete: {d}"),
            Self::PartialActivation(d) => write!(f, "partial fabric activation: {d}"),
            Self::UnsupportedPolicy(d) => write!(f, "unsupported fabric policy: {d}"),
            Self::Transport(d) => write!(f, "fabric transport error: {d}"),
            Self::Refused(d) => write!(f, "fabric policy refused: {d}"),
            Self::ProtocolMismatch(d) => write!(f, "fabric protocol mismatch: {d}"),
            Self::Io(d) => write!(f, "fabric I/O error: {d}"),
        }
    }
}

impl std::error::Error for FabricError {}

impl From<io::Error> for FabricError {
    fn from(err: io::Error) -> Self {
        Self::Io(err.to_string())
    }
}

impl From<FabricError> for io::Error {
    fn from(err: FabricError) -> Self {
        Self::other(err)
    }
}

impl FabricError {
    /// Convert this error into the corresponding wire-level [`FabricReply`] variant.
    #[must_use]
    pub fn to_reply(&self) -> FabricReply {
        match self {
            Self::Busy(d) | Self::GatewayChanged(d) | Self::OwnershipMismatch(d) => {
                FabricReply::Busy { detail: d.clone() }
            }
            Self::PartialActivation(d) => FabricReply::PartialActivation { detail: d.clone() },
            Self::UnsupportedPolicy(d) => FabricReply::UnsupportedPolicy { detail: d.clone() },
            Self::Untrusted(_)
            | Self::InvalidRequest(_)
            | Self::InvalidState(_)
            | Self::Expired(_)
            | Self::TeardownIncomplete(_)
            | Self::Transport(_)
            | Self::Refused(_)
            | Self::ProtocolMismatch(_)
            | Self::Io(_) => FabricReply::TransportError {
                detail: self.to_string(),
            },
        }
    }
}

/// Generation-fenced tenant fabric provider contract.
pub trait FabricProvider: Send + Sync {
    /// Activate fabric isolation for `req`, bound strictly to `req.generation`.
    ///
    /// # Errors
    /// Returns a structured [`FabricError`] if activation is refused, untrusted,
    /// unsupported, timed out, or partially applied.
    fn activate(&self, req: &FabricRequest) -> Result<FabricReply, FabricError>;

    /// Idempotently withdraw `req.generation` without touching any newer generation.
    ///
    /// # Errors
    /// Returns a structured [`FabricError`] if withdrawal cannot be verified.
    fn revoke(&self, req: &FabricRequest) -> Result<FabricReply, FabricError>;
}

/// Status returned when polling an external credential-revocation hook.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RevocationState {
    /// Lease generation remains active and unrevoked.
    Active,
    /// Lease generation has been revoked externally.
    Revoked {
        /// Reason supplied by the external revocation source.
        reason: String,
    },
}

/// Optional out-of-band credential withdrawal hook consulted during lease checks.
pub trait CredentialRevoker: Send + Sync {
    /// Poll whether `generation` for `uri` (assigned to `uid`) was withdrawn externally.
    ///
    /// # Errors
    /// Returns a structured [`FabricError`] if the revocation source cannot be checked.
    fn poll(&self, generation: u128, uri: &str, uid: u32) -> Result<RevocationState, FabricError>;

    /// Notify the external revocation authority that `generation` is ending.
    ///
    /// # Errors
    /// Returns a structured [`FabricError`] if withdrawal notification fails.
    fn withdraw(&self, generation: u128, uri: &str, uid: u32) -> Result<(), FabricError>;
}

/// Subprocess [`CredentialRevoker`] adapter invoking a trusted out-of-band
/// credential withdrawal executable with a cleared environment and strict
/// JSON acknowledgement decoding.
#[derive(Clone)]
pub struct SubprocessCredentialRevoker {
    program: PathBuf,
    timeout: Duration,
    fail_closed: bool,
}

impl fmt::Debug for SubprocessCredentialRevoker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SubprocessCredentialRevoker")
            .field("program", &"<redacted>")
            .field("timeout", &self.timeout)
            .field("fail_closed", &self.fail_closed)
            .finish()
    }
}

impl SubprocessCredentialRevoker {
    /// Construct a revoker from [`CredentialWithdrawal`] configuration.
    #[must_use]
    pub fn from_config(config: &CredentialWithdrawal) -> Self {
        Self {
            program: PathBuf::from(&config.program),
            timeout: Duration::from_secs(u64::from(config.timeout_seconds)),
            fail_closed: config.fail_closed,
        }
    }

    /// Construct a revoker backed by `program`, defaulting to a 5-second timeout and fail-closed.
    #[must_use]
    pub fn new(program: PathBuf) -> Self {
        Self {
            program,
            timeout: DEFAULT_POLICY_TIMEOUT,
            fail_closed: true,
        }
    }

    /// Override the per-invocation timeout (defaults to 5 seconds).
    #[must_use]
    pub const fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Override whether poll transport errors fail closed (defaults to `true`).
    #[must_use]
    pub const fn with_fail_closed(mut self, fail_closed: bool) -> Self {
        self.fail_closed = fail_closed;
        self
    }

    /// Whether poll errors fail closed by revoking the lease.
    #[must_use]
    pub const fn fail_closed(&self) -> bool {
        self.fail_closed
    }

    fn invoke(
        &self,
        op: &str,
        generation: u128,
        uri: &str,
        uid: u32,
    ) -> Result<(String, String), FabricError> {
        purr_plugin::trust::check(&self.program, &[], &[]).map_err(FabricError::Untrusted)?;
        if self.timeout.is_zero() {
            return Err(FabricError::InvalidRequest(
                "revoker timeout must be nonzero".into(),
            ));
        }
        let token = format!("{generation:032x}");
        let message = run_revoker_command(&self.program, op, &token, uri, uid, self.timeout)?;
        Ok((token, message))
    }
}

impl CredentialRevoker for SubprocessCredentialRevoker {
    fn poll(&self, generation: u128, uri: &str, uid: u32) -> Result<RevocationState, FabricError> {
        let (token, message) = self.invoke("poll", generation, uri, uid)?;
        decode_poll_ack(&token, &message)
    }

    fn withdraw(&self, generation: u128, uri: &str, uid: u32) -> Result<(), FabricError> {
        let (token, message) = self.invoke("withdraw", generation, uri, uid)?;
        decode_withdraw_ack(&token, &message)
    }
}

fn run_revoker_command(
    program: &Path,
    op: &str,
    token: &str,
    uri: &str,
    uid: u32,
    timeout: Duration,
) -> Result<String, FabricError> {
    let mut cmd = Command::new(program);
    cmd.arg(op)
        .arg(token)
        .arg(uri)
        .arg(uid.to_string())
        .current_dir("/")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::null());
    let (status, stdout, stderr) =
        run_command_with_timeout(cmd, timeout, MAX_REVOKER_STDOUT_BYTES, MAX_STDERR_BYTES)
            .map_err(|e| FabricError::Transport(format!("revoker invocation failed: {e}")))?;
    if !status.success() {
        return Err(FabricError::Transport(format!(
            "revoker exited with {status}: {}",
            String::from_utf8_lossy(&stderr).trim()
        )));
    }
    parse_revoker_message(&stdout)
}

fn parse_revoker_message(stdout: &[u8]) -> Result<String, FabricError> {
    let value = parse(stdout)
        .map_err(|e| FabricError::ProtocolMismatch(format!("invalid revoker JSON: {e}")))?;
    let Value::Object(members) = value else {
        return Err(FabricError::ProtocolMismatch(
            "revoker response must be a JSON object".into(),
        ));
    };
    let [(key, Value::String(message))] = members.as_slice() else {
        return Err(FabricError::ProtocolMismatch(
            "revoker response must contain only a string message field".into(),
        ));
    };
    if key != "message" {
        return Err(FabricError::ProtocolMismatch(format!(
            "unexpected revoker response field: {key}"
        )));
    }
    Ok(message.clone())
}

fn decode_poll_ack(token: &str, message: &str) -> Result<RevocationState, FabricError> {
    if message == format!("poll active {token}") {
        Ok(RevocationState::Active)
    } else if message == format!("poll revoked {token}") {
        Ok(RevocationState::Revoked {
            reason: "revoked by external revoker".into(),
        })
    } else {
        Err(FabricError::ProtocolMismatch(format!(
            "unexpected acknowledgement for poll {token}: {message:?}"
        )))
    }
}

fn decode_withdraw_ack(token: &str, message: &str) -> Result<(), FabricError> {
    if message == format!("withdraw {token}") {
        Ok(())
    } else {
        Err(FabricError::ProtocolMismatch(format!(
            "unexpected acknowledgement for withdraw {token}: {message:?}"
        )))
    }
}

/// Subprocess [`FabricProvider`] adapter invoking a trusted site policy program.
#[derive(Clone)]
pub struct SubprocessFabricProvider {
    program: PathBuf,
    cgroup: Option<PathBuf>,
    timeout: Duration,
}

impl fmt::Debug for SubprocessFabricProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SubprocessFabricProvider")
            .field("program", &"<redacted>")
            .field("cgroup", &self.cgroup.as_ref().map(|_| "<redacted>"))
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl SubprocessFabricProvider {
    /// Construct a provider backed by `program`, optionally pinning `cgroup` during activation.
    #[must_use]
    pub fn new(program: PathBuf, cgroup: Option<PathBuf>) -> Self {
        Self {
            program,
            cgroup,
            timeout: DEFAULT_POLICY_TIMEOUT,
        }
    }

    /// Override the per-invocation timeout (defaults to 5 seconds).
    #[must_use]
    pub const fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    fn invoke(&self, req: &FabricRequest) -> Result<FabricReply, FabricError> {
        purr_plugin::trust::check(&self.program, &[], &[]).map_err(FabricError::Untrusted)?;
        let action = req.op.as_str();
        let token = req.token();
        let command = vec![
            self.program.display().to_string(),
            action.to_owned(),
            token.clone(),
            req.uri.clone(),
            req.uid.to_string(),
            req.end.to_string(),
            req.fabric.clone().unwrap_or_else(|| "-".into()),
            req.namespace.clone().unwrap_or_else(|| "-".into()),
            req.cert_path.clone(),
        ];
        let mut env = vec![("PATH".into(), "/usr/bin:/bin".into())];
        // Keep the original cgroup directory pinned for the whole activation.
        // Revoke must still work after the cgroup has gone away.
        let group = match (req.op, &self.cgroup) {
            (FabricOp::Activate, Some(path)) => {
                let file = File::open(path).map_err(|e| {
                    FabricError::InvalidRequest(format!("cannot pin tenant cgroup: {e}"))
                })?;
                let ino = file.metadata().map_err(FabricError::from)?.ino();
                env.push(("PURR_TENANT_CGROUP".into(), path.as_os_str().to_owned()));
                env.push(("PURR_TENANT_CGROUP_INO".into(), ino.to_string().into()));
                Some(file)
            }
            (FabricOp::Activate, None) | (FabricOp::Revoke, _) => None,
        };
        let launch = Launch {
            command: &command,
            env: Some(&env),
            dir: Some(Path::new("/")),
            group: true,
        };
        let answer =
            run::once(&launch, "{}", Hook::JobEnd, 4096, self.timeout).map_err(|err| match err {
                Failure::NotRun(why) => FabricError::Transport(format!("spawn failed: {why}")),
                Failure::Ended(how) => FabricError::Transport(format!("exit failed: {how}")),
                Failure::Late(wait) => {
                    FabricError::Transport(format!("timed out after {}s", wait.as_secs_f64()))
                }
                Failure::Rubbish(why) => {
                    FabricError::ProtocolMismatch(format!("unreadable policy response: {why}"))
                }
            });
        drop(group);
        let answer = answer?;
        if let Some(why) = answer.refuse {
            return Err(FabricError::Refused(why));
        }
        let message = answer.message.ok_or_else(|| {
            FabricError::ProtocolMismatch(format!("missing acknowledgement for {action} {token}"))
        })?;
        parse_policy_message(req.op, req.generation, &token, &message)
    }
}

impl FabricProvider for SubprocessFabricProvider {
    fn activate(&self, req: &FabricRequest) -> Result<FabricReply, FabricError> {
        if req.op != FabricOp::Activate {
            return Err(FabricError::InvalidRequest(
                "expected activate request".into(),
            ));
        }
        self.invoke(req)
    }

    fn revoke(&self, req: &FabricRequest) -> Result<FabricReply, FabricError> {
        if req.op != FabricOp::Revoke {
            return Err(FabricError::InvalidRequest(
                "expected revoke request".into(),
            ));
        }
        self.invoke(req)
    }
}

fn parse_policy_message(
    op: FabricOp,
    generation: u128,
    token: &str,
    message: &str,
) -> Result<FabricReply, FabricError> {
    match op {
        FabricOp::Activate if message == format!("activate {token}") => {
            Ok(FabricReply::Applied { generation })
        }
        FabricOp::Revoke if message == format!("revoke {token}") => {
            Ok(FabricReply::Revoked { generation })
        }
        FabricOp::Revoke if message == format!("revoke {token} already-revoked") => {
            Ok(FabricReply::AlreadyRevoked { generation })
        }
        FabricOp::Revoke if message == format!("revoke {token} stale-ignored") => {
            Ok(FabricReply::StaleIgnored {
                generation,
                current: None,
            })
        }
        FabricOp::Activate | FabricOp::Revoke => Err(FabricError::ProtocolMismatch(format!(
            "unexpected acknowledgement for {} {token}: {message:?}",
            op.as_str()
        ))),
    }
}

#[derive(Clone, Debug)]
enum SmSlot {
    Active { generation: u128, pkey: PKeyValue },
    Revoked { generation: u128 },
}

#[derive(Default)]
struct SmTable {
    slots: BTreeMap<u32, SmSlot>,
    partitions: BTreeMap<PKeyValue, BTreeMap<u32, (u128, PKeyMembership)>>,
    revoked_generations: BTreeSet<u128>,
}

/// Pure-software reference/mock InfiniBand PKey Subnet Manager partition table.
/// Models generation-fenced full/limited membership, idempotent revocation, and
/// stale-revoke rejection without modifying any physical RDMA or OpenSM fabric.
pub struct IbPKeySm {
    allowed_pkeys: BTreeSet<PKeyValue>,
    table: Mutex<SmTable>,
}

impl fmt::Debug for IbPKeySm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IbPKeySm")
            .field("allowed_pkeys", &self.allowed_pkeys)
            .finish_non_exhaustive()
    }
}

impl IbPKeySm {
    /// Create a mock subnet manager allowing only the supplied base PKeys.
    #[must_use]
    pub fn new(allowed_pkeys: impl IntoIterator<Item = PKeyValue>) -> Self {
        Self {
            allowed_pkeys: allowed_pkeys.into_iter().collect(),
            table: Mutex::new(SmTable::default()),
        }
    }

    fn resolve_pkey(req: &FabricRequest) -> Result<(PKeyValue, PKeyMembership), FabricError> {
        match &req.kind {
            Some(FabricKind::InfiniBandPKey { pkey, membership }) => {
                if let Some(label) = &req.fabric
                    && (label.starts_with("0x") || label.starts_with("0X"))
                {
                    let parsed = PKeyValue::parse(label)
                        .map_err(|e| FabricError::UnsupportedPolicy(e.to_string()))?;
                    if parsed != *pkey {
                        return Err(FabricError::InvalidRequest(format!(
                            "fabric label {label} disagrees with PKey {pkey}"
                        )));
                    }
                }
                Ok((*pkey, *membership))
            }
            Some(other) => Err(FabricError::UnsupportedPolicy(format!(
                "IB PKey SM cannot handle fabric kind {}",
                other.kind_name()
            ))),
            None => {
                let Some(label) = req.fabric.as_deref() else {
                    return Err(FabricError::UnsupportedPolicy(
                        "missing InfiniBand PKey policy".into(),
                    ));
                };
                let pkey = PKeyValue::parse(label)
                    .map_err(|e| FabricError::UnsupportedPolicy(e.to_string()))?;
                Ok((pkey, PKeyMembership::Full))
            }
        }
    }

    /// Return the active `(generation, membership)` entry for `(pkey, uid)`, if any.
    ///
    /// # Errors
    /// Returns [`FabricError::InvalidState`] if the internal table lock is poisoned.
    pub fn entry(
        &self,
        pkey: PKeyValue,
        uid: u32,
    ) -> Result<Option<(u128, PKeyMembership)>, FabricError> {
        let table = self
            .table
            .lock()
            .map_err(|_| FabricError::InvalidState("IB PKey SM lock poisoned".into()))?;
        Ok(table
            .partitions
            .get(&pkey)
            .and_then(|members| members.get(&uid).copied()))
    }

    /// Return the 16-bit IBTA partition entry (including `0x8000` full-member bit).
    ///
    /// # Errors
    /// Returns [`FabricError::InvalidState`] if the internal table lock is poisoned.
    pub fn raw_member_entry(&self, pkey: PKeyValue, uid: u32) -> Result<Option<u16>, FabricError> {
        Ok(self
            .entry(pkey, uid)?
            .map(|(_, membership)| pkey.with_membership(membership)))
    }

    /// Whether two UIDs are currently active in `pkey` and allowed to communicate
    /// under IBTA membership rules (full-full and full-limited allowed; limited-limited denied).
    ///
    /// # Errors
    /// Returns [`FabricError::InvalidState`] if the internal table lock is poisoned.
    pub fn can_communicate(
        &self,
        pkey: PKeyValue,
        uid_a: u32,
        uid_b: u32,
    ) -> Result<bool, FabricError> {
        let table = self
            .table
            .lock()
            .map_err(|_| FabricError::InvalidState("IB PKey SM lock poisoned".into()))?;
        let Some(members) = table.partitions.get(&pkey) else {
            return Ok(false);
        };
        Ok(match (members.get(&uid_a), members.get(&uid_b)) {
            (Some((_, a)), Some((_, b))) => a.can_communicate_with(*b),
            _ => false,
        })
    }

    /// Return the currently active generation occupying `uid`, if any.
    ///
    /// # Errors
    /// Returns [`FabricError::InvalidState`] if the internal table lock is poisoned.
    pub fn active_generation(&self, uid: u32) -> Result<Option<u128>, FabricError> {
        let table = self
            .table
            .lock()
            .map_err(|_| FabricError::InvalidState("IB PKey SM lock poisoned".into()))?;
        Ok(match table.slots.get(&uid) {
            Some(SmSlot::Active { generation, .. }) => Some(*generation),
            Some(SmSlot::Revoked { .. }) | None => None,
        })
    }
}

impl FabricProvider for IbPKeySm {
    fn activate(&self, req: &FabricRequest) -> Result<FabricReply, FabricError> {
        if req.op != FabricOp::Activate || !req.valid() {
            return Err(FabricError::InvalidRequest(
                "invalid IB PKey activate request".into(),
            ));
        }
        let (pkey, membership) = Self::resolve_pkey(req)?;
        if !self.allowed_pkeys.contains(&pkey) {
            return Err(FabricError::UnsupportedPolicy(format!(
                "PKey {pkey} is not configured in SM allowlist"
            )));
        }
        let mut table = self
            .table
            .lock()
            .map_err(|_| FabricError::InvalidState("IB PKey SM lock poisoned".into()))?;
        if table.revoked_generations.contains(&req.generation) {
            return Err(FabricError::Busy(
                "generation was already revoked and cannot reactivate".into(),
            ));
        }
        if matches!(table.slots.get(&req.uid), Some(SmSlot::Active { .. })) {
            return Err(FabricError::Busy(format!(
                "UID {} already owns an active partition entry",
                req.uid
            )));
        }
        table
            .partitions
            .entry(pkey)
            .or_default()
            .insert(req.uid, (req.generation, membership));
        table.slots.insert(
            req.uid,
            SmSlot::Active {
                generation: req.generation,
                pkey,
            },
        );
        Ok(FabricReply::Applied {
            generation: req.generation,
        })
    }

    fn revoke(&self, req: &FabricRequest) -> Result<FabricReply, FabricError> {
        if req.op != FabricOp::Revoke || req.namespace.is_some() {
            return Err(FabricError::InvalidRequest(
                "invalid IB PKey revoke request".into(),
            ));
        }
        let mut table = self
            .table
            .lock()
            .map_err(|_| FabricError::InvalidState("IB PKey SM lock poisoned".into()))?;
        match table.slots.get(&req.uid).cloned() {
            Some(SmSlot::Active { generation, pkey }) if generation == req.generation => {
                if let Some(members) = table.partitions.get_mut(&pkey) {
                    members.remove(&req.uid);
                    if members.is_empty() {
                        table.partitions.remove(&pkey);
                    }
                }
                table.revoked_generations.insert(generation);
                table.slots.insert(req.uid, SmSlot::Revoked { generation });
                Ok(FabricReply::Revoked { generation })
            }
            Some(SmSlot::Active { generation, .. }) => Ok(FabricReply::StaleIgnored {
                generation: req.generation,
                current: Some(generation),
            }),
            Some(SmSlot::Revoked { generation }) if generation == req.generation => {
                Ok(FabricReply::AlreadyRevoked { generation })
            }
            Some(SmSlot::Revoked { .. }) => {
                if table.revoked_generations.contains(&req.generation) {
                    Ok(FabricReply::AlreadyRevoked {
                        generation: req.generation,
                    })
                } else {
                    Ok(FabricReply::StaleIgnored {
                        generation: req.generation,
                        current: None,
                    })
                }
            }
            None => {
                table.revoked_generations.insert(req.generation);
                table.slots.insert(
                    req.uid,
                    SmSlot::Revoked {
                        generation: req.generation,
                    },
                );
                Ok(FabricReply::Revoked {
                    generation: req.generation,
                })
            }
        }
    }
}

struct Request<'a> {
    runtime: &'a Path,
    gateway: &'a str,
    token: &'a str,
    generation: u128,
    uid: u32,
    expiry: u64,
    namespace: &'a str,
    host: Ipv4Addr,
    job: Ipv4Addr,
    run: (u32, u32),
    ports: BTreeSet<u16>,
    action: &'a str,
}

fn number(s: &str) -> Result<u32, FabricError> {
    s.parse()
        .map_err(|e: std::num::ParseIntError| FabricError::InvalidRequest(e.to_string()))
}

fn temp_link_name(token: &str, uid: u32, gateway: &str, gw_ino: u64) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(format!("{token}:{uid}:{gateway}:{gw_ino}").as_bytes());
    let mut out = String::with_capacity(15);
    out.push_str("pt-");
    for &byte in &digest[..6] {
        out.push(HEX[usize::from(byte >> 4)] as char);
        out.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LinkInfo {
    alias: String,
    is_veth: bool,
}

fn should_remove_link(is_temp: bool, info: &LinkInfo, expected_alias: &str) -> bool {
    if info.alias == expected_alias {
        return true;
    }
    is_temp && info.alias.is_empty() && info.is_veth
}

fn read_checked_text(path: &Path, expected_owner: u32, max_len: u64) -> io::Result<String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.uid() != expected_owner
        || meta.mode() & 0o077 != 0
        || meta.nlink() != 1
        || meta.len() > max_len
    {
        return Err(io::Error::other("untrusted tenant fabric metadata file"));
    }
    let mut buf = Vec::new();
    file.take(max_len.saturating_add(1)).read_to_end(&mut buf)?;
    if buf.len() as u64 > max_len {
        return Err(io::Error::other(
            "tenant fabric metadata file grew too large",
        ));
    }
    String::from_utf8(buf).map_err(io::Error::other)
}

fn write_durable(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("missing tenant fabric parent directory"))?;
    let partial = path.with_extension("tmp");
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&partial)?;
    let meta = file.metadata()?;
    let euid = rustix::process::geteuid().as_raw();
    if !meta.is_file() || meta.uid() != euid || meta.mode() & 0o077 != 0 || meta.nlink() != 1 {
        return Err(io::Error::other("untrusted tenant fabric temporary file"));
    }
    let written = (|| -> io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()
    })();
    if let Err(err) = written {
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort cleanup of incomplete temp record file before returning write error
        let _ = fs::remove_file(&partial);
        return Err(err);
    }
    drop(file);
    if let Err(err) = fs::rename(&partial, path) {
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort cleanup of temp record file after rename error
        let _ = fs::remove_file(&partial);
        return Err(err);
    }
    File::open(parent)?.sync_all()
}

fn kill_and_reap(child: &mut Child) {
    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort SIGKILL of timed-out or failing fabric helper process group
    let _ = purr_sys::process::kill(-(child.id() as i32), libc::SIGKILL);
    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort reap of killed fabric helper process
    let _ = child.wait();
}

fn run_command_with_timeout(
    mut cmd: Command,
    timeout: Duration,
    max_stdout: usize,
    max_stderr: usize,
) -> io::Result<(std::process::ExitStatus, Vec<u8>, Vec<u8>)> {
    cmd.stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut child = cmd.spawn()?;
    let (Some(mut stdout), Some(mut stderr)) = (child.stdout.take(), child.stderr.take()) else {
        kill_and_reap(&mut child);
        return Err(io::Error::other("missing child output pipes"));
    };
    if let Err(e) = rustix::fs::fcntl_setfl(&stdout, OFlags::NONBLOCK)
        .and_then(|()| rustix::fs::fcntl_setfl(&stderr, OFlags::NONBLOCK))
    {
        kill_and_reap(&mut child);
        return Err(io::Error::from(e));
    }

    let deadline = Instant::now() + timeout;
    let mut out_buf = Vec::new();
    let mut err_buf = Vec::new();
    let mut out_open = true;
    let mut err_open = true;
    let mut chunk = [0_u8; 4096];

    let drain_pipe = |pipe: &mut dyn Read,
                      buf: &mut Vec<u8>,
                      open: &mut bool,
                      cap: usize,
                      scratch: &mut [u8]|
     -> io::Result<()> {
        loop {
            match pipe.read(scratch) {
                Ok(0) => {
                    *open = false;
                    return Ok(());
                }
                Ok(n) => {
                    if buf.len().saturating_add(n) > cap {
                        return Err(io::Error::other(
                            "tenant fabric command output exceeded limit",
                        ));
                    }
                    buf.extend_from_slice(&scratch[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    };

    while out_open || err_open {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            kill_and_reap(&mut child);
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "tenant fabric command timed out",
            ));
        };
        let slice = remaining.min(Duration::from_millis(100));
        let poll_res = {
            let mut fds = Vec::with_capacity(2);
            if out_open {
                fds.push(PollFd::new(&stdout, PollFlags::IN));
            }
            if err_open {
                fds.push(PollFd::new(&stderr, PollFlags::IN));
            }
            let ts = Timespec::try_from(slice).ok();
            poll(&mut fds, ts.as_ref())
        };
        match poll_res {
            Ok(_) => {}
            Err(Errno::INTR) => continue,
            Err(e) => {
                kill_and_reap(&mut child);
                return Err(io::Error::from(e));
            }
        }
        if out_open
            && let Err(e) = drain_pipe(
                &mut stdout,
                &mut out_buf,
                &mut out_open,
                max_stdout,
                &mut chunk,
            )
        {
            kill_and_reap(&mut child);
            return Err(e);
        }
        if err_open
            && let Err(e) = drain_pipe(
                &mut stderr,
                &mut err_buf,
                &mut err_open,
                max_stderr,
                &mut chunk,
            )
        {
            kill_and_reap(&mut child);
            return Err(e);
        }
    }

    loop {
        if let Some(status) = child.try_wait()? {
            return Ok((status, out_buf, err_buf));
        }
        if Instant::now() >= deadline {
            kill_and_reap(&mut child);
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "tenant fabric command timed out waiting for exit",
            ));
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

impl<'a> Request<'a> {
    fn decode(args: &'a [String]) -> Result<Self, FabricError> {
        let [
            runtime_flag,
            dir,
            gateway_flag,
            gateway,
            uid_flag,
            ids,
            subnet_flag,
            network,
            ports_flag,
            tcp,
            domain_flag,
            identity,
            action,
            token,
            uri,
            uid,
            end,
            fabric,
            namespace,
            cert,
        ] = args
        else {
            return Err(FabricError::InvalidRequest(HELP.into()));
        };
        // Gateway validation is unified with `purr_core::tenant::name` (`[a-zA-Z0-9-]`,
        // max 63, no leading/trailing `-`), the strict common subset of `equipment::name`
        // and `Policy::valid()`.
        if [
            runtime_flag,
            gateway_flag,
            uid_flag,
            subnet_flag,
            ports_flag,
            domain_flag,
        ]
        .map(String::as_str)
            != [
                "--runtime",
                "--gateway",
                "--uids",
                "--network",
                "--tcp",
                "--identity",
            ]
            || !matches!(action.as_str(), "activate" | "revoke")
            || (action == "revoke") != (namespace == "-")
            || gateway != fabric
            || !purr_core::tenant::name(gateway)
            || token.len() != 32
            || !token
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        {
            return Err(FabricError::InvalidRequest(
                "invalid tenant gateway request".into(),
            ));
        }
        let generation = u128::from_str_radix(token, 16)
            .map_err(|e| FabricError::InvalidRequest(e.to_string()))?;
        let (domain, policy) = identity
            .split_once('/')
            .ok_or_else(|| FabricError::InvalidRequest(HELP.into()))?;
        let prefix = format!("spiffe://{domain}/purr/{policy}/job/");
        let tail = uri.strip_prefix(&prefix).ok_or_else(|| {
            FabricError::InvalidRequest("wrong tenant trust domain or policy".into())
        })?;
        let fields: Vec<_> = tail.split('/').collect();
        if !matches!(&fields[..], [job, "attempt", attempt, "node", node, serial]
            if *serial == token && number(job).is_ok() && number(attempt).is_ok() && number(node).is_ok())
        {
            return Err(FabricError::InvalidRequest(
                "identity does not match the lease".into(),
            ));
        }
        let uid = number(uid)?;
        let (base, count) = ids
            .split_once(':')
            .ok_or_else(|| FabricError::InvalidRequest(HELP.into()))?;
        let (base, count) = (number(base)?, number(count)?);
        let slot = purr_core::tenant::network_slot(base, count, uid).ok_or_else(|| {
            FabricError::InvalidRequest("identity outside provisioned UID range".into())
        })?;
        let subnet = network
            .parse::<Ipv4Addr>()
            .map_err(|e| FabricError::InvalidRequest(e.to_string()))?;
        if !subnet.is_private() || u32::from(subnet) & 0xffff != 0 {
            return Err(FabricError::InvalidRequest(
                "gateway network must be a private /16 base".into(),
            ));
        }
        let offset = u32::from(subnet) + slot;
        let ports = tcp
            .split(',')
            .map(str::parse::<u16>)
            .collect::<Result<BTreeSet<_>, _>>()
            .map_err(|e| FabricError::InvalidRequest(e.to_string()))?;
        if ports.is_empty() || ports.len() > 64 || ports.contains(&0) {
            return Err(FabricError::InvalidRequest(
                "expected 1 to 64 nonzero ports".into(),
            ));
        }
        let runtime = Path::new(dir);
        if runtime.join(format!("lease-{token}/svid.pem")) != Path::new(cert) {
            return Err(FabricError::InvalidRequest(
                "certificate is outside the assigned lease".into(),
            ));
        }
        Ok(Self {
            runtime,
            gateway,
            token,
            generation,
            uid,
            expiry: end
                .parse()
                .map_err(|e: std::num::ParseIntError| FabricError::InvalidRequest(e.to_string()))?,
            namespace,
            job: (offset + 2).into(),
            run: (number(fields[0])?, number(fields[2])?),
            host: (offset + 1).into(),
            ports,
            action,
        })
    }

    fn lock(&self) -> Result<File, FabricError> {
        let m = fs::symlink_metadata(self.runtime)?;
        if !rustix::process::geteuid().is_root()
            || !self.runtime.is_absolute()
            || !m.is_dir()
            || m.uid() != 0
            || m.mode() & 0o077 != 0
            || self.runtime.canonicalize()? != self.runtime
            || rustix::fs::statfs(self.runtime)
                .map_err(io::Error::from)?
                .f_type
                != libc::TMPFS_MAGIC
        {
            return Err(FabricError::Untrusted(
                "tenant network runtime must be a root-only directory on tmpfs".into(),
            ));
        }
        let path = self.runtime.join(format!("fabric-lock-{}", self.uid));
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)?;
        let lm = lock.metadata()?;
        if !lm.is_file() || lm.uid() != 0 || lm.mode() & 0o077 != 0 || lm.nlink() != 1 {
            return Err(FabricError::Untrusted(
                "tenant fabric lock must be a root-private single-link regular file".into(),
            ));
        }
        purr_plugin::trust::check(&path, &[], &[]).map_err(FabricError::Untrusted)?;
        lock.lock()?;
        Ok(lock)
    }

    fn valid_until(&self) -> Result<u64, FabricError> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| FabricError::Expired(e.to_string()))?
            .as_millis();
        // Charge the full callback timeout up front. No successful activation
        // can grant traffic beyond the configured end by spending time in setup.
        purr_core::tenant::network_ttl(now, self.expiry)
            .ok_or_else(|| FabricError::Expired("invalid or expired gateway lease".into()))
    }

    fn read_slot_token(&self) -> Result<String, FabricError> {
        let slot = self.runtime.join(format!("uid-{}", self.uid));
        read_checked_text(&slot, 0, 128).map_err(FabricError::from)
    }

    fn live(&self) -> Result<(), FabricError> {
        let files = self.runtime.join(format!("lease-{}", self.token));
        if self.read_slot_token()? != self.token
            || !files.join("key.pem").is_file()
            || !files.join("svid.pem").is_file()
        {
            return Err(FabricError::Expired(
                "tenant lease is no longer current".into(),
            ));
        }
        Ok(())
    }

    fn record(&self) -> PathBuf {
        self.runtime.join(format!("fabric-{}", self.uid))
    }

    fn read_record(&self) -> Result<Option<String>, FabricError> {
        match read_checked_text(&self.record(), 0, MAX_RECORD_BYTES) {
            Ok(text) => Ok(Some(text)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(FabricError::InvalidState(e.to_string())),
        }
    }

    fn name(&self) -> String {
        format!("pu{}", self.uid)
    }

    fn rules(&self, ttl: u64) -> String {
        let allowed = self
            .ports
            .iter()
            .map(|p| format!("{p} timeout {ttl}ms"))
            .collect::<Vec<_>>()
            .join(", ");
        let (peer, local) = (self.host, self.job);
        format!(
            "table inet purr_lease {{
 set ports {{ type inet_service; flags timeout; elements = {{ {allowed} }}; }}
 chain ingress {{ type filter hook input priority 0; policy drop;
  iifname \"lo\" accept
  iifname \"tenant0\" ip saddr {peer} ip daddr {local} tcp sport @ports ct state established accept
 }}
 chain egress {{ type filter hook output priority 0; policy drop;
  oifname \"lo\" accept
  oifname \"tenant0\" ip saddr {local} ip daddr {peer} tcp dport @ports accept
 }}
 chain transit {{ type filter hook forward priority 0; policy drop; }}
}}"
        )
    }

    fn connect_filter(&self) -> Result<(), FabricError> {
        let path = std::env::var_os("PURR_TENANT_CGROUP")
            .map(PathBuf::from)
            .ok_or_else(|| FabricError::InvalidRequest("missing protected cgroup".into()))?;
        let inode = std::env::var("PURR_TENANT_CGROUP_INO")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .ok_or_else(|| FabricError::InvalidRequest("missing cgroup identity".into()))?;
        let (job, attempt) = self.run;
        if !path.starts_with(crate::cgroup::MOUNT)
            || !(path.ends_with(format!("job_{job}"))
                || path.ends_with(format!("job_{job}.{attempt}")))
            || fs::canonicalize(&path)? != path
        {
            return Err(FabricError::InvalidRequest("wrong tenant cgroup".into()));
        }
        let group = File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
            .open(&path)?;
        let meta = group.metadata()?;
        let events = format!("/proc/self/fd/{}/cgroup.events", group.as_raw_fd());
        if meta.ino() != inode
            || meta.uid() != 0
            || !fs::read_to_string(events)?
                .lines()
                .any(|l| l == "populated 0")
        {
            return Err(FabricError::InvalidState(
                "changed or occupied tenant cgroup".into(),
            ));
        }
        let ports: Vec<_> = self.ports.iter().copied().collect();
        purr_sys::bpf::tenant_gateway(group.as_fd(), self.host, &ports)
            .map_err(|e| FabricError::Transport(format!("tenant connection filter: {e}")))
    }

    fn cleanup_links(
        &self,
        gate: &Namespace<'_>,
        name: &str,
        temp_name: &str,
        mark: &str,
    ) -> Result<(), FabricError> {
        let mut to_delete = Vec::new();
        for (is_temp, link) in [(true, temp_name), (false, name)] {
            if let Some(info) = gate.link_info(link)? {
                if !should_remove_link(is_temp, &info, mark) {
                    let kind = if is_temp { "temp " } else { "" };
                    return Err(FabricError::OwnershipMismatch(format!(
                        "gateway {kind}link {link} does not belong to lease {}",
                        self.token
                    )));
                }
                to_delete.push(link);
            }
        }
        for link in to_delete {
            gate.ip(&["link", "del", "dev", link])?;
            if gate.link_info(link)?.is_some() {
                return Err(FabricError::TeardownIncomplete(format!(
                    "gateway link {link} survived withdrawal"
                )));
            }
        }
        Ok(())
    }

    fn apply_reply(&self) -> Result<FabricReply, FabricError> {
        let lock = self.lock()?;
        let gateway = File::open(Path::new("/run/netns").join(self.gateway))?;
        if same_namespace(&gateway, &File::open("/proc/self/ns/net")?)? {
            return Err(FabricError::InvalidRequest(
                "a gateway cannot be the host namespace".into(),
            ));
        }
        let gw_ino = gateway.metadata()?.ino();
        let gate = Namespace {
            file: &gateway,
            lock: &lock,
            timeout: COMMAND_TIMEOUT,
        };
        let record = self.record();
        let saved = self.read_record()?;
        let name = self.name();
        let temp_name = temp_link_name(self.token, self.uid, self.gateway, gw_ino);
        let mark = format!("purr-{}", self.token);
        let active = format!(
            "active {} {} {} {} {}",
            self.token, self.gateway, gw_ino, self.host, self.job
        );
        let closed = format!("revoked {}", self.token);

        if self.action == "revoke" {
            if let Some(existing) = &saved {
                if existing == &closed {
                    return Ok(FabricReply::AlreadyRevoked {
                        generation: self.generation,
                    });
                }
                if existing.starts_with("revoked ") {
                    // A late withdrawal must not overwrite the newest tombstone.
                    if self.read_slot_token().ok().as_deref() != Some(self.token) {
                        return Ok(FabricReply::StaleIgnored {
                            generation: self.generation,
                            current: None,
                        });
                    }
                } else if !existing.starts_with("active ") {
                    return Err(FabricError::InvalidState(
                        "unrecognized tenant network record".into(),
                    ));
                } else if existing != &active {
                    if existing.split_whitespace().nth(1) == Some(self.token) {
                        return Err(FabricError::GatewayChanged(
                            "gateway changed with live tenant attachments".into(),
                        ));
                    }
                    // Revocation for an old generation cannot withdraw a new one.
                    let current = existing
                        .split_whitespace()
                        .nth(1)
                        .and_then(|t| u128::from_str_radix(t, 16).ok());
                    return Ok(FabricReply::StaleIgnored {
                        generation: self.generation,
                        current,
                    });
                }
            }
            if saved.as_ref() == Some(&active) {
                self.cleanup_links(&gate, &name, &temp_name, &mark)?;
                // A detached veth alone leaves accepted TCP sockets alive.
                // Do this also on retry after a crash between delete and close.
                gate.close_sessions(self.host, self.job)?;
            }
            write_durable(&record, closed.as_bytes())?;
            return Ok(FabricReply::Revoked {
                generation: self.generation,
            });
        }

        self.live()?;
        self.valid_until()?;
        if saved.as_ref() == Some(&closed)
            || saved.as_deref().is_some_and(|s| !s.starts_with("revoked "))
            || gate.link_info(&name)?.is_some()
            || gate.link_info(&temp_name)?.is_some()
        {
            return Err(FabricError::Busy(
                "gateway slot is busy, revoked or unreconciled".into(),
            ));
        }
        let target = File::open(self.namespace)?;
        if same_namespace(&target, &gateway)?
            || same_namespace(&target, &File::open("/proc/self/ns/net")?)?
        {
            return Err(FabricError::InvalidRequest(
                "tenant network must be distinct from host and gateway".into(),
            ));
        }
        let tenant = Namespace {
            file: &target,
            lock: &lock,
            timeout: COMMAND_TIMEOUT,
        };
        let entries = tenant.links()?;
        if entries.len() != 1 || entries[0].get("ifname").and_then(Value::as_str) != Some("lo") {
            return Err(FabricError::Busy(
                "expected an unused tenant network namespace".into(),
            ));
        }

        write_durable(&record, active.as_bytes())?;
        let step_result: Result<(), FabricError> = (|| {
            self.connect_filter()?;
            tenant.command(NFT, &[&self.rules(self.valid_until()?)])?;
            // Create the peer under a deterministic token-bound temp name so a crash
            // before alias assignment never leaves an unidentifiable `pu<uid>`.
            tenant.ip(&[
                "link",
                "add",
                "tenant0",
                "type",
                "veth",
                "peer",
                "name",
                &temp_name,
                "netns",
                self.gateway,
            ])?;
            gate.ip(&["link", "set", "dev", &temp_name, "alias", &mark])?;
            if gate.alias(&temp_name)?.as_deref() != Some(&mark) {
                return Err(FabricError::OwnershipMismatch(
                    "gateway did not retain lease identity on temp link".into(),
                ));
            }
            gate.ip(&["link", "set", "dev", &temp_name, "name", &name])?;
            if gate.alias(&name)?.as_deref() != Some(&mark) {
                return Err(FabricError::OwnershipMismatch(
                    "gateway did not retain lease identity after rename".into(),
                ));
            }
            gate.ip(&["addr", "add", &format!("{}/30", self.host), "dev", &name])?;
            tenant.ip(&["addr", "add", &format!("{}/30", self.job), "dev", "tenant0"])?;
            tenant.ip(&["link", "set", "lo", "up"])?;
            tenant.ip(&["link", "set", "tenant0", "up"])?;
            self.live()?;
            self.valid_until()?;
            gate.ip(&["link", "set", "dev", &name, "up"])?;
            Ok(())
        })();
        step_result.map_err(|e| FabricError::PartialActivation(e.to_string()))?;
        Ok(FabricReply::Applied {
            generation: self.generation,
        })
    }
}

fn same_namespace(a: &File, b: &File) -> io::Result<bool> {
    let (a, b) = (a.metadata()?, b.metadata()?);
    Ok((a.dev(), a.ino()) == (b.dev(), b.ino()))
}

struct Namespace<'a> {
    file: &'a File,
    lock: &'a File,
    timeout: Duration,
}

impl Namespace<'_> {
    fn close_sessions(&self, host: Ipv4Addr, job: Ipv4Addr) -> Result<(), FabricError> {
        let (host, job) = (host.to_string(), job.to_string());
        let sockets = |flags: &str| {
            self.command(
                SS,
                &[flags, "state", "connected", "src", &host, "dst", &job],
            )
        };
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=errors propagated via ?; stdout of ss -KntH is unused
        let _ = sockets("-KntH")?;
        let remaining = sockets("-ntH")?;
        if String::from_utf8_lossy(&remaining).lines().any(|line| {
            line.split_whitespace()
                .next()
                .is_some_and(|state| state != "TIME-WAIT")
        }) {
            return Err(FabricError::TeardownIncomplete(
                "the gateway still has an active tenant connection".into(),
            ));
        }
        Ok(())
    }

    fn command(&self, program: &str, args: &[&str]) -> Result<Vec<u8>, FabricError> {
        purr_plugin::trust::check(Path::new(ENTER), &[], &[]).map_err(FabricError::Untrusted)?;
        purr_plugin::trust::check(Path::new(program), &[], &[]).map_err(FabricError::Untrusted)?;
        let proc = format!(
            "--net=/proc/{}/fd/{}",
            std::process::id(),
            self.file.as_raw_fd()
        );
        let mut cmd = Command::new(ENTER);
        cmd.arg(proc)
            .arg("--")
            .arg(program)
            .args(args)
            .current_dir("/")
            .env_clear()
            .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
            .stdin(Stdio::from(self.lock.try_clone()?));
        let (status, stdout, stderr) =
            run_command_with_timeout(cmd, self.timeout, MAX_STDOUT_BYTES, MAX_STDERR_BYTES)
                .map_err(|e| FabricError::Transport(format!("{program} invocation failed: {e}")))?;
        if !status.success() {
            return Err(FabricError::Refused(format!(
                "{program} refused operation: {}",
                String::from_utf8_lossy(&stderr)
            )));
        }
        Ok(stdout)
    }

    fn ip(&self, args: &[&str]) -> Result<(), FabricError> {
        self.command(IP, args).map(drop)
    }

    fn links(&self) -> Result<Vec<Value>, FabricError> {
        let raw = self.command(IP, &["-j", "-d", "link", "show"])?;
        match parse(&raw).map_err(|e| FabricError::InvalidState(e.to_string()))? {
            Value::Array(links) => Ok(links),
            Value::Null
            | Value::Bool(_)
            | Value::Number(_)
            | Value::String(_)
            | Value::Object(_) => Err(FabricError::InvalidState(
                "cannot inspect gateway links".into(),
            )),
        }
    }

    fn link_info(&self, name: &str) -> Result<Option<LinkInfo>, FabricError> {
        Ok(self
            .links()?
            .into_iter()
            .find(|l| l.get("ifname").and_then(Value::as_str) == Some(name))
            .map(|l| LinkInfo {
                alias: l
                    .get("ifalias")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                is_veth: l
                    .get("linkinfo")
                    .and_then(|v| v.get("info_kind"))
                    .and_then(Value::as_str)
                    == Some("veth"),
            }))
    }

    fn alias(&self, name: &str) -> Result<Option<String>, FabricError> {
        Ok(self.link_info(name)?.map(|info| info.alias))
    }
}

/// Process an activation or withdrawal and return its structured [`FabricReply`].
///
/// # Errors
/// Returns a [`FabricError`] if arguments are invalid, trust checks fail,
/// gateway state is inconsistent, or a network/session command fails.
pub fn run_reply(args: &[String]) -> Result<FabricReply, FabricError> {
    let request = Request::decode(args)?;
    request.apply_reply()
}

// GUARDRAIL-ALLOW(DESIGN-STRINGLY-ERR): owner=API-DESIGN reason=preserves daemon CLI Result<_, String> contract
/// Process an activation or withdrawal from a trusted tenant launcher.
///
/// Emits `{"message":"<action> <token>"}` on normal activation/revocation,
/// `{"message":"revoke <token> already-revoked"}` for duplicate revocations, and
/// `{"message":"revoke <token> stale-ignored"}` when a stale revocation is ignored.
///
/// # Errors
/// Returns an error if arguments are invalid, namespace/policy validation fails, or a
/// network/session command returns an error.
pub fn run(args: &[String]) -> Result<(), String> {
    let reply = run_reply(args).map_err(|e| e.to_string())?;
    let line = match reply {
        FabricReply::Applied { generation } => {
            format!("{{\"message\":\"activate {generation:032x}\"}}")
        }
        FabricReply::Revoked { generation } => {
            format!("{{\"message\":\"revoke {generation:032x}\"}}")
        }
        FabricReply::AlreadyRevoked { generation } => {
            format!("{{\"message\":\"revoke {generation:032x} already-revoked\"}}")
        }
        FabricReply::StaleIgnored { generation, .. } => {
            format!("{{\"message\":\"revoke {generation:032x} stale-ignored\"}}")
        }
        FabricReply::Busy { .. }
        | FabricReply::TransportError { .. }
        | FabricReply::PartialActivation { .. }
        | FabricReply::UnsupportedPolicy { .. } => {
            return Err(format!("unexpected fabric reply: {reply:?}"));
        }
    };
    println!("{line}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_req(
        op: FabricOp,
        generation: u128,
        uid: u32,
        pkey: u16,
        member: PKeyMembership,
    ) -> FabricRequest {
        FabricRequest {
            op,
            generation,
            uri: format!("spiffe://lab.example/purr/ib/job/1/attempt/0/node/0/{generation:032x}"),
            uid,
            end: 9_999_999_999,
            fabric: Some(format!("0x{pkey:04x}")),
            kind: PKeyValue::new(pkey).map(|p| FabricKind::InfiniBandPKey {
                pkey: p,
                membership: member,
            }),
            namespace: (op == FabricOp::Activate).then(|| "/proc/1/ns/net".into()),
            cert_path: format!("/run/purr/lease-{generation:032x}/svid.pem"),
        }
    }

    #[test]
    fn temp_link_name_is_deterministic_valid_ifname_and_token_bound() {
        let a = temp_link_name("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", 210_000, "alpha", 42);
        let a_again = temp_link_name("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", 210_000, "alpha", 42);
        let b = temp_link_name("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", 210_000, "alpha", 42);
        let other_ino = temp_link_name("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", 210_000, "alpha", 43);
        assert_eq!(a, a_again);
        assert!(a.starts_with("pt-"));
        assert_eq!(a.len(), 15);
        assert!(
            a.bytes()
                .all(|c| c.is_ascii_hexdigit() || c == b'p' || c == b't' || c == b'-')
        );
        assert_ne!(a, b);
        assert_ne!(a, other_ino);
    }

    #[test]
    fn should_remove_link_protects_unaliased_final_and_foreign_links() {
        let mark = "purr-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let other = "purr-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        assert!(should_remove_link(
            false,
            &LinkInfo {
                alias: mark.into(),
                is_veth: true
            },
            mark
        ));
        assert!(!should_remove_link(
            false,
            &LinkInfo {
                alias: String::new(),
                is_veth: true
            },
            mark
        ));
        assert!(!should_remove_link(
            false,
            &LinkInfo {
                alias: other.into(),
                is_veth: true
            },
            mark
        ));
        assert!(should_remove_link(
            true,
            &LinkInfo {
                alias: String::new(),
                is_veth: true
            },
            mark
        ));
        assert!(!should_remove_link(
            true,
            &LinkInfo {
                alias: String::new(),
                is_veth: false
            },
            mark
        ));
        assert!(!should_remove_link(
            true,
            &LinkInfo {
                alias: other.into(),
                is_veth: true
            },
            mark
        ));
    }

    #[test]
    fn command_timeout_kills_hanging_process_group() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "sleep 30"]);
        let start = Instant::now();
        let res = run_command_with_timeout(
            cmd,
            Duration::from_millis(120),
            MAX_STDOUT_BYTES,
            MAX_STDERR_BYTES,
        );
        assert!(start.elapsed() < Duration::from_secs(3));
        assert!(matches!(res, Err(e) if e.kind() == io::ErrorKind::TimedOut));
    }

    #[test]
    fn request_decode_unifies_gateway_name_with_tenant_name() {
        let make = |gw: &str| -> Vec<String> {
            let tok = "a".repeat(32);
            [
                "--runtime",
                "/run/alpha",
                "--gateway",
                gw,
                "--uids",
                "210000:4",
                "--network",
                "10.179.0.0",
                "--tcp",
                "8443",
                "--identity",
                "lab.test/alpha",
                "revoke",
                &tok,
                &format!("spiffe://lab.test/purr/alpha/job/1/attempt/0/node/0/{tok}"),
                "210000",
                "9999999999",
                gw,
                "-",
                &format!("/run/alpha/lease-{tok}/svid.pem"),
            ]
            .into_iter()
            .map(str::to_owned)
            .collect()
        };
        assert!(Request::decode(&make("gw-alpha1")).is_ok());
        for bad in ["gw_alpha", "gw.alpha", "-alpha", "alpha-", &"a".repeat(64)] {
            assert!(Request::decode(&make(bad)).is_err(), "accepted {bad}");
        }
    }

    #[test]
    fn subprocess_provider_parses_revoked_already_revoked_and_stale_ignored() {
        let tok = "0000000000000000000000000000002a";
        assert_eq!(
            parse_policy_message(FabricOp::Activate, 0x2a, tok, &format!("activate {tok}")),
            Ok(FabricReply::Applied { generation: 0x2a })
        );
        assert_eq!(
            parse_policy_message(FabricOp::Revoke, 0x2a, tok, &format!("revoke {tok}")),
            Ok(FabricReply::Revoked { generation: 0x2a })
        );
        assert_eq!(
            parse_policy_message(
                FabricOp::Revoke,
                0x2a,
                tok,
                &format!("revoke {tok} already-revoked")
            ),
            Ok(FabricReply::AlreadyRevoked { generation: 0x2a })
        );
        assert_eq!(
            parse_policy_message(
                FabricOp::Revoke,
                0x2a,
                tok,
                &format!("revoke {tok} stale-ignored")
            ),
            Ok(FabricReply::StaleIgnored {
                generation: 0x2a,
                current: None
            })
        );
        assert!(matches!(
            parse_policy_message(FabricOp::Activate, 0x2a, tok, &format!("revoke {tok}")),
            Err(FabricError::ProtocolMismatch(_))
        ));
    }

    #[test]
    fn ib_pkey_sm_enforces_membership_fencing_and_idempotent_stale_revoke()
    -> Result<(), FabricError> {
        let pkey =
            PKeyValue::new(0x0123).ok_or_else(|| FabricError::InvalidRequest("bad".into()))?;
        let sm = IbPKeySm::new([pkey]);

        let g1 = 0x11_u128;
        let g2 = 0x22_u128;
        let g3 = 0x33_u128;
        let g4 = 0x44_u128;

        assert_eq!(
            sm.activate(&sample_req(
                FabricOp::Activate,
                g1,
                210_000,
                0x0123,
                PKeyMembership::Full
            ))?,
            FabricReply::Applied { generation: g1 }
        );
        assert_eq!(sm.raw_member_entry(pkey, 210_000)?, Some(0x8123));
        assert_eq!(
            sm.activate(&sample_req(
                FabricOp::Activate,
                g2,
                210_001,
                0x0123,
                PKeyMembership::Limited
            ))?,
            FabricReply::Applied { generation: g2 }
        );
        assert_eq!(sm.raw_member_entry(pkey, 210_001)?, Some(0x0123));
        assert_eq!(
            sm.activate(&sample_req(
                FabricOp::Activate,
                g3,
                210_002,
                0x0123,
                PKeyMembership::Limited
            ))?,
            FabricReply::Applied { generation: g3 }
        );

        assert!(sm.can_communicate(pkey, 210_000, 210_001)?);
        assert!(!sm.can_communicate(pkey, 210_001, 210_002)?);

        // Unsupported PKey rejected.
        assert!(matches!(
            sm.activate(&sample_req(
                FabricOp::Activate,
                g4,
                210_003,
                0x0999,
                PKeyMembership::Full
            )),
            Err(FabricError::UnsupportedPolicy(_))
        ));

        // Busy UID slot rejected.
        assert!(matches!(
            sm.activate(&sample_req(
                FabricOp::Activate,
                g4,
                210_000,
                0x0123,
                PKeyMembership::Full
            )),
            Err(FabricError::Busy(_))
        ));

        // Revoke g1 and confirm idempotency + replay rejection.
        assert_eq!(
            sm.revoke(&sample_req(
                FabricOp::Revoke,
                g1,
                210_000,
                0x0123,
                PKeyMembership::Full
            ))?,
            FabricReply::Revoked { generation: g1 }
        );
        assert_eq!(
            sm.revoke(&sample_req(
                FabricOp::Revoke,
                g1,
                210_000,
                0x0123,
                PKeyMembership::Full
            ))?,
            FabricReply::AlreadyRevoked { generation: g1 }
        );
        assert!(matches!(
            sm.activate(&sample_req(
                FabricOp::Activate,
                g1,
                210_000,
                0x0123,
                PKeyMembership::Full
            )),
            Err(FabricError::Busy(_))
        ));

        // Reuse UID 210_000 with g4; stale revoke for g1 must be ignored without dropping g4.
        assert_eq!(
            sm.activate(&sample_req(
                FabricOp::Activate,
                g4,
                210_000,
                0x0123,
                PKeyMembership::Full
            ))?,
            FabricReply::Applied { generation: g4 }
        );
        assert_eq!(
            sm.revoke(&sample_req(
                FabricOp::Revoke,
                g1,
                210_000,
                0x0123,
                PKeyMembership::Full
            ))?,
            FabricReply::StaleIgnored {
                generation: g1,
                current: Some(g4),
            }
        );
        assert_eq!(sm.active_generation(210_000)?, Some(g4));
        Ok(())
    }

    #[test]
    fn subprocess_revoker_redacts_debug_and_enforces_trust()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir()?;
        let script = dir.path().join("secret-revoker-bin");
        fs::write(&script, "#!/bin/sh\nexit 0\n")?;
        // World-writable mode fails trust::check even when tests run as root.
        fs::set_permissions(&script, fs::Permissions::from_mode(0o777))?;

        let cfg = CredentialWithdrawal {
            program: script.display().to_string(),
            timeout_seconds: 3,
            fail_closed: false,
        };
        let revoker = SubprocessCredentialRevoker::from_config(&cfg);
        assert!(!revoker.fail_closed());
        let dbg = format!("{revoker:?}");
        assert!(!dbg.contains("secret-revoker-bin"), "{dbg}");
        assert!(dbg.contains("<redacted>"), "{dbg}");
        assert!(dbg.contains("timeout: 3s"), "{dbg}");
        assert!(dbg.contains("fail_closed: false"), "{dbg}");

        let uri =
            "spiffe://lab.example/purr/lab/job/1/attempt/0/node/0/0000000000000000000000000000002a";
        assert!(matches!(
            revoker.poll(0x2a, uri, 210_000),
            Err(FabricError::Untrusted(_))
        ));
        assert!(matches!(
            revoker.withdraw(0x2a, uri, 210_000),
            Err(FabricError::Untrusted(_))
        ));

        let relative = SubprocessCredentialRevoker::new(PathBuf::from("relative/revoker"));
        assert!(matches!(
            relative.poll(0x2a, uri, 210_000),
            Err(FabricError::Untrusted(_))
        ));
        Ok(())
    }

    #[test]
    fn revoker_json_ack_decoding_is_strict() -> Result<(), Box<dyn std::error::Error>> {
        let tok = "0000000000000000000000000000002a";
        let upper = "0000000000000000000000000000002A";

        let active =
            parse_revoker_message(format!("{{\"message\":\"poll active {tok}\"}}\n").as_bytes())?;
        assert_eq!(decode_poll_ack(tok, &active)?, RevocationState::Active);

        let revoked =
            parse_revoker_message(format!("{{\"message\":\"poll revoked {tok}\"}}").as_bytes())?;
        assert!(matches!(
            decode_poll_ack(tok, &revoked)?,
            RevocationState::Revoked { .. }
        ));

        let withdrawn =
            parse_revoker_message(format!("{{\"message\":\"withdraw {tok}\"}}\n").as_bytes())?;
        decode_withdraw_ack(tok, &withdrawn)?;

        for bad_json in [
            b"not json".as_slice(),
            b"[]",
            b"{}",
            b"{\"refuse\":\"no\"}",
            b"{\"message\":123}",
            b"{\"message\":\"poll active\",\"extra\":true}",
            format!("{{\"message\":\"poll revoked {tok}\",\"message\":\"poll active {tok}\"}}")
                .as_bytes(),
            format!("{{\"message\":\"poll active {tok}\"}}{{\"message\":\"poll active {tok}\"}}")
                .as_bytes(),
        ] {
            assert!(
                matches!(
                    parse_revoker_message(bad_json),
                    Err(FabricError::ProtocolMismatch(_))
                ),
                "accepted bad JSON: {}",
                String::from_utf8_lossy(bad_json)
            );
        }

        for bad_poll in [
            format!("poll active {upper}"),
            format!("poll active {tok} "),
            format!("poll revoked {tok} extra"),
            format!("withdraw {tok}"),
            "poll active deadbeef".to_owned(),
        ] {
            assert!(
                matches!(
                    decode_poll_ack(tok, &bad_poll),
                    Err(FabricError::ProtocolMismatch(_))
                ),
                "accepted bad poll ack: {bad_poll:?}"
            );
        }

        for bad_withdraw in [
            format!("withdraw {upper}"),
            format!("withdraw {tok} "),
            format!("withdraw {tok} already-revoked"),
            format!("poll active {tok}"),
        ] {
            assert!(
                matches!(
                    decode_withdraw_ack(tok, &bad_withdraw),
                    Err(FabricError::ProtocolMismatch(_))
                ),
                "accepted bad withdraw ack: {bad_withdraw:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn revoker_command_clears_env_decodes_acks_and_times_out()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir()?;
        let script = dir.path().join("revoker");
        fs::write(
            &script,
            "#!/bin/sh\nset -eu\ntest \"$#\" -eq 4\ntest \"$(pwd)\" = \"/\"\ntest \"${PATH:-}\" = \"/usr/bin:/bin\"\ntest -z \"${HOME:-}\"\ntest -z \"${USER:-}\"\ntest -z \"${TMPDIR:-}\"\ntest -z \"${SHELL:-}\"\ntest \"$4\" = \"210000\"\ncase \"$1\" in\n  active) printf '{\"message\":\"poll active %s\"}\\n' \"$2\" ;;\n  revoked) printf '{\"message\":\"poll revoked %s\"}\\n' \"$2\" ;;\n  withdraw) printf '{\"message\":\"withdraw %s\"}\\n' \"$2\" ;;\n  sleep) sleep 30 ;;\n  bad) printf '{\"message\":\"wrong\"}\\n' ;;\n  fail) echo boom >&2; exit 3 ;;\n  *) exit 9 ;;\nesac\n",
        )?;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700))?;

        let tok = "0000000000000000000000000000beef";
        let uri =
            "spiffe://lab.example/purr/lab/job/1/attempt/0/node/0/0000000000000000000000000000beef";

        let msg =
            run_revoker_command(&script, "active", tok, uri, 210_000, Duration::from_secs(2))?;
        assert_eq!(decode_poll_ack(tok, &msg)?, RevocationState::Active);

        let msg = run_revoker_command(
            &script,
            "revoked",
            tok,
            uri,
            210_000,
            Duration::from_secs(2),
        )?;
        assert!(matches!(
            decode_poll_ack(tok, &msg)?,
            RevocationState::Revoked { .. }
        ));

        let msg = run_revoker_command(
            &script,
            "withdraw",
            tok,
            uri,
            210_000,
            Duration::from_secs(2),
        )?;
        decode_withdraw_ack(tok, &msg)?;

        let start = Instant::now();
        assert!(matches!(
            run_revoker_command(
                &script,
                "sleep",
                tok,
                uri,
                210_000,
                Duration::from_millis(120)
            ),
            Err(FabricError::Transport(_))
        ));
        assert!(start.elapsed() < Duration::from_secs(3));

        assert!(matches!(
            run_revoker_command(&script, "fail", tok, uri, 210_000, Duration::from_secs(2)),
            Err(FabricError::Transport(detail)) if detail.contains("boom")
        ));
        let bad = run_revoker_command(&script, "bad", tok, uri, 210_000, Duration::from_secs(2))?;
        assert!(matches!(
            decode_poll_ack(tok, &bad),
            Err(FabricError::ProtocolMismatch(_))
        ));
        Ok(())
    }
}
