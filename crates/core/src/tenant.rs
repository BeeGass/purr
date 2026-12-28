//! Site policy for ephemeral workload identities. No signing material is
//! stored in controller events, job records, or public configuration views.
// GUARDRAIL-ALLOW(DESIGN-PARSE-DONT-VALIDATE): owner=API-DESIGN reason=distinct path/name/uri/program emptiness checks across unrelated tenant config contracts

use std::fmt;

use serde::{Deserialize, Serialize};

fn valid_abs_path(s: &str) -> bool {
    s.starts_with('/') && s.len() > 1 && !s.contains('\0') && !s.split('/').any(|part| part == "..")
}

/// Reason a string or integer is not a valid 15-bit InfiniBand partition key.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PKeyError {
    /// Input string was empty.
    Empty,
    /// Input did not match `0x<hex>` or decimal digits.
    InvalidSyntax,
    /// Parsed integer fell outside `0x0001..=0x7fff`.
    OutOfRange(u16),
}

impl fmt::Display for PKeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("empty InfiniBand PKey"),
            Self::InvalidSyntax => f.write_str("invalid InfiniBand PKey syntax"),
            Self::OutOfRange(v) => write!(f, "InfiniBand PKey 0x{v:04x} outside 0x0001..=0x7fff"),
        }
    }
}

impl std::error::Error for PKeyError {}

/// Membership bit (MSB `0x8000`) of an InfiniBand partition table entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum PKeyMembership {
    /// Limited member (`0x0000` flag): may communicate only with full members.
    Limited,
    /// Full member (`0x8000` flag): may communicate with full and limited members.
    Full,
}

impl PKeyMembership {
    /// Whether this entry carries full partition membership.
    #[must_use]
    pub const fn is_full(self) -> bool {
        matches!(self, Self::Full)
    }

    /// Per IBTA rules, two ports in the same partition can communicate only if
    /// at least one holds full membership.
    #[must_use]
    pub const fn can_communicate_with(self, other: Self) -> bool {
        matches!((self, other), (Self::Full, _) | (_, Self::Full))
    }
}

/// Validated 15-bit InfiniBand partition key in `0x0001..=0x7fff`.
/// Bit `0x8000` encodes [`PKeyMembership`] and is excluded from this value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "u16", into = "u16")]
pub struct PKeyValue(u16);

impl PKeyValue {
    /// Smallest valid base partition key (zero is reserved/invalid).
    pub const MIN: u16 = 0x0001;
    /// Largest valid base partition key (bit 15 is the membership flag).
    pub const MAX: u16 = 0x7fff;
    /// IBTA full-membership flag bit in a 16-bit partition table entry.
    pub const MEMBERSHIP_BIT: u16 = 0x8000;

    /// Construct a validated base partition key in `0x0001..=0x7fff`.
    #[must_use]
    pub const fn new(raw: u16) -> Option<Self> {
        if raw >= Self::MIN && raw <= Self::MAX {
            Some(Self(raw))
        } else {
            None
        }
    }

    /// Return the raw 15-bit base partition key value.
    #[must_use]
    pub const fn get(self) -> u16 {
        self.0
    }

    /// Encode this base key with its IBTA membership flag bit.
    #[must_use]
    pub const fn with_membership(self, membership: PKeyMembership) -> u16 {
        match membership {
            PKeyMembership::Limited => self.0,
            PKeyMembership::Full => self.0 | Self::MEMBERSHIP_BIT,
        }
    }

    /// Split a 16-bit IB partition table entry into base key and membership.
    #[must_use]
    pub const fn from_member_entry(entry: u16) -> Option<(Self, PKeyMembership)> {
        let membership = if entry & Self::MEMBERSHIP_BIT != 0 {
            PKeyMembership::Full
        } else {
            PKeyMembership::Limited
        };
        match Self::new(entry & Self::MAX) {
            Some(pkey) => Some((pkey, membership)),
            None => None,
        }
    }

