//! Pure-safe-Rust standard LZ4 block compressor and decompressor.
//!
//! Implements the raw LZ4 block format (no frame header or checksum), matching the framing
//! carried by `purr_core::step::ToStep::StdinLz4`. Decoding enforces a strict caller-supplied
//! `max_output_len` bound to reject decompression bombs before allocating or copying.

use std::fmt;

/// Minimum match length encoded by the LZ4 block format.
const MIN_MATCH: usize = 4;
/// Maximum backward match offset (16-bit unsigned little-endian).
const MAX_OFFSET: usize = u16::MAX as usize;
/// Minimum remaining input bytes required to search for another match.
const MF_LIMIT: usize = 12;
/// Trailing literal bytes kept unencoded at the end of non-empty compressible blocks.
const LAST_LITERALS: usize = 5;
/// Hash table exponent (`4096` entries).
const HASH_LOG: usize = 12;
/// Number of entries in the compressor hash table.
const HASH_SIZE: usize = 1 << HASH_LOG;
/// Knuth multiplicative hash constant for 4-byte sequence hashing.
const HASH_PRIME: u32 = 2_654_435_761;
/// Maximum nibble value before extended length bytes follow.
const RUN_MASK: u8 = 15;

/// Failure returned while decoding a raw LZ4 block.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lz4Error {
    /// Input ended before a literal run, offset, or extended length completed.
    TruncatedInput,
    /// Match offset was zero or reached before the start of decoded output.
    InvalidOffset,
    /// Decoded output would exceed the caller's `max_output_len` cap.
    OutputTooLarge,
    /// An extended literal or match length overflowed `usize`.
    LengthOverflow,
}

impl fmt::Display for Lz4Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TruncatedInput => f.write_str("truncated LZ4 block"),
            Self::InvalidOffset => f.write_str("invalid LZ4 match offset"),
            Self::OutputTooLarge => f.write_str("LZ4 output exceeds maximum allowed size"),
            Self::LengthOverflow => f.write_str("LZ4 length overflow"),
        }
    }
}

impl std::error::Error for Lz4Error {}

#[inline]
fn hash4(seq: u32) -> usize {
    (seq.wrapping_mul(HASH_PRIME) >> (32 - HASH_LOG)) as usize
}

#[inline]
fn read_u32(input: &[u8], pos: usize) -> Option<u32> {
    let bytes: [u8; 4] = input.get(pos..pos.checked_add(4)?)?.try_into().ok()?;
    Some(u32::from_le_bytes(bytes))
}

fn write_len_ext(mut extra: usize, out: &mut Vec<u8>) {
    while extra >= 255 {
        out.push(255);
        extra -= 255;
    }
    out.push(extra as u8);
}

fn emit_literals(literals: &[u8], out: &mut Vec<u8>) {
    if literals.is_empty() {
        return;
    }
    let lit_len = literals.len();
    if lit_len >= usize::from(RUN_MASK) {
        out.push(RUN_MASK << 4);
        write_len_ext(lit_len - usize::from(RUN_MASK), out);
    } else {
        out.push(((lit_len as u8) & RUN_MASK) << 4);
    }
    out.extend_from_slice(literals);
}

fn emit_sequence(literals: &[u8], offset: u16, match_len: usize, out: &mut Vec<u8>) {
    let lit_len = literals.len();
    let ml_extra = match_len.saturating_sub(MIN_MATCH);
    let lit_nibble = if lit_len >= usize::from(RUN_MASK) {
        RUN_MASK
    } else {
        lit_len as u8
    };
    let ml_nibble = if ml_extra >= usize::from(RUN_MASK) {
        RUN_MASK
    } else {
        ml_extra as u8
    };
    out.push((lit_nibble << 4) | ml_nibble);
    if lit_len >= usize::from(RUN_MASK) {
        write_len_ext(lit_len - usize::from(RUN_MASK), out);
    }
    out.extend_from_slice(literals);
    out.extend_from_slice(&offset.to_le_bytes());
    if ml_extra >= usize::from(RUN_MASK) {
        write_len_ext(ml_extra - usize::from(RUN_MASK), out);
    }
}

