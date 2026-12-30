//! Replicated WAL frame envelope, quorum commit gate, and standby truncation floor (`T5.1.2`).
//!
//! Opt-in HA primitives: single-node controllers keep the existing WAL path untouched.
//! All frame integrity checks use CRC-32C with strict `(epoch, term_index)` monotonicity.

use std::collections::BTreeMap;
use std::fmt;

/// Magic prefix identifying a replicated HA WAL envelope (`"PHAW"`).
pub const HA_WAL_MAGIC: [u8; 4] = *b"PHAW";

/// Fixed binary header size of an [`HaWalEnvelope`]: magic(4) + epoch(8) + term_index(8)
/// + seq(8) + len(4) + crc32c(4).
pub const HA_WAL_HEADER: usize = 36;

/// One replicated WAL entry carrying leader epoch and monotonic term index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HaWalEnvelope {
    /// Leader election epoch (`>= 1` in HA mode; `0` reserved for non-HA).
    pub epoch: u64,
    /// Monotonic index within `epoch`.
    pub term_index: u64,
    /// Global log ticket sequence number.
    pub seq: u64,
    /// Opaque WAL frame payload bytes.
    pub payload: Vec<u8>,
}

/// Reason a replicated WAL frame or ack was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum HaWalError {
    /// Frame shorter than [`HA_WAL_HEADER`] or truncated payload.
    Truncated,
    /// Leading magic bytes did not match [`HA_WAL_MAGIC`].
    BadMagic,
    /// Header/payload CRC-32C mismatch.
    BadChecksum,
    /// Frame came from a strictly older leader epoch.
    StaleEpoch {
        /// Incoming frame epoch.
        got: u64,
        /// Highest accepted epoch.
        observed: u64,
    },
    /// Frame `(epoch, term_index)` did not strictly advance the cursor.
    NonMonotonic {
        /// Incoming `(epoch, term_index)`.
        got: (u64, u64),
        /// Previous `(epoch, term_index)`.
        prev: (u64, u64),
    },
}

impl fmt::Display for HaWalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => f.write_str("truncated HA WAL envelope"),
            Self::BadMagic => f.write_str("bad HA WAL magic"),
            Self::BadChecksum => f.write_str("HA WAL checksum mismatch"),
            Self::StaleEpoch { got, observed } => {
                write!(f, "stale HA WAL epoch {got} < observed {observed}")
            }
            Self::NonMonotonic { got, prev } => {
                write!(f, "non-monotonic HA WAL position {got:?} <= {prev:?}")
            }
        }
    }
}

impl std::error::Error for HaWalError {}

impl HaWalEnvelope {
    /// Encode this envelope into a self-contained checksummed byte frame.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        const MAX_PREALLOC: usize = 64 << 20;
        let payload_len = u32::try_from(self.payload.len()).unwrap_or(u32::MAX);
        let cap = HA_WAL_HEADER + self.payload.len().min(MAX_PREALLOC);
        let mut out = Vec::with_capacity(cap);
        out.extend_from_slice(&HA_WAL_MAGIC);
        out.extend_from_slice(&self.epoch.to_le_bytes());
        out.extend_from_slice(&self.term_index.to_le_bytes());
        out.extend_from_slice(&self.seq.to_le_bytes());
        out.extend_from_slice(&payload_len.to_le_bytes());
        let crc = frame_crc(&out[..32], &self.payload);
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&self.payload);
        out
    }

    /// Decode and verify an encoded frame.
    ///
    /// # Errors
    ///
    /// Returns [`HaWalError`] if `bytes` is truncated, carries invalid magic, or fails CRC-32C verification.
    pub fn decode(bytes: &[u8]) -> Result<Self, HaWalError> {
        if bytes.len() < HA_WAL_HEADER {
            return Err(HaWalError::Truncated);
        }
        if bytes[..4] != HA_WAL_MAGIC {
            return Err(HaWalError::BadMagic);
        }
        let epoch = u64_le(&bytes[4..12])?;
        let term_index = u64_le(&bytes[12..20])?;
        let seq = u64_le(&bytes[20..28])?;
        let len = u32_le(&bytes[28..32])? as usize;
        let stored_crc = u32_le(&bytes[32..36])?;
        let end = HA_WAL_HEADER
            .checked_add(len)
            .ok_or(HaWalError::Truncated)?;
        if bytes.len() != end {
            return Err(HaWalError::Truncated);
        }
        let payload = &bytes[HA_WAL_HEADER..end];
        if frame_crc(&bytes[..32], payload) != stored_crc {
            return Err(HaWalError::BadChecksum);
        }
        Ok(Self {
            epoch,
            term_index,
            seq,
            payload: payload.to_vec(),
        })
    }
}

fn frame_crc(head: &[u8], payload: &[u8]) -> u32 {
    let c = crc32c::crc32c(head);
    crc32c::crc32c_append(c, payload)
}

fn u64_le(s: &[u8]) -> Result<u64, HaWalError> {
    <[u8; 8]>::try_from(s)
        .map(u64::from_le_bytes)
        .map_err(|_| HaWalError::Truncated)
}

fn u32_le(s: &[u8]) -> Result<u32, HaWalError> {
    <[u8; 4]>::try_from(s)
        .map(u32::from_le_bytes)
        .map_err(|_| HaWalError::Truncated)
}

