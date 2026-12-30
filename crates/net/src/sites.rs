//! Bounded, advisory federation hints. A controller pulls only the other
//! controller's local observation. Each challenge and response is bound to
//! the full roster, source and destination on the existing guest tunnel.
//! Neither message can be interpreted as a login or dispatch permit.

use purr_core::federation::{Policy, valid};
use purr_core::time::Time;
use serde::{Deserialize, Serialize};

use crate::token;

#[cfg(test)]
mod tests;

/// Open a local tunnel endpoint without waiting for a backlogged listener.
/// Callers choose whether to retain nonblocking I/O after connection.
pub fn connect_now(path: &std::path::Path) -> std::io::Result<std::os::unix::net::UnixStream> {
    use rustix::net::{self, AddressFamily, SocketAddrUnix, SocketType};
    #[cfg(target_os = "linux")]
    let fd = net::socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        net::SocketFlags::NONBLOCK | net::SocketFlags::CLOEXEC,
        None,
    )?;
    #[cfg(target_os = "macos")]
    let fd = {
        let fd = net::socket(AddressFamily::UNIX, SocketType::STREAM, None)?;
        rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC)?;
        fd
    };
    let stream = std::os::unix::net::UnixStream::from(fd);
    #[cfg(target_os = "macos")]
    stream.set_nonblocking(true)?;
    net::connect(&stream, &SocketAddrUnix::new(path)?)?;
    Ok(stream)
}

/// Freshness is strict at the upper boundary.
pub const TTL_MS: u64 = 6_000;
/// Tolerated difference between the two controllers' clocks.
pub const SKEW_MS: i64 = 1_000;
/// Maximum number of distinct node profiles in one sample.
pub const SHAPES: usize = 32;
/// Upper bound per profile and tag type.
pub const TAGS: usize = 6;
/// Maximum peer frame body, including the authenticator and encoding overhead.
pub const MAX_REPLY: usize = 32 * 1024;

/// Co-located resources and explicit locality tags. No node names or paths.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Shape {
    /// CPU threads on one node.
    pub cpus: u32,
    /// Configured memory on one node in MiB.
    pub memory_mib: u64,
    /// Configured GPU devices or count-only GPUs on one node.
    pub gpus: u32,
    /// Sorted suffixes of data_TAG features on the node.
    pub datasets: Vec<String>,
    /// Sorted suffixes of fabric_TAG features on the node.
    pub fabrics: Vec<String>,
}

/// Aggregation of identical node profiles.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capacity {
    /// Per-node resources.
    pub shape: Shape,
    /// Number of configured nodes of this shape.
    pub nodes: u32,
    /// Nodes in service with a live daemon connection.
    pub online: u32,
    /// Online nodes without a job allocation.
    pub idle: u32,
}

/// One controller's observation. No foreign samples are re-advertised.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    /// Time the source sampled its scheduler state.
    pub observed: Time,
    /// Scheduler queue entries, one per eligible partition.
    pub queued: u64,
    /// Some profiles, nodes or locality tags exceeded the output bounds.
    pub partial: bool,
    /// Configured profiles and observed availability.
    pub capacity: Vec<Capacity>,
}

impl Summary {
    /// A clock jump or delayed duplicate cannot extend a hint's lifetime.
    /// The monotonic floor includes its age at the first successful receipt.
    pub fn age(&self, now: Time, floor_ms: u64) -> Option<u64> {
        let delta = now.0.checked_sub(self.observed.0)?;
        if now.0 < 0 || self.observed.0 < 0 || delta < -SKEW_MS {
            return None;
        }
        let elapsed = (delta.max(0) as u64).max(floor_ms);
        (elapsed < TTL_MS).then_some(elapsed)
    }

    fn valid(&self) -> bool {
        let good = |tags: &[String]| {
            tags.len() <= TAGS
                && tags.iter().all(|s| valid(s))
                && tags.windows(2).all(|w| w[0] < w[1])
        };
        self.capacity.len() <= SHAPES
            && self.capacity.iter().all(|row| {
                row.nodes > 0
                    && row.idle <= row.online
                    && row.online <= row.nodes
                    && row.shape.cpus != 0
                    && good(&row.shape.datasets)
                    && good(&row.shape.fabrics)
            })
    }
}