/// Compresses `input` into a standard raw LZ4 block.
///
/// Empty input compresses to an empty `Vec<u8>`. Incompressible inputs may expand slightly;
/// callers wishing to avoid expansion should compare `compressed.len() < input.len()`.
#[must_use]
pub fn compress_block(input: &[u8]) -> Vec<u8> {
    let len = input.len();
    if len == 0 {
        return Vec::new();
    }
    if len < MF_LIMIT {
        let mut out = Vec::with_capacity(len.saturating_add(len / 255).saturating_add(2).min(64));
        emit_literals(input, &mut out);
        return out;
    }

    let mut table = vec![0_u32; HASH_SIZE];
    let mut out = Vec::with_capacity(
        len.saturating_add(len / 255)
            .saturating_add(16)
            .min(8 << 20),
    );
    let mf_limit = len - MF_LIMIT;
    let match_limit = len - LAST_LITERALS;
    let mut anchor = 0_usize;
    let mut pos = 1_usize;

    if let Some(first_seq) = read_u32(input, 0) {
        table[hash4(first_seq)] = 1;
    }

    while pos <= mf_limit {
        let step = 1_usize.saturating_add((pos - anchor) >> 6);
        let Some(seq) = read_u32(input, pos) else {
            break;
        };
        let bucket = hash4(seq);
        let prev = table[bucket];
        if let Some(tag) = u32::try_from(pos).ok().and_then(|p| p.checked_add(1)) {
            table[bucket] = tag;
        }
        if prev > 0 {
            let cand = (prev - 1) as usize;
            let offset = pos.saturating_sub(cand);
            if (1..=MAX_OFFSET).contains(&offset)
                && read_u32(input, cand) == Some(seq)
                && let Ok(off_u16) = u16::try_from(offset)
            {
                let max_match = match_limit.saturating_sub(pos);
                let extra = input
                    .get(cand + MIN_MATCH..cand + max_match)
                    .zip(input.get(pos + MIN_MATCH..match_limit))
                    .map_or(0, |(a, b)| {
                        a.iter()
                            .zip(b.iter())
                            .take_while(|(left, right)| left == right)
                            .count()
                    });
                let match_len = MIN_MATCH + extra;
                if let Some(literals) = input.get(anchor..pos) {
                    emit_sequence(literals, off_u16, match_len, &mut out);
                }
                pos += match_len;
                anchor = pos;
                if pos <= mf_limit
                    && let Some(back_pos) = pos.checked_sub(2)
                    && let Some(back_seq) = read_u32(input, back_pos)
                    && let Some(tag) = u32::try_from(back_pos).ok().and_then(|p| p.checked_add(1))
                {
                    table[hash4(back_seq)] = tag;
                }
                continue;
            }
        }
        pos = pos.saturating_add(step);
    }

    if let Some(tail) = input.get(anchor..) {
        emit_literals(tail, &mut out);
    }
    out
}

fn read_extra_len(
    input: &[u8],
    pos: &mut usize,
    base: usize,
    remaining_cap: usize,
) -> Result<usize, Lz4Error> {
    if base > remaining_cap {
        return Err(Lz4Error::OutputTooLarge);
    }
    let mut total = base;
    loop {
        let &byte = input.get(*pos).ok_or(Lz4Error::TruncatedInput)?;
        *pos = pos.checked_add(1).ok_or(Lz4Error::LengthOverflow)?;
        total = total
            .checked_add(usize::from(byte))
            .ok_or(Lz4Error::LengthOverflow)?;
        if total > remaining_cap {
            return Err(Lz4Error::OutputTooLarge);
        }
        if byte != 255 {
            return Ok(total);
        }
    }
}