    /// Parse a base PKey from hexadecimal (`0x0001`..`0x7fff`) or decimal (`1`..`32767`).
    ///
    /// # Errors
    /// Returns [`PKeyError`] if the text is empty, malformed, or outside `0x0001..=0x7fff`.
    pub fn parse(s: &str) -> Result<Self, PKeyError> {
        if s.is_empty() {
            return Err(PKeyError::Empty);
        }
        let raw = if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
            if hex.is_empty() || hex.len() > 4 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(PKeyError::InvalidSyntax);
            }
            u16::from_str_radix(hex, 16).map_err(|_| PKeyError::InvalidSyntax)?
        } else {
            if !s.bytes().all(|b| b.is_ascii_digit()) {
                return Err(PKeyError::InvalidSyntax);
            }
            let parsed = s.parse::<u32>().map_err(|_| PKeyError::InvalidSyntax)?;
            if parsed > u32::from(u16::MAX) {
                return Err(PKeyError::OutOfRange(u16::MAX));
            }
            parsed as u16
        };
        Self::new(raw).ok_or(PKeyError::OutOfRange(raw))
    }
}

impl TryFrom<u16> for PKeyValue {
    type Error = PKeyError;

    fn try_from(value: u16) -> Result<Self, Self::Error> {
        Self::new(value).ok_or(PKeyError::OutOfRange(value))
    }
}

impl From<PKeyValue> for u16 {
    fn from(value: PKeyValue) -> Self {
        value.0
    }
}

impl fmt::Display for PKeyValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "0x{:04x}", self.0)
    }
}

/// Typed fabric isolation mechanism associated with a tenant lease.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FabricKind {
    /// Dedicated local Linux gateway network namespace (`purr tenant-fabric`).
    LocalGateway {
        /// Validated gateway namespace name (matches [`name`]).
        gateway: String,
    },
    /// InfiniBand partition key managed by a subnet manager adapter.
    InfiniBandPKey {
        /// Base 15-bit partition key.
        pkey: PKeyValue,
        /// Full or limited partition membership.
        membership: PKeyMembership,
    },
    /// Site-supplied external fabric provider name or absolute executable path.
    Custom {
        /// Provider name or path (redacted in `Debug` output).
        provider: String,
    },
}

impl fmt::Debug for FabricKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LocalGateway { gateway } => f
                .debug_struct("LocalGateway")
                .field("gateway", gateway)
                .finish(),
            Self::InfiniBandPKey { pkey, membership } => f
                .debug_struct("InfiniBandPKey")
                .field("pkey", pkey)
                .field("membership", membership)
                .finish(),
            Self::Custom { provider } => f
                .debug_struct("Custom")
                .field(
                    "provider",
                    if provider.is_empty() {
                        &""
                    } else {
                        &"<redacted>"
                    },
                )
                .finish(),
        }
    }
}

impl FabricKind {
    /// Validate the fields of this fabric kind.
    #[must_use]
    pub fn valid(&self) -> bool {
        match self {
            Self::LocalGateway { gateway } => name(gateway),
            Self::InfiniBandPKey { .. } => true,
            Self::Custom { provider } => name(provider) || valid_abs_path(provider),
        }
    }

    /// Clear sensitive provider path material before returning to clients.
    pub fn redact(&mut self) {
        match self {
            Self::Custom { provider } => provider.clear(),
            Self::LocalGateway { .. } | Self::InfiniBandPKey { .. } => {}
        }
    }

    /// Stable short identifier for logs and diagnostics.
    #[must_use]
    pub const fn kind_name(&self) -> &'static str {
        match self {
            Self::LocalGateway { .. } => "local-gateway",
            Self::InfiniBandPKey { .. } => "infiniband-pkey",
            Self::Custom { .. } => "custom",
        }
    }
}

