//! Site policy for ephemeral workload identities. No signing material is
//! stored in controller events, job records, or public configuration views.

use serde::{Deserialize, Serialize};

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
        let path = |s: &str| {
            s.starts_with('/')
                && s.len() > 1
                && !s.contains('\0')
                && !s.split('/').any(|s| s == "..")
        };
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
            .all(|p| path(p))
            && self.first >= 65536
            && (1..=4096).contains(&self.count)
            && self.first.checked_add(self.count).is_some()
            && (1..=86400).contains(&self.seconds)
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