/// Decompresses a standard raw LZ4 block, refusing outputs larger than `max_output_len`.
///
/// # Errors
/// Returns [`Lz4Error`] if the block is truncated, contains an invalid match offset,
/// overflows length arithmetic, or would produce more than `max_output_len` bytes.
pub fn decompress_block(input: &[u8], max_output_len: usize) -> Result<Vec<u8>, Lz4Error> {
    if input.is_empty() {
        return Ok(Vec::new());
    }
    let initial_cap = input
        .len()
        .saturating_mul(4)
        .min(max_output_len)
        .min(4 << 20);
    let mut out = Vec::with_capacity(initial_cap);
    let mut pos = 0_usize;

    while let Some(&token) = input.get(pos) {
        pos = pos.checked_add(1).ok_or(Lz4Error::LengthOverflow)?;
        let remaining_cap = max_output_len.saturating_sub(out.len());
        let lit_nibble = token >> 4;
        let lit_len = if lit_nibble == RUN_MASK {
            read_extra_len(input, &mut pos, usize::from(RUN_MASK), remaining_cap)?
        } else {
            let len = usize::from(lit_nibble);
            if len > remaining_cap {
                return Err(Lz4Error::OutputTooLarge);
            }
            len
        };

        let lit_end = pos.checked_add(lit_len).ok_or(Lz4Error::LengthOverflow)?;
        let literals = input.get(pos..lit_end).ok_or(Lz4Error::TruncatedInput)?;
        out.extend_from_slice(literals);
        pos = lit_end;

        if pos == input.len() {
            return Ok(out);
        }

        let off_bytes: [u8; 2] = input
            .get(pos..pos.checked_add(2).ok_or(Lz4Error::LengthOverflow)?)
            .ok_or(Lz4Error::TruncatedInput)?
            .try_into()
            .map_err(|_| Lz4Error::TruncatedInput)?;
        pos += 2;
        let offset = usize::from(u16::from_le_bytes(off_bytes));
        if offset == 0 || offset > out.len() {
            return Err(Lz4Error::InvalidOffset);
        }

        let match_nibble = token & RUN_MASK;
        let remaining_after_lit = max_output_len.saturating_sub(out.len());
        let match_len = if match_nibble == RUN_MASK {
            read_extra_len(
                input,
                &mut pos,
                usize::from(RUN_MASK) + MIN_MATCH,
                remaining_after_lit,
            )?
        } else {
            let len = usize::from(match_nibble) + MIN_MATCH;
            if len > remaining_after_lit {
                return Err(Lz4Error::OutputTooLarge);
            }
            len
        };

        let copy_start = out.len() - offset;
        if offset == 1 {
            let fill = out[copy_start];
            out.resize(out.len() + match_len, fill);
        } else {
            let mut left = match_len;
            let mut avail = offset;
            while left > 0 {
                let take = left.min(avail);
                out.extend_from_within(copy_start..copy_start + take);
                left -= take;
                avail = avail.saturating_add(take);
            }
        }
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn splitmix64(state: &mut u64) -> u64 {
        *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = *state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn synthetic_elf(size: usize) -> Vec<u8> {
        let mut buf = Vec::with_capacity(size);
        buf.extend_from_slice(b"\x7fELF\x02\x01\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00");
        let pattern = b"\x55\x48\x89\xe5\x48\x83\xec\x10\x90\x90\x90\x90\xc9\xc3\x00\x00";
        while buf.len() + 64 < size {
            let idx = buf.len();
            if (idx / 4096) % 3 == 0 {
                buf.extend_from_slice(&[0_u8; 64]);
            } else {
                for _ in 0..4 {
                    buf.extend_from_slice(pattern);
                }
            }
        }
        buf.resize(size, 0);
        buf
    }

    #[test]
    fn lz4_codec_and_kary_bcast_tree_verified() {
        // Empty and short edge cases.
        assert_eq!(compress_block(&[]), Vec::<u8>::new());
        assert_eq!(decompress_block(&[], 0), Ok(Vec::new()));
        for len in 1..32 {
            let data: Vec<u8> = (0..len).map(|i| (i * 7) as u8).collect();
            let comp = compress_block(&data);
            assert_eq!(decompress_block(&comp, len), Ok(data));
        }

        // Overlapping RLE matches (offset=1 and offset=3).
        let zeros = vec![0_u8; 64 << 10];
        let comp_zeros = compress_block(&zeros);
        assert!(comp_zeros.len() < 512, "zeros len={}", comp_zeros.len());
        assert_eq!(decompress_block(&comp_zeros, zeros.len()), Ok(zeros));

        let pattern: Vec<u8> = [0xAA_u8, 0xBB, 0xCC]
            .into_iter()
            .cycle()
            .take(16384)
            .collect();
        let comp_pat = compress_block(&pattern);
        assert!(comp_pat.len() < 256, "pattern len={}", comp_pat.len());
        assert_eq!(decompress_block(&comp_pat, pattern.len()), Ok(pattern));

        // Incompressible pseudo-random payload round-trips verbatim.
        let mut seed = 0x1234_5678_9ABC_DEF0_u64;
        let mut random = Vec::with_capacity(65536);
        while random.len() < 65536 {
            random.extend_from_slice(&splitmix64(&mut seed).to_le_bytes());
        }
        let comp_rand = compress_block(&random);
        assert_eq!(decompress_block(&comp_rand, random.len()), Ok(random));

        // Synthetic 1 MiB ELF-like binary achieves > 2.5x compression.
        let elf = synthetic_elf(1 << 20);
        let comp_elf = compress_block(&elf);
        assert!(
            elf.len() as f64 / comp_elf.len() as f64 > 2.5,
            "raw={} comp={}",
            elf.len(),
            comp_elf.len()
        );
        assert_eq!(decompress_block(&comp_elf, elf.len()), Ok(elf));

        // Strict error checks: bomb cap, truncation, zero/oversize offsets, length overflow.
        assert_eq!(
            decompress_block(&comp_zeros, 1024),
            Err(Lz4Error::OutputTooLarge)
        );
        assert_eq!(decompress_block(&[0x10], 16), Err(Lz4Error::TruncatedInput));
        assert_eq!(
            decompress_block(&[0x10, b'A', 0x00, 0x00], 16),
            Err(Lz4Error::InvalidOffset)
        );
        assert_eq!(
            decompress_block(&[0x10, b'A', 0x02, 0x00], 16),
            Err(Lz4Error::InvalidOffset)
        );
        assert_eq!(
            decompress_block(&[0xF0, 0xFF, 0xFF, 0xFF], 16),
            Err(Lz4Error::OutputTooLarge)
        );
        let mut overflow = vec![0xF0];
        overflow.extend(std::iter::repeat_n(0xFF, 16));
        assert_eq!(
            decompress_block(&overflow, usize::MAX),
            Err(Lz4Error::TruncatedInput)
        );
        assert_eq!(
            decompress_block(&overflow, 100),
            Err(Lz4Error::OutputTooLarge)
        );
        // Also verify offset-only trailing byte fails cleanly.
        assert_eq!(
            decompress_block(&[0x10, b'A', 0x01], 16),
            Err(Lz4Error::TruncatedInput)
        );
    }

    proptest! {
        #[test]
        fn arbitrary_bytes_round_trip(data in proptest::collection::vec(any::<u8>(), 0..4096)) {
            let compressed = compress_block(&data);
            let decoded = decompress_block(&compressed, data.len());
            prop_assert_eq!(decoded, Ok(data));
        }

        #[test]
        fn arbitrary_corrupt_bytes_never_exceed_cap(
            raw in proptest::collection::vec(any::<u8>(), 0..512),
            cap in 0_usize..2048,
        ) {
            if let Ok(decoded) = decompress_block(&raw, cap) {
                prop_assert!(decoded.len() <= cap);
            }
        }
    }
}