/// Configuration contract for an optional out-of-band credential withdrawal hook.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialWithdrawal {
    /// Absolute path to the trusted withdrawal hook executable (redacted in `Debug`).
    pub program: String,
    /// Per-call timeout in seconds (`1..=60`).
    pub timeout_seconds: u16,
    /// Whether hook errors fail closed by revoking the lease.
    pub fail_closed: bool,
}

impl fmt::Debug for CredentialWithdrawal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CredentialWithdrawal")
            .field(
                "program",
                if self.program.is_empty() {
                    &""
                } else {
                    &"<redacted>"
                },
            )
            .field("timeout_seconds", &self.timeout_seconds)
            .field("fail_closed", &self.fail_closed)
            .finish()
    }
}

impl CredentialWithdrawal {
    /// Validate hook executable path and timeout bounds.
    #[must_use]
    pub fn valid(&self) -> bool {
        valid_abs_path(&self.program) && (1..=60).contains(&self.timeout_seconds)
    }

    /// Clear the local hook path before exposing configuration to clients.
    pub fn redact(&mut self) {
        self.program.clear();
    }
}

/// Operation requested from a fabric provider for one lease generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FabricOp {
    /// Establish network or partition isolation for the generation.
    Activate,
    /// Withdraw network or partition isolation for the generation.
    Revoke,
}

impl FabricOp {
    /// Wire verb used by the CLI policy wrapper protocol.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Activate => "activate",
            Self::Revoke => "revoke",
        }
    }
}

/// Typed request sent to a fabric provider for a single tenant attempt generation.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FabricRequest {
    /// Activate or revoke operation.
    pub op: FabricOp,
    /// Random 128-bit lease generation.
    pub generation: u128,
    /// SPIFFE workload URI bound to this generation.
    pub uri: String,
    /// Reserved ephemeral numeric UID/GID.
    pub uid: u32,
    /// Unix expiry timestamp in seconds.
    pub end: u64,
    /// Optional configured policy/fabric name.
    pub fabric: Option<String>,
    /// Optional structured fabric descriptor for typed providers.
    pub kind: Option<FabricKind>,
    /// Network namespace descriptor path during activation; `None` during revoke.
    pub namespace: Option<String>,
    /// Leaf certificate path on the tmpfs runtime directory.
    pub cert_path: String,
}

impl fmt::Debug for FabricRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FabricRequest")
            .field("op", &self.op)
            .field("generation", &format_args!("{:032x}", self.generation))
            .field("uri", &self.uri)
            .field("uid", &self.uid)
            .field("end", &self.end)
            .field("fabric", &self.fabric)
            .field("kind", &self.kind)
            .field("namespace", &self.namespace.as_ref().map(|_| "<redacted>"))
            .field(
                "cert_path",
                if self.cert_path.is_empty() {
                    &""
                } else {
                    &"<redacted>"
                },
            )
            .finish()
    }
}

impl FabricRequest {
    /// Lowercase 32-character hex token representing `self.generation`.
    #[must_use]
    pub fn token(&self) -> String {
        format!("{:032x}", self.generation)
    }

    /// Expected legacy acknowledgement string (`"<op> <token>"`).
    #[must_use]
    pub fn expected_ack(&self) -> String {
        format!("{} {:032x}", self.op.as_str(), self.generation)
    }

    /// Validate structural invariants of the request before dispatch.
    #[must_use]
    pub fn valid(&self) -> bool {
        let ns_ok = match self.op {
            FabricOp::Activate => self.namespace.as_deref().is_some_and(valid_abs_path),
            FabricOp::Revoke => self.namespace.is_none(),
        };
        ns_ok
            && self.uid >= 65_536
            && self.end > 0
            && self.uri.starts_with("spiffe://")
            && !self.uri.contains('\0')
            && self.fabric.as_deref().is_none_or(name)
            && self.kind.as_ref().is_none_or(FabricKind::valid)
            && valid_abs_path(&self.cert_path)
    }
}

