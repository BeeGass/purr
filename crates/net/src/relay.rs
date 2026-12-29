//! A peer can deliver data for an already authorized run. It cannot choose
//! a rank, redirect a launch, supply a script or change credentials.

use purr_core::ids::Run;
use purr_core::msg::{Launch, RunInfo};
use sha2::{Digest, Sha256};
use std::sync::Arc;

/// Leave framing room under the daemon's eight-MiB caller limit.
pub const MAX: usize = 7 << 20;

/// A checksum of the exact common payload as seen on the control channel.
#[must_use]
pub fn digest(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

/// Fallback to an ordinary direct launch if this cannot be relayed.
#[must_use]
pub fn material(launch: &Launch) -> Option<Vec<u8>> {
    let data = postcard::to_stdvec(&(&launch.info, &launch.env)).ok()?;
    (data.len() <= MAX).then_some(data)
}

/// Verify before decoding. Require the receiver's local name in both the
/// peer list and the allocation at the rank set by the controller.
pub fn receive(
    bytes: &[u8],
    expected: &[u8; 32],
    run: Run,
    rank: u32,
    name: &str,
) -> Option<Launch> {
    if rank == 0 || bytes.len() > MAX || digest(bytes) != *expected {
        return None;
    }
    let (info, env): (Arc<RunInfo>, Vec<u8>) = postcard::from_bytes(bytes).ok()?;
    let peer = info.peers.get(rank as usize)?;
    if info.run != run
        || peer.name != name
        || info.alloc.nodes.get(rank as usize)?.node != peer.node
    {
        return None;
    }
    Some(Launch {
        info,
        rank,
        script: None,
        env,
    })
}
