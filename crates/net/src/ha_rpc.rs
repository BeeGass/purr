//! Authenticated HA WAL replication RPC framing (`T5.1.2.4`).
//!
//! Carries `AppendEntries`, `AppendAck`, and chunked `InstallSnapshot` frames
//! over existing streams with strict size caps and SHA-256 keyed MAC verification
//! (zero external dependencies beyond workspace `sha2` and `postcard`).

use std::fmt;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Maximum replication RPC payload bytes accepted on the wire (16 MiB).
pub const MAX_HA_RPC_BYTES: usize = 16 << 20;

/// Maximum single snapshot chunk size (4 MiB).
pub const MAX_SNAPSHOT_CHUNK: usize = 4 << 20;

/// Magic header tagging an HA replication RPC frame (`"PHAR"`).
pub const HA_RPC_MAGIC: [u8; 4] = *b"PHAR";

/// Header length: magic(4) + body_len(4) + tag(32).
pub const HA_RPC_HEADER: usize = 40;

/// HA replication protocol messages exchanged between leader and followers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HaRpc {
    /// Leader appends one envelope payload at `(epoch, term_index, seq)`.
    AppendEntries {
        /// Leader election epoch.
        epoch: u64,
        /// Monotonic index within `epoch`.
        term_index: u64,
        /// Global log sequence number.
        seq: u64,
        /// Leader commit watermark.
        leader_commit: u64,
        /// Checksummed WAL payload bytes.
        payload: Vec<u8>,
    },
    /// Follower acknowledges durability (or requests catch-up on mismatch).
    AppendAck {
        /// Follower's epoch after handling the RPC.
        epoch: u64,
        /// Follower id.
        follower: String,
        /// Highest durable sequence matched on follower.
        matched_seq: u64,
        /// True when accepted and durably synced.
        success: bool,
    },
    /// Leader streams a Format-7 snapshot chunk to a lagging follower.
    InstallSnapshot {
        /// Leader election epoch.
        epoch: u64,
        /// Snapshot logical sequence cut.
        snapshot_seq: u64,
        /// Byte offset of `data`.
        offset: u64,
        /// True on final chunk.
        done: bool,
        /// Chunk bytes (`<= MAX_SNAPSHOT_CHUNK`).
        data: Vec<u8>,
    },
}

/// Error returned when decoding or authenticating an [`HaRpc`] frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum HaRpcError {
    /// Frame header or body was truncated.
    Truncated,
    /// Leading magic did not match [`HA_RPC_MAGIC`].
    BadMagic,
    /// Frame exceeded [`MAX_HA_RPC_BYTES`] or chunk exceeded [`MAX_SNAPSHOT_CHUNK`].
    TooLarge(usize),
    /// Keyed authentication tag did not verify.
    Unauthorized,
    /// Postcard body failed to decode.
    Malformed,
}

impl fmt::Display for HaRpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => f.write_str("truncated HA RPC frame"),
            Self::BadMagic => f.write_str("bad HA RPC magic"),
            Self::TooLarge(n) => write!(f, "HA RPC frame too large ({n} bytes)"),
            Self::Unauthorized => f.write_str("HA RPC authentication failed"),
            Self::Malformed => f.write_str("malformed HA RPC body"),
        }
    }
}

impl std::error::Error for HaRpcError {}

fn compute_tag(key: &[u8], body: &[u8]) -> [u8; 32] {
    let mut inner = Sha256::new();
    inner.update(b"purr-ha-rpc-v1\0");
    inner.update((key.len() as u64).to_le_bytes());
    inner.update(key);
    inner.update((body.len() as u64).to_le_bytes());
    inner.update(body);
    inner.finalize().into()
}