/// A site that may have an unexpired hint, even if its last poll failed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Site {
    /// Canonical cluster name from the roster.
    pub name: String,
    /// Success of the last completed exchange, absent before the first poll.
    pub reachable: Option<bool>,
    /// Fresh summary paired with its current age in milliseconds.
    pub sample: Option<(Summary, u64)>,
}

/// The local controller's view returned to a federation client.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Directory {
    /// Cluster that answered.
    pub source: String,
    /// Configured federation membership.
    pub policy: Policy,
    /// Empty when only checking the identity of a destination.
    pub sites: Vec<Site>,
}

/// A one-use challenge from a controller. Its proof is never a client field.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Probe {
    sender: u8,
    at: Time,
    nonce: [u8; 16],
    proof: [u8; 32],
}

impl std::fmt::Debug for Probe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Probe(..)")
    }
}

/// A response on the private peer connection only.
#[derive(Serialize, Deserialize)]
pub struct Signed {
    payload: Vec<u8>,
    proof: [u8; 32],
}

impl Probe {
    /// Create a challenge for one configured peer.
    pub fn new(key: &[u8], roster: &Policy, source: &str, target: &str, at: Time) -> Option<Self> {
        let sender = u8::try_from(roster.sites.iter().position(|s| s == source)?).ok()?;
        let mut nonce = [0; 16];
        purr_sys::os::random(&mut nonce).ok()?;
        let mut probe = Self {
            sender,
            at,
            nonce,
            proof: [0; 32],
        };
        probe.proof = probe.auth(key, roster, target)?;
        Some(probe)
    }

    fn auth(&self, key: &[u8], roster: &Policy, target: &str) -> Option<[u8; 32]> {
        let sender = roster.sites.get(usize::from(self.sender))?;
        if sender == target || !roster.sites.iter().any(|s| s == target) {
            return None;
        }
        let data = (roster, sender, target, self.at, self.nonce);
        let bytes = postcard::to_extend(&data, b"purr/federation/pull/v1\0".to_vec()).ok()?;
        Some(token::hmac(key, &bytes))
    }

    fn signature(&self, key: &[u8], payload: &[u8]) -> [u8; 32] {
        let mut message = b"purr/federation/sample/v1\0".to_vec();
        message.extend_from_slice(&self.proof);
        message.extend_from_slice(payload);
        token::hmac(key, &message)
    }

    /// Only authenticated, current requests can fetch this controller's own sample.
    pub fn answer(
        &self,
        key: &[u8],
        roster: &Policy,
        target: &str,
        now: Time,
        local: &Summary,
    ) -> Option<Signed> {
        let age = now.0.checked_sub(self.at.0)?;
        if !(-SKEW_MS..=2 * SKEW_MS).contains(&age)
            || !token::same(&self.auth(key, roster, target)?, &self.proof)
        {
            return None;
        }
        local.age(now, 0)?;
        let payload = crate::wire::to_vec_within(local, MAX_REPLY).ok()?;
        let proof = self.signature(key, &payload);
        (payload.len() + 40 <= MAX_REPLY).then_some(Signed { payload, proof })
    }

    /// Verify the exact in-flight challenge before decoding any summary fields.
    pub fn verify(&self, key: &[u8], bytes: &[u8], now: Time) -> Option<(Summary, u64)> {
        if bytes.len() > MAX_REPLY {
            return None;
        }
        let (signed, rest) = postcard::take_from_bytes::<Signed>(bytes).ok()?;
        if !rest.is_empty() || !token::same(&self.signature(key, &signed.payload), &signed.proof) {
            return None;
        }
        let (summary, rest) = postcard::take_from_bytes::<Summary>(&signed.payload).ok()?;
        let age = summary.age(now, 0)?;
        (rest.is_empty() && summary.valid()).then_some((summary, age))
    }
}