/// Validates incoming replicated frames against monotonic `(epoch, term_index)`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EpochCursor {
    /// Highest accepted leader epoch.
    pub epoch: u64,
    /// Highest accepted term index within `epoch`.
    pub term_index: u64,
}

impl EpochCursor {
    /// Validate and advance the cursor for `env`.
    ///
    /// # Errors
    ///
    /// Returns [`HaWalError::StaleEpoch`] if `env.epoch` regressed or
    /// [`HaWalError::NonMonotonic`] if `(epoch, term_index)` did not strictly advance.
    pub fn accept(&mut self, env: &HaWalEnvelope) -> Result<(), HaWalError> {
        if env.epoch < self.epoch {
            return Err(HaWalError::StaleEpoch {
                got: env.epoch,
                observed: self.epoch,
            });
        }
        let next = (env.epoch, env.term_index);
        let prev = (self.epoch, self.term_index);
        if next <= prev {
            return Err(HaWalError::NonMonotonic { got: next, prev });
        }
        self.epoch = env.epoch;
        self.term_index = env.term_index;
        Ok(())
    }
}

/// Quorum commit gate and standby WAL truncation floor tracker (`T5.1.2.2`, `T5.1.2.3`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuorumTracker {
    /// Total voting replicas (including leader).
    pub voters: usize,
    /// Highest durable sequence acknowledged per replica id.
    acked: BTreeMap<String, u64>,
    /// Last snapshot sequence known durable on the leader.
    snapshot_seq: u64,
}

impl QuorumTracker {
    /// Create a tracker for `voters` voting replicas.
    #[must_use]
    pub fn new(voters: usize) -> Self {
        Self {
            voters: voters.max(1),
            acked: BTreeMap::new(),
            snapshot_seq: 0,
        }
    }

    /// Record a durable acknowledgement from `node` at `seq` (monotonic).
    pub fn record_ack(&mut self, node: impl Into<String>, seq: u64) {
        let entry = self.acked.entry(node.into()).or_insert(0);
        if seq > *entry {
            *entry = seq;
        }
    }

    /// Record a leader snapshot at `seq`.
    pub const fn note_snapshot(&mut self, seq: u64) {
        if seq > self.snapshot_seq {
            self.snapshot_seq = seq;
        }
    }

    /// Highest sequence durable on a strict majority (`> voters / 2`) of voters.
    #[must_use]
    pub fn committed_seq(&self) -> u64 {
        let needed = self.voters / 2 + 1;
        if self.acked.len() < needed {
            return 0;
        }
        let mut seqs: Vec<u64> = self.acked.values().copied().collect();
        seqs.sort_unstable_by(|a, b| b.cmp(a));
        seqs.get(needed - 1).copied().unwrap_or(0)
    }

    /// Safe WAL truncation floor: never truncate past what the lagging replica still needs
    /// or past the latest snapshot.
    #[must_use]
    pub fn truncation_floor(&self) -> u64 {
        let min_replica = self.acked.values().copied().min().unwrap_or(0);
        self.snapshot_seq.min(min_replica)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope_round_trip_and_corruption_rejection() {
        let env = HaWalEnvelope {
            epoch: 3,
            term_index: 42,
            seq: 100,
            payload: b"commit-event".to_vec(),
        };
        let mut wire = env.encode();
        assert_eq!(HaWalEnvelope::decode(&wire), Ok(env));

        // Flip one payload byte -> checksum mismatch.
        let last = wire.len() - 1;
        wire[last] ^= 0x01;
        assert_eq!(HaWalEnvelope::decode(&wire), Err(HaWalError::BadChecksum));

        // Truncated header.
        assert_eq!(
            HaWalEnvelope::decode(&wire[..10]),
            Err(HaWalError::Truncated)
        );
    }

    #[test]
    fn cursor_rejects_stale_and_reordered_frames() {
        let mut cursor = EpochCursor::default();
        let e1 = HaWalEnvelope {
            epoch: 2,
            term_index: 1,
            seq: 1,
            payload: Vec::new(),
        };
        assert!(cursor.accept(&e1).is_ok());
        assert_eq!(
            cursor.accept(&e1),
            Err(HaWalError::NonMonotonic {
                got: (2, 1),
                prev: (2, 1)
            })
        );
        let stale = HaWalEnvelope {
            epoch: 1,
            term_index: 99,
            seq: 2,
            payload: Vec::new(),
        };
        assert_eq!(
            cursor.accept(&stale),
            Err(HaWalError::StaleEpoch {
                got: 1,
                observed: 2
            })
        );
    }

    #[test]
    fn quorum_commit_and_truncation_floor() {
        let mut q = QuorumTracker::new(3);
        q.record_ack("n1", 10);
        assert_eq!(q.committed_seq(), 0);
        q.record_ack("n2", 8);
        assert_eq!(q.committed_seq(), 8);
        q.record_ack("n3", 5);
        assert_eq!(q.committed_seq(), 8);
        q.note_snapshot(7);
        // Lagging n3 at 5 holds truncation floor below snapshot 7.
        assert_eq!(q.truncation_floor(), 5);
        q.record_ack("n3", 9);
        assert_eq!(q.truncation_floor(), 7);
    }
}