/// Structured reply returned by a fabric provider for a single lease generation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FabricReply {
    /// Activation succeeded and is fenced to `generation`.
    Applied {
        /// Confirmed active generation.
        generation: u128,
    },
    /// Active lease for `generation` was torn down and verified gone.
    Revoked {
        /// Confirmed revoked generation.
        generation: u128,
    },
    /// A stale revoke for an older generation was ignored without touching the active lease.
    StaleIgnored {
        /// Stale generation presented by the caller.
        generation: u128,
        /// Currently active generation, if known.
        current: Option<u128>,
    },
    /// The exact generation had already been revoked earlier (idempotent success).
    AlreadyRevoked {
        /// Generation already tombstoned as revoked.
        generation: u128,
    },
    /// The UID/gateway slot is busy with another live or unreconciled generation.
    Busy {
        /// Short diagnostic detail.
        detail: String,
    },
    /// Transport, spawn, timeout, or framing error talking to the provider.
    TransportError {
        /// Diagnostic detail.
        detail: String,
    },
    /// Activation mutated state before failing; caller must revoke before reuse.
    PartialActivation {
        /// Diagnostic detail describing where activation stopped.
        detail: String,
    },
    /// Requested fabric policy or PKey is unknown or unsupported.
    UnsupportedPolicy {
        /// Diagnostic detail naming the unsupported policy.
        detail: String,
    },
}

impl FabricReply {
    /// Whether this reply satisfies `op` for the exact `generation`.
    #[must_use]
    pub const fn is_ok_for(&self, op: FabricOp, generation: u128) -> bool {
        match (op, self) {
            (FabricOp::Activate, Self::Applied { generation: got })
            | (
                FabricOp::Revoke,
                Self::Revoked { generation: got }
                | Self::AlreadyRevoked { generation: got }
                | Self::StaleIgnored {
                    generation: got, ..
                },
            ) => *got == generation,
            (
                FabricOp::Activate,
                Self::Revoked { .. }
                | Self::StaleIgnored { .. }
                | Self::AlreadyRevoked { .. }
                | Self::Busy { .. }
                | Self::TransportError { .. }
                | Self::PartialActivation { .. }
                | Self::UnsupportedPolicy { .. },
            )
            | (
                FabricOp::Revoke,
                Self::Applied { .. }
                | Self::Busy { .. }
                | Self::TransportError { .. }
                | Self::PartialActivation { .. }
                | Self::UnsupportedPolicy { .. },
            ) => false,
        }
    }

    /// Short CLI status word for successful replies.
    #[must_use]
    pub const fn cli_status(&self) -> Option<&'static str> {
        match self {
            Self::Applied { .. } => Some("applied"),
            Self::Revoked { .. } => Some("revoked"),
            Self::StaleIgnored { .. } => Some("stale-ignored"),
            Self::AlreadyRevoked { .. } => Some("already-revoked"),
            Self::Busy { .. }
            | Self::TransportError { .. }
            | Self::PartialActivation { .. }
            | Self::UnsupportedPolicy { .. } => None,
        }
    }
}

/// Offset within a private /16 for one nonoverlapping /30 per identity.
#[must_use]
pub fn network_slot(first: u32, count: u32, uid: u32) -> Option<u32> {
    (first >= 65_536
        && (1..=4096).contains(&count)
        && (first..first.checked_add(count)?).contains(&uid))
    .then(|| 4 * (uid - first))
}

/// Reserve the five-second hook allowance before programming the packet
/// filter. The networking program rejects a lease outside the site window.
#[must_use]
pub fn network_ttl(now_ms: u128, end_s: u64) -> Option<u64> {
    let delta = (u128::from(end_s) * 1000).checked_sub(now_ms)?;
    (5001..=86_400_000)
        .contains(&delta)
        .then(|| (delta - 5000) as u64)
}