fn ct_eq(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0_u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Encode and authenticate one [`HaRpc`] message into `out`.
///
/// # Errors
///
/// Returns [`HaRpcError::TooLarge`] if the snapshot chunk or serialized frame exceeds size caps,
/// or [`HaRpcError::Malformed`] if serialization fails.
pub fn encode_frame(msg: &HaRpc, key: &[u8], out: &mut Vec<u8>) -> Result<(), HaRpcError> {
    if let HaRpc::InstallSnapshot { data, .. } = msg
        && data.len() > MAX_SNAPSHOT_CHUNK
    {
        return Err(HaRpcError::TooLarge(data.len()));
    }
    let body = crate::to_vec_within(msg, MAX_HA_RPC_BYTES).map_err(|e| match e {
        crate::WireError::TooLong(_) => HaRpcError::TooLarge(MAX_HA_RPC_BYTES + 1),
        _ => HaRpcError::Malformed,
    })?;
    if body.len() > MAX_HA_RPC_BYTES {
        return Err(HaRpcError::TooLarge(body.len()));
    }
    let tag = compute_tag(key, &body);
    let len = u32::try_from(body.len()).map_err(|_| HaRpcError::TooLarge(body.len()))?;
    out.clear();
    out.reserve(HA_RPC_HEADER + body.len());
    out.extend_from_slice(&HA_RPC_MAGIC);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&tag);
    out.extend_from_slice(&body);
    Ok(())
}

/// Verify magic, size bound, MAC tag, and decode one [`HaRpc`] frame.
///
/// # Errors
///
/// Returns [`HaRpcError`] if the frame is truncated, carries bad magic, exceeds
/// `MAX_HA_RPC_BYTES`, fails MAC authentication, or fails deserialization.
pub fn decode_frame(frame: &[u8], key: &[u8]) -> Result<HaRpc, HaRpcError> {
    if frame.len() < HA_RPC_HEADER {
        return Err(HaRpcError::Truncated);
    }
    if frame[..4] != HA_RPC_MAGIC {
        return Err(HaRpcError::BadMagic);
    }
    let len_bytes: [u8; 4] = frame[4..8].try_into().map_err(|_| HaRpcError::Truncated)?;
    let body_len = u32::from_le_bytes(len_bytes) as usize;
    if body_len > MAX_HA_RPC_BYTES {
        return Err(HaRpcError::TooLarge(body_len));
    }
    let end = HA_RPC_HEADER
        .checked_add(body_len)
        .ok_or(HaRpcError::TooLarge(body_len))?;
    if frame.len() != end {
        return Err(HaRpcError::Truncated);
    }
    let stored_tag: [u8; 32] = frame[8..40].try_into().map_err(|_| HaRpcError::Truncated)?;
    let body = &frame[HA_RPC_HEADER..end];
    if !ct_eq(&compute_tag(key, body), &stored_tag) {
        return Err(HaRpcError::Unauthorized);
    }
    let (msg, rest): (HaRpc, &[u8]) =
        postcard::take_from_bytes(body).map_err(|_| HaRpcError::Malformed)?;
    if !rest.is_empty() {
        return Err(HaRpcError::Malformed);
    }
    if let HaRpc::InstallSnapshot { ref data, .. } = msg
        && data.len() > MAX_SNAPSHOT_CHUNK
    {
        return Err(HaRpcError::TooLarge(data.len()));
    }
    Ok(msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ha_rpc_round_trip_and_negative_checks() {
        let key = b"cluster-ha-psk-0123456789";
        let msg = HaRpc::AppendEntries {
            epoch: 2,
            term_index: 7,
            seq: 42,
            leader_commit: 40,
            payload: b"wal-bytes".to_vec(),
        };
        let mut buf = Vec::new();
        assert!(encode_frame(&msg, key, &mut buf).is_ok());
        assert_eq!(decode_frame(&buf, key), Ok(msg));

        // Wrong key rejected.
        assert_eq!(
            decode_frame(&buf, b"wrong-key"),
            Err(HaRpcError::Unauthorized)
        );

        // Tampered payload rejected.
        let mut bad = buf.clone();
        if let Some(last) = bad.last_mut() {
            *last ^= 0x80;
        }
        assert_eq!(decode_frame(&bad, key), Err(HaRpcError::Unauthorized));

        // Oversized snapshot chunk rejected.
        let huge = HaRpc::InstallSnapshot {
            epoch: 2,
            snapshot_seq: 10,
            offset: 0,
            done: true,
            data: vec![0_u8; MAX_SNAPSHOT_CHUNK + 1],
        };
        assert!(matches!(
            encode_frame(&huge, key, &mut buf),
            Err(HaRpcError::TooLarge(_))
        ));
    }
}
