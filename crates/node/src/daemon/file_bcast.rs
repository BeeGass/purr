//! Bounded LZ4 block decoding helpers for file broadcast (`sbcast` / `srun --bcast`).
//!
//! Enforces a strict [`MAX_LZ4_CHUNK`] uncompressed limit and exact length equality so
//! malformed or hostile `ToStep::StdinLz4` frames are rejected cleanly before reaching
//! the user-owned file writer process.

use std::fmt;

use purr_net::lz4::{self, Lz4Error};

/// Maximum uncompressed byte length accepted for a single `ToStep::StdinLz4` chunk (4 MiB).
pub(crate) const MAX_LZ4_CHUNK: usize = 4 << 20;

/// Failure returned when decoding an incoming `ToStep::StdinLz4` broadcast chunk.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DecodeError {
    /// Declared `raw_len` exceeded [`MAX_LZ4_CHUNK`].
    TooLarge {
        /// Uncompressed byte length announced by the sender.
        requested: usize,
        /// Hard limit enforced by the node.
        limit: usize,
    },
    /// Underlying LZ4 block decoder rejected the compressed payload.
    Decompress(Lz4Error),
    /// Decompressed byte length did not match the announced `raw_len`.
    LengthMismatch {
        /// Expected byte count announced by the sender.
        expected: usize,
        /// Actual byte count emitted by the LZ4 decoder.
        actual: usize,
    },
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge { requested, limit } => {
                write!(f, "chunk size {requested} exceeds limit {limit}")
            }
            Self::Decompress(err) => write!(f, "{err}"),
            Self::LengthMismatch { expected, actual } => {
                write!(f, "decoded {actual} bytes, expected {expected}")
            }
        }
    }
}

impl std::error::Error for DecodeError {}

/// Decodes one `ToStep::StdinLz4` chunk within [`MAX_LZ4_CHUNK`] and verifies its exact
/// uncompressed byte length.
pub(crate) fn decode_lz4_chunk(raw_len: u32, data: &[u8]) -> Result<Vec<u8>, DecodeError> {
    let expected = usize::try_from(raw_len).map_err(|_| DecodeError::TooLarge {
        requested: usize::MAX,
        limit: MAX_LZ4_CHUNK,
    })?;
    if expected > MAX_LZ4_CHUNK {
        return Err(DecodeError::TooLarge {
            requested: expected,
            limit: MAX_LZ4_CHUNK,
        });
    }
    let decoded = lz4::decompress_block(data, expected).map_err(DecodeError::Decompress)?;
    if decoded.len() != expected {
        return Err(DecodeError::LengthMismatch {
            expected,
            actual: decoded.len(),
        });
    }
    Ok(decoded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use purr_net::lz4;

    #[test]
    fn decodes_valid_chunks_and_rejects_malformed_ones() {
        let payload = vec![0x42_u8; 64 << 10];
        let compressed = lz4::compress_block(&payload);
        assert_eq!(
            decode_lz4_chunk(payload.len() as u32, &compressed),
            Ok(payload)
        );

        let pattern: Vec<u8> = [0xAA_u8, 0xBB, 0xCC]
            .into_iter()
            .cycle()
            .take(16_384)
            .collect();
        let compressed_pat = lz4::compress_block(&pattern);
        assert_eq!(
            decode_lz4_chunk(pattern.len() as u32, &compressed_pat),
            Ok(pattern)
        );

        assert_eq!(decode_lz4_chunk(0, &[]), Ok(Vec::new()));
        assert_eq!(
            decode_lz4_chunk((MAX_LZ4_CHUNK as u32) + 1, &[]),
            Err(DecodeError::TooLarge {
                requested: MAX_LZ4_CHUNK + 1,
                limit: MAX_LZ4_CHUNK,
            })
        );
        assert_eq!(
            decode_lz4_chunk(128, &compressed),
            Err(DecodeError::Decompress(Lz4Error::OutputTooLarge))
        );
        assert_eq!(
            decode_lz4_chunk(64, &[0x10]),
            Err(DecodeError::Decompress(Lz4Error::TruncatedInput))
        );
        assert_eq!(
            decode_lz4_chunk(32, &[]),
            Err(DecodeError::LengthMismatch {
                expected: 32,
                actual: 0,
            })
        );
    }
}