/// A protected partition. All paths are local to the execution node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Policy {
    /// Public policy name pinned at admission.
    pub name: String,
    /// The one partition this policy protects.
    pub partition: String,
    /// SPIFFE trust domain.
    pub domain: String,
    /// Administrator-supplied root filesystem.
    pub root: String,
    /// Root-only volatile credential directory on tmpfs.
    pub runtime: String,
    /// Public trust anchor.
    pub ca_cert: String,
    /// Name of a node-local issuer key. Never the key itself.
    pub ca_key: String,
    /// Local OpenSSL executable.
    pub openssl: String,
    /// Hook for the live admission registry and fabric policy.
    pub program: String,
    /// Optional named fabric/PKey policy. No external interfaces by default.
    pub fabric: Option<String>,
    /// First ephemeral uid and gid.
    pub first: u32,
    /// Size of the site's reserved range.
    pub count: u32,
    /// Maximum certificate lifetime and wall-clock lease, seconds.
    pub seconds: u32,
    /// Optional out-of-band credential withdrawal hook.
    #[serde(
        deserialize_with = "crate::format::since_6",
        skip_serializing_if = "crate::format::before_6"
    )]
    pub withdrawal: Option<CredentialWithdrawal>,
}

/// A policy name also forms one component of its workload identity.
#[must_use]
pub fn name(s: &str) -> bool {
    (1..=63).contains(&s.len())
        && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
        && !s.starts_with('-')
        && !s.ends_with('-')
}

impl Policy {
    /// Check bounds at both admission and launch.
    #[must_use]
    pub fn valid(&self) -> bool {
        name(&self.name)
            && !self.partition.is_empty()
            && self.domain.len() <= 253
            && self.domain.split('.').all(name)
            && self.domain.bytes().all(|c| !c.is_ascii_uppercase())
            && self.fabric.as_deref().is_none_or(name)
            && [
                &self.root,
                &self.runtime,
                &self.ca_cert,
                &self.ca_key,
                &self.openssl,
                &self.program,
            ]
            .into_iter()
            .all(|p| valid_abs_path(p))
            && self.first >= 65536
            && (1..=4096).contains(&self.count)
            && self.first.checked_add(self.count).is_some()
            && (1..=86400).contains(&self.seconds)
            && self
                .withdrawal
                .as_ref()
                .is_none_or(CredentialWithdrawal::valid)
    }

    /// Only public names and bounds are visible to clients.
    pub fn redact(&mut self) {
        self.root.clear();
        self.runtime.clear();
        self.ca_cert.clear();
        self.ca_key.clear();
        self.openssl.clear();
        self.program.clear();
        self.first = 0;
        if let Some(withdrawal) = &mut self.withdrawal {
            withdrawal.redact();
        }
    }
}

/// A tag on a stored job must match its configured partition even after
/// reconfiguration. A missing policy is never a fallback to ordinary execution.
///
/// # Errors
/// Returns an error if the partition's policy does not match `tag` or fails validation.
// GUARDRAIL-ALLOW(DESIGN-STRINGLY-ERR): owner=API-DESIGN reason=preserves cross-crate Result<_, &'static str> contract
pub fn selected<'a>(
    policies: &'a [Policy],
    partition: &str,
    tag: Option<&str>,
) -> Result<Option<&'a Policy>, &'static str> {
    let p = policies.iter().find(|p| p.partition == partition);
    if p.map(|p| p.name.as_str()) != tag || p.is_some_and(|p| !p.valid()) {
        return Err("tenant assignment no longer matches the selected partition");
    }
    Ok(p)
}

/// Additional job visibility restriction for protected views. Scope
/// membership and the requested operation are checked separately.
#[must_use]
pub const fn visible(restricted: bool, tagged: bool, owner: u32, caller: u32) -> bool {
    !restricted || tagged && owner == caller
}

/// Whether an access check applies to the live, unexpired generation.
#[must_use]
pub const fn live(expected: u128, presented: u128, now: u64, end: u64, revoked: bool) -> bool {
    expected == presented && !revoked && now < end
}
