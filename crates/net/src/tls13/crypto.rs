//! Pure-safe-Rust cryptographic primitives for RFC 8446 TLS 1.3.
//!
//! Uses only `sha2` (for SHA-256 and SHA-512) and `purr_sys::os::random` (OS CSPRNG) with
//! `unsafe_code = "forbid"`. Implements:
//! - Constant-time byte comparison and compiler-fenced memory zeroization.
//! - HMAC-SHA256 and HKDF-SHA256 (RFC 2104 / RFC 5869).
//! - ChaCha20-Poly1305 AEAD (RFC 8439) using 5x26-bit limbs mod `2^130 - 5`.
//! - AES-128-GCM AEAD (FIPS 197 / NIST SP 800-38D) with branchless GF(2^8) S-box and GF(2^128) GHASH.
//! - X25519 key exchange (RFC 7748) and Ed25519 signatures (RFC 8032) over `GF(2^255 - 19)`.
//! - NIST P-256 (`secp256r1`) ECDH and deterministic RFC 6979 ECDSA-SHA256 (FIPS 186-5).

use std::hint::black_box;
use std::sync::atomic::{Ordering, compiler_fence};

use sha2::{Digest, Sha256, Sha512};

use super::record::{ALERT_DECRYPT_ERROR, ALERT_ILLEGAL_PARAMETER};
use super::{MAX_TLS_PREALLOC, TlsError};

/// SHA-256 digest length in bytes.
pub(crate) const SHA256_LEN: usize = 32;
/// SHA-256 compression block length in bytes.
const SHA256_BLOCK_LEN: usize = 64;
/// AEAD authentication tag length in bytes.
pub(crate) const TAG_LEN: usize = 16;

/// Overwrite every byte in `buf` with zero and inhibit dead-store elimination.
pub(crate) fn wipe_bytes(buf: &mut [u8]) {
    buf.fill(0);
    let _ = black_box(buf);
    compiler_fence(Ordering::SeqCst);
}

/// Overwrite every element of `buf` with `T::default()` and inhibit dead-store elimination.
pub(crate) fn wipe_words<T: Default>(buf: &mut [T]) {
    for slot in buf.iter_mut() {
        *slot = T::default();
    }
    let _ = black_box(buf);
    compiler_fence(Ordering::SeqCst);
}

/// Compare two byte slices without branching on secret contents.
pub(crate) fn ct_eq(left: &[u8], right: &[u8]) -> bool {
    let mut diff = u8::from(left.len() != right.len());
    let shared_len = left.len().min(right.len());
    for (&lhs, &rhs) in left[..shared_len].iter().zip(&right[..shared_len]) {
        diff |= black_box(lhs ^ rhs);
    }
    black_box(diff) == 0
}

/// Fill `buf` with cryptographically secure random bytes from the OS kernel.
pub(crate) fn fill_random(buf: &mut [u8]) -> Result<(), TlsError> {
    purr_sys::os::random(buf).map_err(|_| TlsError::Crypto("OS CSPRNG failure"))
}

// ============================================================================
// SHA-256, SHA-512, HMAC-SHA256, HKDF-SHA256
// ============================================================================

/// Incremental SHA-256 transcript hasher supporting non-consuming snapshots.
#[derive(Clone)]
pub(crate) struct Sha256Hasher {
    inner: Sha256,
}

impl Sha256Hasher {
    /// Start an empty SHA-256 digest state.
    pub(crate) fn new() -> Self {
        Self {
            inner: Sha256::new(),
        }
    }

    /// Feed `data` into the running digest.
    pub(crate) fn update(&mut self, data: &[u8]) {
        self.inner.update(data);
    }

    /// Snapshot the digest of all bytes fed so far without consuming the hasher.
    pub(crate) fn current_hash(&self) -> [u8; SHA256_LEN] {
        let digest = self.inner.clone().finalize();
        let mut out = [0_u8; SHA256_LEN];
        out.copy_from_slice(&digest);
        out
    }
}

/// Compute SHA-256 over `data`.
pub(crate) fn sha256(data: &[u8]) -> [u8; SHA256_LEN] {
    let digest = Sha256::digest(data);
    let mut out = [0_u8; SHA256_LEN];
    out.copy_from_slice(&digest);
    out
}

/// Compute SHA-512 over a sequence of byte slices.
fn sha512_slices(parts: &[&[u8]]) -> [u8; 64] {
    let mut hasher = Sha512::new();
    for part in parts {
        hasher.update(part);
    }
    let digest = hasher.finalize();
    let mut out = [0_u8; 64];
    out.copy_from_slice(&digest);
    out
}

/// Compute HMAC-SHA256 (RFC 2104) over a sequence of slices using `key`.
pub(crate) fn hmac_sha256_slices(key: &[u8], parts: &[&[u8]]) -> [u8; SHA256_LEN] {
    let mut key_block = [0_u8; SHA256_BLOCK_LEN];
    if key.len() > SHA256_BLOCK_LEN {
        let hashed = sha256(key);
        key_block[..SHA256_LEN].copy_from_slice(&hashed);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = key_block.map(|byte| byte ^ 0x36);
    let mut opad = key_block.map(|byte| byte ^ 0x5c);

    let mut inner_hasher = Sha256::new();
    inner_hasher.update(ipad);
    for part in parts {
        inner_hasher.update(part);
    }
    let mut inner_digest = [0_u8; SHA256_LEN];
    inner_digest.copy_from_slice(&inner_hasher.finalize());

    let mut outer_hasher = Sha256::new();
    outer_hasher.update(opad);
    outer_hasher.update(inner_digest);
    let mut mac = [0_u8; SHA256_LEN];
    mac.copy_from_slice(&outer_hasher.finalize());

    wipe_bytes(&mut key_block);
    wipe_bytes(&mut ipad);
    wipe_bytes(&mut opad);
    wipe_bytes(&mut inner_digest);
    mac
}

/// Compute HMAC-SHA256 (RFC 2104) over `data` using `key`.
pub(crate) fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; SHA256_LEN] {
    hmac_sha256_slices(key, &[data])
}

/// RFC 5869 `HKDF-Extract(salt, ikm)` over SHA-256.
pub(crate) fn hkdf_extract(salt: &[u8], ikm: &[u8]) -> [u8; SHA256_LEN] {
    let zero_salt = [0_u8; SHA256_LEN];
    let effective_salt = if salt.is_empty() {
        &zero_salt[..]
    } else {
        salt
    };
    hmac_sha256(effective_salt, ikm)
}

/// RFC 5869 `HKDF-Expand(prk, info, out.len())` over SHA-256.
pub(crate) fn hkdf_expand(
    prk: &[u8; SHA256_LEN],
    info: &[u8],
    out: &mut [u8],
) -> Result<(), TlsError> {
    if out.len() > 255 * SHA256_LEN {
        return Err(TlsError::Crypto(
            "HKDF output length exceeds RFC 5869 limit",
        ));
    }
    let mut prev = [0_u8; SHA256_LEN];
    let mut prev_len = 0_usize;
    let mut offset = 0_usize;
    let mut counter = 1_u8;

    while offset < out.len() {
        let block = hmac_sha256_slices(prk, &[&prev[..prev_len], info, &[counter]]);
        prev = block;
        prev_len = SHA256_LEN;

        let take = (out.len() - offset).min(SHA256_LEN);
        out[offset..offset + take].copy_from_slice(&prev[..take]);
        offset += take;
        if offset < out.len() {
            counter = counter
                .checked_add(1)
                .ok_or(TlsError::Crypto("HKDF counter overflow"))?;
        }
    }
    wipe_bytes(&mut prev);
    Ok(())
}

// ============================================================================
// ChaCha20-Poly1305 AEAD (RFC 8439)
// ============================================================================

fn quarter_round(state: &mut [u32; 16], ia: usize, ib: usize, ic: usize, id: usize) {
    state[ia] = state[ia].wrapping_add(state[ib]);
    state[id] = (state[id] ^ state[ia]).rotate_left(16);
    state[ic] = state[ic].wrapping_add(state[id]);
    state[ib] = (state[ib] ^ state[ic]).rotate_left(12);
    state[ia] = state[ia].wrapping_add(state[ib]);
    state[id] = (state[id] ^ state[ia]).rotate_left(8);
    state[ic] = state[ic].wrapping_add(state[id]);
    state[ib] = (state[ib] ^ state[ic]).rotate_left(7);
}

fn chacha20_block(key: &[u8; 32], counter: u32, nonce: &[u8; 12]) -> [u8; 64] {
    let mut initial = [0_u32; 16];
    initial[0] = 0x6170_7865;
    initial[1] = 0x3320_646e;
    initial[2] = 0x7962_2d32;
    initial[3] = 0x6b20_6574;
    for (idx, chunk) in key.as_chunks::<4>().0.iter().enumerate() {
        initial[4 + idx] = u32::from_le_bytes(*chunk);
    }
    initial[12] = counter;
    for (idx, chunk) in nonce.as_chunks::<4>().0.iter().enumerate() {
        initial[13 + idx] = u32::from_le_bytes(*chunk);
    }

    let mut working = initial;
    for _ in 0..10 {
        quarter_round(&mut working, 0, 4, 8, 12);
        quarter_round(&mut working, 1, 5, 9, 13);
        quarter_round(&mut working, 2, 6, 10, 14);
        quarter_round(&mut working, 3, 7, 11, 15);
        quarter_round(&mut working, 0, 5, 10, 15);
        quarter_round(&mut working, 1, 6, 11, 12);
        quarter_round(&mut working, 2, 7, 8, 13);
        quarter_round(&mut working, 3, 4, 9, 14);
    }

    let mut out = [0_u8; 64];
    for (idx, (sum_dst, init_val)) in out
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(initial.iter())
        .enumerate()
    {
        *sum_dst = working[idx].wrapping_add(*init_val).to_le_bytes();
    }
    wipe_words(&mut initial);
    wipe_words(&mut working);
    out
}

fn chacha20_xor(
    key: &[u8; 32],
    mut counter: u32,
    nonce: &[u8; 12],
    data: &mut [u8],
) -> Result<(), TlsError> {
    let mut chunks = data.chunks_mut(64).peekable();
    while let Some(chunk) = chunks.next() {
        let mut keystream = chacha20_block(key, counter, nonce);
        for (dst, &ks_byte) in chunk.iter_mut().zip(keystream.iter()) {
            *dst ^= ks_byte;
        }
        wipe_bytes(&mut keystream);
        if chunks.peek().is_some() {
            counter = counter
                .checked_add(1)
                .ok_or(TlsError::Crypto("ChaCha20 block counter exhausted"))?;
        }
    }
    Ok(())
}

/// Poly1305 state using 5x26-bit limbs modulo `2^130 - 5`.
struct Poly1305 {
    r_limbs: [u64; 5],
    s_limbs: [u64; 4],
    acc: [u64; 5],
    pad: [u32; 4],
    pending: [u8; 16],
    pending_len: usize,
}

impl Poly1305 {
    fn new(one_time_key: &[u8; 32]) -> Self {
        let mut r_bytes = [0_u8; 16];
        r_bytes.copy_from_slice(&one_time_key[..16]);
        r_bytes[3] &= 0x0f;
        r_bytes[7] &= 0x0f;
        r_bytes[11] &= 0x0f;
        r_bytes[15] &= 0x0f;
        r_bytes[4] &= 0xfc;
        r_bytes[8] &= 0xfc;
        r_bytes[12] &= 0xfc;

        let r0 = u32::from_le_bytes([r_bytes[0], r_bytes[1], r_bytes[2], r_bytes[3]]) & 0x03ff_ffff;
        let r1 = (u32::from_le_bytes([r_bytes[3], r_bytes[4], r_bytes[5], r_bytes[6]]) >> 2)
            & 0x03ff_ffff;
        let r2 = (u32::from_le_bytes([r_bytes[6], r_bytes[7], r_bytes[8], r_bytes[9]]) >> 4)
            & 0x03ff_ffff;
        let r3 = (u32::from_le_bytes([r_bytes[9], r_bytes[10], r_bytes[11], r_bytes[12]]) >> 6)
            & 0x03ff_ffff;
        let r4 = u32::from_le_bytes([r_bytes[12], r_bytes[13], r_bytes[14], r_bytes[15]]) >> 8;

        let r_limbs = [
            u64::from(r0),
            u64::from(r1),
            u64::from(r2),
            u64::from(r3),
            u64::from(r4),
        ];
        let s_limbs = [
            r_limbs[1] * 5,
            r_limbs[2] * 5,
            r_limbs[3] * 5,
            r_limbs[4] * 5,
        ];
        let mut pad = [0_u32; 4];
        for (dst, chunk) in pad.iter_mut().zip(one_time_key[16..32].as_chunks::<4>().0) {
            *dst = u32::from_le_bytes(*chunk);
        }
        wipe_bytes(&mut r_bytes);
        Self {
            r_limbs,
            s_limbs,
            acc: [0_u64; 5],
            pad,
            pending: [0_u8; 16],
            pending_len: 0,
        }
    }

    fn absorb_block(&mut self, block: &[u8; 16], hibit: u64) {
        let w0 = u32::from_le_bytes([block[0], block[1], block[2], block[3]]);
        let w1 = u32::from_le_bytes([block[3], block[4], block[5], block[6]]) >> 2;
        let w2 = u32::from_le_bytes([block[6], block[7], block[8], block[9]]) >> 4;
        let w3 = u32::from_le_bytes([block[9], block[10], block[11], block[12]]) >> 6;
        let w4 = u32::from_le_bytes([block[12], block[13], block[14], block[15]]) >> 8;

        let h0 = u128::from(self.acc[0] + u64::from(w0 & 0x03ff_ffff));
        let h1 = u128::from(self.acc[1] + u64::from(w1 & 0x03ff_ffff));
        let h2 = u128::from(self.acc[2] + u64::from(w2 & 0x03ff_ffff));
        let h3 = u128::from(self.acc[3] + u64::from(w3 & 0x03ff_ffff));
        let h4 = u128::from(self.acc[4] + u64::from(w4) + hibit);

        let r0 = u128::from(self.r_limbs[0]);
        let r1 = u128::from(self.r_limbs[1]);
        let r2 = u128::from(self.r_limbs[2]);
        let r3 = u128::from(self.r_limbs[3]);
        let r4 = u128::from(self.r_limbs[4]);
        let s1 = u128::from(self.s_limbs[0]);
        let s2 = u128::from(self.s_limbs[1]);
        let s3 = u128::from(self.s_limbs[2]);
        let s4 = u128::from(self.s_limbs[3]);

        let mut d0 = h0 * r0 + h1 * s4 + h2 * s3 + h3 * s2 + h4 * s1;
        let mut d1 = h0 * r1 + h1 * r0 + h2 * s4 + h3 * s3 + h4 * s2;
        let mut d2 = h0 * r2 + h1 * r1 + h2 * r0 + h3 * s4 + h4 * s3;
        let mut d3 = h0 * r3 + h1 * r2 + h2 * r1 + h3 * r0 + h4 * s4;
        let mut d4 = h0 * r4 + h1 * r3 + h2 * r2 + h3 * r1 + h4 * r0;

        let mut carry = d0 >> 26;
        d0 &= 0x03ff_ffff;
        d1 += carry;
        carry = d1 >> 26;
        d1 &= 0x03ff_ffff;
        d2 += carry;
        carry = d2 >> 26;
        d2 &= 0x03ff_ffff;
        d3 += carry;
        carry = d3 >> 26;
        d3 &= 0x03ff_ffff;
        d4 += carry;
        carry = d4 >> 26;
        d4 &= 0x03ff_ffff;

        let mut out0 = (d0 as u64) + (carry as u64) * 5;
        let wrap_carry = out0 >> 26;
        out0 &= 0x03ff_ffff;
        let out1 = (d1 as u64) + wrap_carry;

        self.acc = [out0, out1, d2 as u64, d3 as u64, d4 as u64];
    }

    fn update(&mut self, mut input: &[u8]) {
        if self.pending_len > 0 {
            let take = (16 - self.pending_len).min(input.len());
            self.pending[self.pending_len..self.pending_len + take].copy_from_slice(&input[..take]);
            self.pending_len += take;
            input = &input[take..];
            if self.pending_len == 16 {
                let block = self.pending;
                self.pending_len = 0;
                self.absorb_block(&block, 1_u64 << 24);
            }
        }
        let (blocks, rem) = input.as_chunks::<16>();
        for block in blocks {
            self.absorb_block(block, 1_u64 << 24);
        }
        if !rem.is_empty() {
            self.pending[..rem.len()].copy_from_slice(rem);
            self.pending_len = rem.len();
        }
    }

    fn pad_to_block(&mut self) {
        if self.pending_len > 0 {
            let zeros = [0_u8; 16];
            let pad_len = 16 - self.pending_len;
            self.update(&zeros[..pad_len]);
        }
    }

    fn finalize(mut self) -> [u8; TAG_LEN] {
        if self.pending_len > 0 {
            let mut final_block = [0_u8; 16];
            final_block[..self.pending_len].copy_from_slice(&self.pending[..self.pending_len]);
            final_block[self.pending_len] = 1;
            self.absorb_block(&final_block, 0);
        }

        let [mut h0, mut h1, mut h2, mut h3, mut h4] = self.acc;
        let mut carry = h1 >> 26;
        h1 &= 0x03ff_ffff;
        h2 += carry;
        carry = h2 >> 26;
        h2 &= 0x03ff_ffff;
        h3 += carry;
        carry = h3 >> 26;
        h3 &= 0x03ff_ffff;
        h4 += carry;
        carry = h4 >> 26;
        h4 &= 0x03ff_ffff;
        h0 += carry * 5;
        carry = h0 >> 26;
        h0 &= 0x03ff_ffff;
        h1 += carry;

        // Compute candidate `g = h + 5 - 2^130` and select in constant time.
        let mut g0 = h0.wrapping_add(5);
        carry = g0 >> 26;
        g0 &= 0x03ff_ffff;
        let mut g1 = h1.wrapping_add(carry);
        carry = g1 >> 26;
        g1 &= 0x03ff_ffff;
        let mut g2 = h2.wrapping_add(carry);
        carry = g2 >> 26;
        g2 &= 0x03ff_ffff;
        let mut g3 = h3.wrapping_add(carry);
        carry = g3 >> 26;
        g3 &= 0x03ff_ffff;
        let g4 = h4.wrapping_add(carry).wrapping_sub(1_u64 << 26);

        let use_g = (g4 >> 63).wrapping_sub(1);
        let use_h = !use_g;
        h0 = (h0 & use_h) | (g0 & use_g);
        h1 = (h1 & use_h) | (g1 & use_g);
        h2 = (h2 & use_h) | (g2 & use_g);
        h3 = (h3 & use_h) | (g3 & use_g);
        h4 = (h4 & use_h) | (g4 & use_g);

        let words = [
            (h0 | (h1 << 26)) as u32,
            ((h1 >> 6) | (h2 << 20)) as u32,
            ((h2 >> 12) | (h3 << 14)) as u32,
            ((h3 >> 18) | (h4 << 8)) as u32,
        ];
        let mut sum = 0_u64;
        let mut tag = [0_u8; TAG_LEN];
        for (idx, dst) in tag.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            sum += u64::from(words[idx]) + u64::from(self.pad[idx]);
            *dst = (sum as u32).to_le_bytes();
            sum >>= 32;
        }
        wipe_words(&mut self.r_limbs);
        wipe_words(&mut self.s_limbs);
        wipe_words(&mut self.acc);
        wipe_words(&mut self.pad);
        wipe_bytes(&mut self.pending);
        tag
    }
}

fn poly1305_aead_tag(one_time_key: &[u8; 32], aad: &[u8], ciphertext: &[u8]) -> [u8; TAG_LEN] {
    let mut mac = Poly1305::new(one_time_key);
    mac.update(aad);
    mac.pad_to_block();
    mac.update(ciphertext);
    mac.pad_to_block();
    let mut lens = [0_u8; 16];
    lens[..8].copy_from_slice(&(aad.len() as u64).to_le_bytes());
    lens[8..].copy_from_slice(&(ciphertext.len() as u64).to_le_bytes());
    mac.update(&lens);
    mac.finalize()
}

/// Encrypt `data` in place with RFC 8439 ChaCha20-Poly1305 and return the 16-byte tag.
pub(crate) fn chacha20_poly1305_seal(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    data: &mut [u8],
) -> Result<[u8; TAG_LEN], TlsError> {
    let mut block0 = chacha20_block(key, 0, nonce);
    let mut otk = [0_u8; 32];
    otk.copy_from_slice(&block0[..32]);
    wipe_bytes(&mut block0);

    let result = chacha20_xor(key, 1, nonce, data).map(|()| poly1305_aead_tag(&otk, aad, data));
    wipe_bytes(&mut otk);
    result
}

/// Authenticate `tag` and decrypt `data` in place with RFC 8439 ChaCha20-Poly1305.
pub(crate) fn chacha20_poly1305_open(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    data: &mut [u8],
    tag: &[u8; TAG_LEN],
) -> Result<(), TlsError> {
    let mut block0 = chacha20_block(key, 0, nonce);
    let mut otk = [0_u8; 32];
    otk.copy_from_slice(&block0[..32]);
    wipe_bytes(&mut block0);

    let mut expected = poly1305_aead_tag(&otk, aad, data);
    wipe_bytes(&mut otk);
    let valid = ct_eq(&expected, tag);
    wipe_bytes(&mut expected);
    if !valid {
        return Err(TlsError::Crypto("ChaCha20-Poly1305 authentication failed"));
    }
    chacha20_xor(key, 1, nonce, data)
}

// ============================================================================
// AES-128-GCM AEAD (FIPS 197 + NIST SP 800-38D), branchless GF arithmetic
// ============================================================================

/// Round constants for AES key schedule (FIPS 197 §5.2).
pub(crate) const AES_RCON: [u8; 10] = [0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x1b, 0x36];

/// Branchless multiplication by `x` in `GF(2^8)` modulo `x^8 + x^4 + x^3 + x + 1`.
pub(crate) fn aes_xtime(byte: u8) -> u8 {
    let hi_mask = 0_u8.wrapping_sub(byte >> 7);
    (byte << 1) ^ (0x1b & hi_mask)
}

/// Branchless multiplication in `GF(2^8)` modulo `0x11b`.
fn gf256_mul(mut left: u8, mut right: u8) -> u8 {
    let mut prod = 0_u8;
    for _ in 0..8 {
        let bit_mask = 0_u8.wrapping_sub(right & 1);
        prod ^= left & bit_mask;
        left = aes_xtime(left);
        right >>= 1;
    }
    prod
}

/// Branchless AES S-box via `GF(2^8)` inversion (`x^254`) and FIPS 197 affine transform.
pub(crate) fn aes_sbox(byte: u8) -> u8 {
    let sq2 = gf256_mul(byte, byte);
    let pow3 = gf256_mul(sq2, byte);
    let pow6 = gf256_mul(pow3, pow3);
    let pow12 = gf256_mul(pow6, pow6);
    let pow15 = gf256_mul(pow12, pow3);
    let pow30 = gf256_mul(pow15, pow15);
    let pow60 = gf256_mul(pow30, pow30);
    let pow63 = gf256_mul(pow60, pow3);
    let pow126 = gf256_mul(pow63, pow63);
    let pow127 = gf256_mul(pow126, byte);
    let inv = gf256_mul(pow127, pow127);
    inv ^ inv.rotate_left(1) ^ inv.rotate_left(2) ^ inv.rotate_left(3) ^ inv.rotate_left(4) ^ 0x63
}

/// Expand a 128-bit key into 11 AES-128 round keys (176 bytes).
fn aes128_expand_key(key: &[u8; 16]) -> [u8; 176] {
    let mut round_keys = [0_u8; 176];
    round_keys[..16].copy_from_slice(key);
    for (round_idx, &rcon) in AES_RCON.iter().enumerate() {
        let prev_start = round_idx * 16;
        let next_start = prev_start + 16;
        let mut word = [
            aes_sbox(round_keys[prev_start + 13]) ^ rcon,
            aes_sbox(round_keys[prev_start + 14]),
            aes_sbox(round_keys[prev_start + 15]),
            aes_sbox(round_keys[prev_start + 12]),
        ];
        for col in 0..4 {
            let offset = col * 4;
            for lane in 0..4 {
                word[lane] ^= round_keys[prev_start + offset + lane];
                round_keys[next_start + offset + lane] = word[lane];
            }
        }
    }
    round_keys
}

/// Encrypt one 16-byte block with expanded AES-128 round keys.
fn aes128_encrypt_block(round_keys: &[u8; 176], input: &[u8; 16]) -> [u8; 16] {
    let mut state = *input;
    for (slot, &rk) in state.iter_mut().zip(&round_keys[..16]) {
        *slot ^= rk;
    }

    for round in 1..=10 {
        for slot in &mut state {
            *slot = aes_sbox(*slot);
        }
        // ShiftRows (column-major layout: index = row + 4 * col).
        let shifted = [
            state[0], state[5], state[10], state[15], state[4], state[9], state[14], state[3],
            state[8], state[13], state[2], state[7], state[12], state[1], state[6], state[11],
        ];
        state = shifted;

        if round < 10 {
            for col in state.as_chunks_mut::<4>().0 {
                let s0 = col[0];
                let s1 = col[1];
                let s2 = col[2];
                let s3 = col[3];
                let parity = s0 ^ s1 ^ s2 ^ s3;
                col[0] = s0 ^ parity ^ aes_xtime(s0 ^ s1);
                col[1] = s1 ^ parity ^ aes_xtime(s1 ^ s2);
                col[2] = s2 ^ parity ^ aes_xtime(s2 ^ s3);
                col[3] = s3 ^ parity ^ aes_xtime(s3 ^ s0);
            }
        }

        let rk_start = round * 16;
        for (slot, &rk) in state.iter_mut().zip(&round_keys[rk_start..rk_start + 16]) {
            *slot ^= rk;
        }
    }
    state
}

/// Constant-time multiplication in `GF(2^128)` per NIST SP 800-38D Algorithm 1.
fn gf128_mul(left: &[u8; 16], subkey: &[u8; 16]) -> [u8; 16] {
    let mut acc_hi = 0_u64;
    let mut acc_lo = 0_u64;
    let mut vec_hi = u64::from_be_bytes([
        subkey[0], subkey[1], subkey[2], subkey[3], subkey[4], subkey[5], subkey[6], subkey[7],
    ]);
    let mut vec_lo = u64::from_be_bytes([
        subkey[8], subkey[9], subkey[10], subkey[11], subkey[12], subkey[13], subkey[14],
        subkey[15],
    ]);
    for &byte in left {
        for bit_idx in 0..8 {
            let bit = u64::from((byte >> (7 - bit_idx)) & 1);
            let bit_mask = 0_u64.wrapping_sub(bit);
            acc_hi ^= vec_hi & bit_mask;
            acc_lo ^= vec_lo & bit_mask;
            let lsb_mask = 0_u64.wrapping_sub(vec_lo & 1);
            let carry = vec_hi << 63;
            vec_hi = (vec_hi >> 1) ^ (0xe100_0000_0000_0000_u64 & lsb_mask);
            vec_lo = (vec_lo >> 1) | carry;
        }
    }
    let mut out = [0_u8; 16];
    out[..8].copy_from_slice(&acc_hi.to_be_bytes());
    out[8..].copy_from_slice(&acc_lo.to_be_bytes());
    out
}

fn ghash_update(state: &mut [u8; 16], subkey: &[u8; 16], input: &[u8]) {
    let (blocks, rem) = input.as_chunks::<16>();
    for chunk in blocks {
        for (dst, &byte) in state.iter_mut().zip(chunk) {
            *dst ^= byte;
        }
        *state = gf128_mul(state, subkey);
    }
    if !rem.is_empty() {
        for (dst, &byte) in state.iter_mut().zip(rem) {
            *dst ^= byte;
        }
        *state = gf128_mul(state, subkey);
    }
}

pub(crate) fn ghash(subkey: &[u8; 16], aad: &[u8], ciphertext: &[u8]) -> [u8; 16] {
    let mut state = [0_u8; 16];
    ghash_update(&mut state, subkey, aad);
    ghash_update(&mut state, subkey, ciphertext);
    let mut lengths = [0_u8; 16];
    let aad_bits = (aad.len() as u64).wrapping_mul(8);
    let ct_bits = (ciphertext.len() as u64).wrapping_mul(8);
    lengths[..8].copy_from_slice(&aad_bits.to_be_bytes());
    lengths[8..].copy_from_slice(&ct_bits.to_be_bytes());
    for (dst, &byte) in state.iter_mut().zip(&lengths) {
        *dst ^= byte;
    }
    gf128_mul(&state, subkey)
}

pub(crate) fn aes_gcm_j0(nonce: &[u8; 12]) -> [u8; 16] {
    let mut j0 = [0_u8; 16];
    j0[..12].copy_from_slice(nonce);
    j0[15] = 1;
    j0
}

pub(crate) fn gcm_inc32(counter: &mut [u8; 16]) {
    let val = u32::from_be_bytes([counter[12], counter[13], counter[14], counter[15]]);
    counter[12..16].copy_from_slice(&val.wrapping_add(1).to_be_bytes());
}

fn gcm_ctr_xor(round_keys: &[u8; 176], j0: &[u8; 16], data: &mut [u8]) {
    let mut counter = *j0;
    for chunk in data.chunks_mut(16) {
        gcm_inc32(&mut counter);
        let mut mask = aes128_encrypt_block(round_keys, &counter);
        for (dst, &keystream_byte) in chunk.iter_mut().zip(&mask) {
            *dst ^= keystream_byte;
        }
        wipe_bytes(&mut mask);
    }
}

/// Encrypt `data` in place with AES-128-GCM (96-bit nonce) and return the 16-byte tag.
pub(crate) fn aes_128_gcm_seal(
    key: &[u8; 16],
    nonce: &[u8; 12],
    aad: &[u8],
    data: &mut [u8],
) -> [u8; TAG_LEN] {
    let mut round_keys = aes128_expand_key(key);
    let mut subkey = aes128_encrypt_block(&round_keys, &[0_u8; 16]);
    let j0 = aes_gcm_j0(nonce);
    let mut tag_mask = aes128_encrypt_block(&round_keys, &j0);

    gcm_ctr_xor(&round_keys, &j0, data);
    let mut tag = ghash(&subkey, aad, data);
    for (dst, &mask_byte) in tag.iter_mut().zip(&tag_mask) {
        *dst ^= mask_byte;
    }

    wipe_bytes(&mut round_keys);
    wipe_bytes(&mut subkey);
    wipe_bytes(&mut tag_mask);
    tag
}

/// Authenticate `tag` and decrypt `data` in place with AES-128-GCM (96-bit nonce).
pub(crate) fn aes_128_gcm_open(
    key: &[u8; 16],
    nonce: &[u8; 12],
    aad: &[u8],
    data: &mut [u8],
    tag: &[u8; TAG_LEN],
) -> Result<(), TlsError> {
    let mut round_keys = aes128_expand_key(key);
    let mut subkey = aes128_encrypt_block(&round_keys, &[0_u8; 16]);
    let j0 = aes_gcm_j0(nonce);
    let mut tag_mask = aes128_encrypt_block(&round_keys, &j0);

    let mut expected = ghash(&subkey, aad, data);
    for (dst, &mask_byte) in expected.iter_mut().zip(&tag_mask) {
        *dst ^= mask_byte;
    }
    let valid = ct_eq(&expected, tag);
    wipe_bytes(&mut expected);
    wipe_bytes(&mut subkey);
    wipe_bytes(&mut tag_mask);
    if !valid {
        wipe_bytes(&mut round_keys);
        return Err(TlsError::Crypto("AES-128-GCM authentication failed"));
    }
    gcm_ctr_xor(&round_keys, &j0, data);
    wipe_bytes(&mut round_keys);
    Ok(())
}

// ============================================================================
// GF(2^255 - 19) arithmetic for X25519 (RFC 7748) & Ed25519 (RFC 8032)
// ============================================================================

/// Field element modulo `2^255 - 19` in 16 signed radix-`2^16` limbs.
type Fe25519 = [i64; 16];

const FE_ZERO: Fe25519 = [0; 16];
const FE_ONE: Fe25519 = [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
const X25519_A24: Fe25519 = [0xdb41, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
const X25519_BASEPOINT: [u8; 32] = [
    9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];

/// Basepoint group order `L` of Ed25519 in little-endian bytes (RFC 8032 §5.1).
const ED25519_ORDER: [u8; 32] = [
    0xed, 0xd3, 0xf5, 0x5c, 0x1a, 0x63, 0x12, 0x58, 0xd6, 0x9c, 0xf7, 0xa2, 0xde, 0xf9, 0xde, 0x14,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10,
];

fn fe_from_u64(val: u64) -> Fe25519 {
    [
        (val & 0xffff) as i64,
        ((val >> 16) & 0xffff) as i64,
        ((val >> 32) & 0xffff) as i64,
        ((val >> 48) & 0xffff) as i64,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
    ]
}

fn car25519(elem: &mut Fe25519) {
    for idx in 0..16 {
        elem[idx] += 1_i64 << 16;
        let carry = elem[idx] >> 16;
        let next_idx = if idx < 15 { idx + 1 } else { 0 };
        let factor = if idx < 15 { 1_i64 } else { 38_i64 };
        elem[next_idx] += carry * factor - factor;
        elem[idx] -= carry << 16;
    }
}

fn sel25519(first: &mut Fe25519, second: &mut Fe25519, swap_bit: i64) {
    let mask = !swap_bit.wrapping_sub(1);
    for (lhs, rhs) in first.iter_mut().zip(second.iter_mut()) {
        let diff = mask & (*lhs ^ *rhs);
        *lhs ^= diff;
        *rhs ^= diff;
    }
}

fn fe_add(left: &Fe25519, right: &Fe25519) -> Fe25519 {
    let mut out = FE_ZERO;
    for (dst, (&lhs, &rhs)) in out.iter_mut().zip(left.iter().zip(right.iter())) {
        *dst = lhs + rhs;
    }
    out
}

fn fe_sub(left: &Fe25519, right: &Fe25519) -> Fe25519 {
    let mut out = FE_ZERO;
    for (dst, (&lhs, &rhs)) in out.iter_mut().zip(left.iter().zip(right.iter())) {
        *dst = lhs - rhs;
    }
    out
}

fn fe_mul(left: &Fe25519, right: &Fe25519) -> Fe25519 {
    let mut prod = [0_i64; 31];
    for (i, &lv) in left.iter().enumerate() {
        for (j, &rv) in right.iter().enumerate() {
            prod[i + j] += lv * rv;
        }
    }
    let mut out = FE_ZERO;
    for (idx, dst) in out[..15].iter_mut().enumerate() {
        *dst = prod[idx] + 38 * prod[idx + 16];
    }
    out[15] = prod[15];
    car25519(&mut out);
    car25519(&mut out);
    out
}

fn fe_sq(val: &Fe25519) -> Fe25519 {
    fe_mul(val, val)
}

fn fe_inv(val: &Fe25519) -> Fe25519 {
    let mut acc = *val;
    for idx in (0..=253).rev() {
        acc = fe_sq(&acc);
        if idx != 2 && idx != 4 {
            acc = fe_mul(&acc, val);
        }
    }
    acc
}

fn fe_pow2523(val: &Fe25519) -> Fe25519 {
    let mut acc = *val;
    for idx in (0..=250).rev() {
        acc = fe_sq(&acc);
        if idx != 1 {
            acc = fe_mul(&acc, val);
        }
    }
    acc
}

fn fe_pack(val: &Fe25519) -> [u8; 32] {
    let mut red = *val;
    car25519(&mut red);
    car25519(&mut red);
    car25519(&mut red);
    let mut cand = FE_ZERO;
    for _ in 0..2 {
        cand[0] = red[0] - 0xffed;
        for idx in 1..15 {
            cand[idx] = red[idx] - 0xffff - ((cand[idx - 1] >> 16) & 1);
            cand[idx - 1] &= 0xffff;
        }
        cand[15] = red[15] - 0x7fff - ((cand[14] >> 16) & 1);
        let borrow = (cand[15] >> 16) & 1;
        cand[14] &= 0xffff;
        sel25519(&mut red, &mut cand, 1 - borrow);
    }
    let mut out = [0_u8; 32];
    for (idx, chunk) in out.as_chunks_mut::<2>().0.iter_mut().enumerate() {
        chunk[0] = (red[idx] & 0xff) as u8;
        chunk[1] = ((red[idx] >> 8) & 0xff) as u8;
    }
    out
}

fn fe_unpack(bytes: &[u8; 32]) -> Fe25519 {
    let mut out = FE_ZERO;
    for (dst, chunk) in out.iter_mut().zip(bytes.as_chunks::<2>().0) {
        *dst = i64::from(chunk[0]) + (i64::from(chunk[1]) << 8);
    }
    out[15] &= 0x7fff;
    out
}

fn fe_eq(left: &Fe25519, right: &Fe25519) -> bool {
    ct_eq(&fe_pack(left), &fe_pack(right))
}

fn x25519_raw(scalar: &[u8; 32], u_coord: &[u8; 32]) -> [u8; 32] {
    let mut clamped = *scalar;
    clamped[31] = (clamped[31] & 0x7f) | 0x40;
    clamped[0] &= 0xf8;

    let base_x = fe_unpack(u_coord);
    let mut x2 = FE_ONE;
    let mut z2 = FE_ZERO;
    let mut x3 = base_x;
    let mut z3 = FE_ONE;

    for idx in (0..=254).rev() {
        let bit = i64::from((clamped[idx >> 3] >> (idx & 7)) & 1);
        sel25519(&mut x2, &mut x3, bit);
        sel25519(&mut z2, &mut z3, bit);

        let sum_xz = fe_add(&x2, &z2);
        let diff_xz = fe_sub(&x2, &z2);
        let sum_x3z3 = fe_add(&x3, &z3);
        let diff_x3z3 = fe_sub(&x3, &z3);
        let sq_sum = fe_sq(&sum_xz);
        let sq_diff = fe_sq(&diff_xz);
        let cb = fe_mul(&sum_x3z3, &diff_xz);
        let da = fe_mul(&diff_x3z3, &sum_xz);
        let da_plus_cb = fe_add(&da, &cb);
        let da_minus_cb = fe_sub(&da, &cb);
        let diff_sq = fe_sub(&sq_sum, &sq_diff);

        x2 = fe_mul(&sq_sum, &sq_diff);
        z2 = fe_mul(&diff_sq, &fe_add(&sq_sum, &fe_mul(&diff_sq, &X25519_A24)));
        x3 = fe_sq(&da_plus_cb);
        z3 = fe_mul(&base_x, &fe_sq(&da_minus_cb));

        sel25519(&mut x2, &mut x3, bit);
        sel25519(&mut z2, &mut z3, bit);
    }

    wipe_bytes(&mut clamped);
    fe_pack(&fe_mul(&x2, &fe_inv(&z2)))
}

/// Compute the X25519 basepoint public key `scalar * 9` (RFC 7748).
pub(crate) fn x25519_basepoint(scalar: &[u8; 32]) -> [u8; 32] {
    x25519_raw(scalar, &X25519_BASEPOINT)
}

/// Compute X25519 ECDH shared secret and reject all-zero low-order outputs (RFC 7748 §6.1).
pub(crate) fn x25519_scalarmult(
    scalar: &[u8; 32],
    peer_u: &[u8; 32],
) -> Result<[u8; 32], TlsError> {
    let shared = x25519_raw(scalar, peer_u);
    if ct_eq(&shared, &[0_u8; 32]) {
        return Err(TlsError::Alert(
            ALERT_ILLEGAL_PARAMETER,
            "X25519 shared secret is all zeros",
        ));
    }
    Ok(shared)
}

// ============================================================================
// Ed25519 Signatures (RFC 8032) over extended twisted Edwards coordinates
// ============================================================================

/// Extended coordinates `[X, Y, Z, T]` with `X*Y = Z*T`.
type EdPoint = [Fe25519; 4];

struct EdParams {
    d2: Fe25519,
    sqrt_neg1: Fe25519,
    curve_d: Fe25519,
    base: EdPoint,
}

fn ed_params() -> EdParams {
    let d_num = fe_sub(&FE_ZERO, &fe_from_u64(121_665));
    let d_den_inv = fe_inv(&fe_from_u64(121_666));
    let curve_d = fe_mul(&d_num, &d_den_inv);
    let d2 = fe_add(&curve_d, &curve_d);

    let two = fe_from_u64(2);
    let sqrt_neg1 = fe_mul(&fe_sq(&fe_pow2523(&two)), &two);

    let base_y = fe_mul(&fe_from_u64(4), &fe_inv(&fe_from_u64(5)));
    let by_sq = fe_sq(&base_y);
    let u_val = fe_sub(&by_sq, &FE_ONE);
    let v_val = fe_add(&fe_mul(&curve_d, &by_sq), &FE_ONE);
    let v3 = fe_mul(&fe_sq(&v_val), &v_val);
    let v7 = fe_mul(&fe_sq(&v3), &v_val);
    let mut base_x = fe_mul(&fe_mul(&u_val, &v3), &fe_pow2523(&fe_mul(&u_val, &v7)));
    let check = fe_mul(&v_val, &fe_sq(&base_x));
    if !fe_eq(&check, &u_val) {
        base_x = fe_mul(&base_x, &sqrt_neg1);
    }
    if (fe_pack(&base_x)[0] & 1) != 0 {
        base_x = fe_sub(&FE_ZERO, &base_x);
    }
    let base = [base_x, base_y, FE_ONE, fe_mul(&base_x, &base_y)];
    EdParams {
        d2,
        sqrt_neg1,
        curve_d,
        base,
    }
}

fn cswap_ed(first: &mut EdPoint, second: &mut EdPoint, swap_bit: i64) {
    for (lhs, rhs) in first.iter_mut().zip(second.iter_mut()) {
        sel25519(lhs, rhs, swap_bit);
    }
}

fn ed_add(first: &EdPoint, second: &EdPoint, d2: &Fe25519) -> EdPoint {
    let part_a = fe_mul(
        &fe_sub(&first[1], &first[0]),
        &fe_sub(&second[1], &second[0]),
    );
    let part_b = fe_mul(
        &fe_add(&first[1], &first[0]),
        &fe_add(&second[1], &second[0]),
    );
    let part_c = fe_mul(&fe_mul(&first[3], &second[3]), d2);
    let part_d = fe_mul(&fe_add(&first[2], &first[2]), &second[2]);
    let part_e = fe_sub(&part_b, &part_a);
    let part_f = fe_sub(&part_d, &part_c);
    let part_g = fe_add(&part_d, &part_c);
    let part_h = fe_add(&part_b, &part_a);
    [
        fe_mul(&part_e, &part_f),
        fe_mul(&part_g, &part_h),
        fe_mul(&part_f, &part_g),
        fe_mul(&part_e, &part_h),
    ]
}

fn ed_scalarmult(point: &EdPoint, scalar: &[u8; 32], d2: &Fe25519) -> EdPoint {
    let mut acc = [FE_ZERO, FE_ONE, FE_ONE, FE_ZERO];
    let mut cur = *point;
    for idx in (0..=255).rev() {
        let bit = i64::from((scalar[idx >> 3] >> (idx & 7)) & 1);
        cswap_ed(&mut acc, &mut cur, bit);
        cur = ed_add(&cur, &acc, d2);
        acc = ed_add(&acc, &acc, d2);
        cswap_ed(&mut acc, &mut cur, bit);
    }
    acc
}

fn ed_pack(point: &EdPoint) -> [u8; 32] {
    let z_inv = fe_inv(&point[2]);
    let aff_x = fe_mul(&point[0], &z_inv);
    let aff_y = fe_mul(&point[1], &z_inv);
    let mut out = fe_pack(&aff_y);
    out[31] ^= (fe_pack(&aff_x)[0] & 1) << 7;
    out
}

fn ed_unpack(bytes: &[u8; 32], params: &EdParams) -> Result<EdPoint, TlsError> {
    let mut y_bytes = *bytes;
    let sign_bit = bytes[31] >> 7;
    y_bytes[31] &= 0x7f;

    let y_coord = fe_unpack(&y_bytes);
    // Reject non-canonical y encodings >= 2^255 - 19.
    if !ct_eq(&fe_pack(&y_coord), &y_bytes) {
        return Err(TlsError::Certificate(
            "non-canonical Ed25519 point encoding",
        ));
    }
    let y_sq = fe_sq(&y_coord);
    let num = fe_sub(&y_sq, &FE_ONE);
    let den = fe_add(&fe_mul(&y_sq, &params.curve_d), &FE_ONE);
    let den_sq = fe_sq(&den);
    let den_cu = fe_mul(&den_sq, &den);
    let den_7 = fe_mul(&fe_sq(&den_cu), &den);
    let mut x_coord = fe_mul(&fe_mul(&num, &den_cu), &fe_pow2523(&fe_mul(&num, &den_7)));
    let check = fe_mul(&den, &fe_sq(&x_coord));
    if !fe_eq(&check, &num) {
        if fe_eq(&check, &fe_sub(&FE_ZERO, &num)) {
            x_coord = fe_mul(&x_coord, &params.sqrt_neg1);
        } else {
            return Err(TlsError::Certificate("invalid Ed25519 curve point"));
        }
    }
    if sign_bit == 1 && fe_eq(&x_coord, &FE_ZERO) {
        return Err(TlsError::Certificate("non-canonical Ed25519 zero sign bit"));
    }
    if (fe_pack(&x_coord)[0] & 1) != sign_bit {
        x_coord = fe_sub(&FE_ZERO, &x_coord);
    }
    Ok([x_coord, y_coord, FE_ONE, fe_mul(&x_coord, &y_coord)])
}

/// Reduce a 512-bit little-endian integer modulo the Ed25519 group order `L`.
fn ed_mod_l(wide: &mut [i64; 64]) -> [u8; 32] {
    for hi_idx in (32..=63).rev() {
        let mut carry = 0_i64;
        let base_idx = hi_idx - 32;
        let end_idx = hi_idx - 12;
        for col in base_idx..end_idx {
            let ord_byte = i64::from(ED25519_ORDER[col - base_idx]);
            wide[col] += carry - 16 * wide[hi_idx] * ord_byte;
            carry = (wide[col] + 128) >> 8;
            wide[col] -= carry * 256;
        }
        wide[end_idx] += carry;
        wide[hi_idx] = 0;
    }
    let mut carry = 0_i64;
    let quot = wide[31] >> 4;
    for (slot, &ord_byte) in wide[..32].iter_mut().zip(&ED25519_ORDER) {
        *slot += carry - quot * i64::from(ord_byte);
        carry = *slot >> 8;
        *slot &= 0xff;
    }
    for (slot, &ord_byte) in wide[..32].iter_mut().zip(&ED25519_ORDER) {
        *slot -= carry * i64::from(ord_byte);
    }
    let mut out = [0_u8; 32];
    for idx in 0..32 {
        wide[idx + 1] += wide[idx] >> 8;
        out[idx] = (wide[idx] & 0xff) as u8;
    }
    out
}

fn ed_reduce_digest(hash: &[u8; 64]) -> [u8; 32] {
    let mut wide = [0_i64; 64];
    for (dst, &byte) in wide.iter_mut().zip(hash) {
        *dst = i64::from(byte);
    }
    let out = ed_mod_l(&mut wide);
    wipe_words(&mut wide);
    out
}

fn ed_scalar_is_canonical(scalar: &[u8; 32]) -> bool {
    // Strictly less than ED25519_ORDER (little-endian comparison from MSB).
    for (&lhs, &rhs) in scalar.iter().rev().zip(ED25519_ORDER.iter().rev()) {
        if lhs < rhs {
            return true;
        }
        if lhs > rhs {
            return false;
        }
    }
    false
}

/// Derive the 32-byte Ed25519 public key corresponding to a 32-byte seed (RFC 8032 §5.1.5).
pub(crate) fn ed25519_public_key(seed: &[u8; 32]) -> [u8; 32] {
    let mut hash = sha512_slices(&[seed]);
    let mut scalar = [0_u8; 32];
    scalar.copy_from_slice(&hash[..32]);
    scalar[0] &= 0xf8;
    scalar[31] &= 0x7f;
    scalar[31] |= 0x40;
    let params = ed_params();
    let pub_key = ed_pack(&ed_scalarmult(&params.base, &scalar, &params.d2));
    wipe_bytes(&mut hash);
    wipe_bytes(&mut scalar);
    pub_key
}

/// Sign `message` with a 32-byte Ed25519 seed (RFC 8032 §5.1.6).
pub(crate) fn ed25519_sign(seed: &[u8; 32], message: &[u8]) -> [u8; 64] {
    let mut hash = sha512_slices(&[seed]);
    let mut priv_scalar = [0_u8; 32];
    priv_scalar.copy_from_slice(&hash[..32]);
    priv_scalar[0] &= 0xf8;
    priv_scalar[31] &= 0x7f;
    priv_scalar[31] |= 0x40;

    let params = ed_params();
    let pub_key = ed_pack(&ed_scalarmult(&params.base, &priv_scalar, &params.d2));

    let mut r_digest = sha512_slices(&[&hash[32..64], message]);
    let mut r_scalar = ed_reduce_digest(&r_digest);
    let r_encoded = ed_pack(&ed_scalarmult(&params.base, &r_scalar, &params.d2));

    let mut k_digest = sha512_slices(&[&r_encoded, &pub_key, message]);
    let mut k_scalar = ed_reduce_digest(&k_digest);

    let mut s_wide = [0_i64; 64];
    for (dst, &byte) in s_wide[..32].iter_mut().zip(&r_scalar) {
        *dst = i64::from(byte);
    }
    for (i, &k_byte) in k_scalar.iter().enumerate() {
        for (j, &a_byte) in priv_scalar.iter().enumerate() {
            s_wide[i + j] += i64::from(k_byte) * i64::from(a_byte);
        }
    }
    let s_encoded = ed_mod_l(&mut s_wide);

    let mut sig = [0_u8; 64];
    sig[..32].copy_from_slice(&r_encoded);
    sig[32..].copy_from_slice(&s_encoded);

    wipe_bytes(&mut hash);
    wipe_bytes(&mut priv_scalar);
    wipe_bytes(&mut r_digest);
    wipe_bytes(&mut r_scalar);
    wipe_bytes(&mut k_digest);
    wipe_bytes(&mut k_scalar);
    wipe_words(&mut s_wide);
    sig
}

/// Verify an Ed25519 signature strictly per RFC 8032 §5.1.7.
pub(crate) fn ed25519_verify(pub_key: &[u8], message: &[u8], sig: &[u8]) -> Result<(), TlsError> {
    let pub_bytes: &[u8; 32] = pub_key
        .try_into()
        .map_err(|_| TlsError::Alert(ALERT_DECRYPT_ERROR, "invalid Ed25519 public key length"))?;
    let sig_bytes: &[u8; 64] = sig
        .try_into()
        .map_err(|_| TlsError::Alert(ALERT_DECRYPT_ERROR, "invalid Ed25519 signature length"))?;
    let mut r_bytes = [0_u8; 32];
    r_bytes.copy_from_slice(&sig_bytes[..32]);
    let mut s_bytes = [0_u8; 32];
    s_bytes.copy_from_slice(&sig_bytes[32..]);
    if !ed_scalar_is_canonical(&s_bytes) {
        return Err(TlsError::Alert(
            ALERT_DECRYPT_ERROR,
            "Ed25519 signature scalar is not canonical",
        ));
    }

    let params = ed_params();
    let pub_point = ed_unpack(pub_bytes, &params)
        .map_err(|_| TlsError::Alert(ALERT_DECRYPT_ERROR, "invalid Ed25519 public key point"))?;
    let r_point = ed_unpack(&r_bytes, &params)
        .map_err(|_| TlsError::Alert(ALERT_DECRYPT_ERROR, "invalid Ed25519 R point"))?;
    let k_digest = sha512_slices(&[&r_bytes, pub_bytes, message]);
    let k_scalar = ed_reduce_digest(&k_digest);

    let lhs = ed_pack(&ed_scalarmult(&params.base, &s_bytes, &params.d2));
    let k_pub = ed_scalarmult(&pub_point, &k_scalar, &params.d2);
    let rhs = ed_pack(&ed_add(&r_point, &k_pub, &params.d2));
    if ct_eq(&lhs, &rhs) {
        Ok(())
    } else {
        Err(TlsError::Alert(
            ALERT_DECRYPT_ERROR,
            "Ed25519 signature verification failed",
        ))
    }
}

// ============================================================================
// NIST P-256 (secp256r1) ECDH & RFC 6979 ECDSA-SHA256 (FIPS 186-5)
// ============================================================================

/// Little-endian 256-bit unsigned integer (`limbs[0]` is least significant).
type U256 = [u64; 4];

const U256_ZERO: U256 = [0, 0, 0, 0];
const U256_ONE: U256 = [1, 0, 0, 0];

/// P-256 field prime `p = 2^256 - 2^224 + 2^192 + 2^96 - 1`.
const P256_P: U256 = [
    0xffff_ffff_ffff_ffff,
    0x0000_0000_ffff_ffff,
    0x0000_0000_0000_0000,
    0xffff_ffff_0000_0001,
];

/// P-256 basepoint order `n`.
const P256_N: U256 = [
    0xf3b9_cac2_fc63_2551,
    0xbce6_faad_a717_9e84,
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_0000_0000,
];

/// P-256 curve constant `b`.
const P256_B: U256 = [
    0x3bce_3c3e_27d2_604b,
    0x651d_06b0_cc53_b0f6,
    0xb3eb_bd55_7698_86bc,
    0x5ac6_35d8_aa3a_93e7,
];

/// P-256 generator x-coordinate `Gx`.
const P256_GX: U256 = [
    0xf4a1_3945_d898_c296,
    0x7703_7d81_2deb_33a0,
    0xf8bc_e6e5_63a4_40f2,
    0x6b17_d1f2_e12c_4247,
];

/// P-256 generator y-coordinate `Gy`.
const P256_GY: U256 = [
    0xcbb6_4068_37bf_51f5,
    0x2bce_3357_6b31_5ece,
    0x8ee7_eb4a_7c0f_9e16,
    0x4fe3_42e2_fe1a_7f9b,
];

/// Montgomery parameters for an odd 256-bit modulus `modulus > 2^255`.
struct MontMod {
    modulus: U256,
    m0_inv: u64,
    r1: U256,
    r2: U256,
}

const fn neg_inv_mod_2_64(odd: u64) -> u64 {
    let mut inv = odd;
    let mut iter = 0;
    while iter < 5 {
        inv = inv.wrapping_mul(2_u64.wrapping_sub(odd.wrapping_mul(inv)));
        iter += 1;
    }
    0_u64.wrapping_sub(inv)
}

fn u256_from_be_bytes(bytes: &[u8; 32]) -> U256 {
    [
        u64::from_be_bytes([
            bytes[24], bytes[25], bytes[26], bytes[27], bytes[28], bytes[29], bytes[30], bytes[31],
        ]),
        u64::from_be_bytes([
            bytes[16], bytes[17], bytes[18], bytes[19], bytes[20], bytes[21], bytes[22], bytes[23],
        ]),
        u64::from_be_bytes([
            bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
        ]),
        u64::from_be_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]),
    ]
}

fn u256_to_be_bytes(val: &U256) -> [u8; 32] {
    let mut out = [0_u8; 32];
    out[..8].copy_from_slice(&val[3].to_be_bytes());
    out[8..16].copy_from_slice(&val[2].to_be_bytes());
    out[16..24].copy_from_slice(&val[1].to_be_bytes());
    out[24..].copy_from_slice(&val[0].to_be_bytes());
    out
}

fn u256_is_zero(val: &U256) -> u64 {
    let any = val[0] | val[1] | val[2] | val[3];
    let non_zero = ((any | any.wrapping_neg()) >> 63) & 1;
    1 - non_zero
}

fn u256_add_raw(left: &U256, right: &U256) -> (U256, u64) {
    let mut out = U256_ZERO;
    let mut carry = 0_u128;
    for (dst, (&lhs, &rhs)) in out.iter_mut().zip(left.iter().zip(right.iter())) {
        let sum = u128::from(lhs) + u128::from(rhs) + carry;
        *dst = sum as u64;
        carry = sum >> 64;
    }
    (out, carry as u64)
}

fn u256_sub_raw(left: &U256, right: &U256) -> (U256, u64) {
    let mut out = U256_ZERO;
    let mut borrow = 0_u128;
    for (dst, (&lhs, &rhs)) in out.iter_mut().zip(left.iter().zip(right.iter())) {
        let diff = u128::from(lhs)
            .wrapping_sub(u128::from(rhs))
            .wrapping_sub(borrow);
        *dst = diff as u64;
        borrow = (diff >> 127) & 1;
    }
    (out, borrow as u64)
}

fn u256_select(when_zero: &U256, when_one: &U256, cond: u64) -> U256 {
    let mask = 0_u64.wrapping_sub(cond);
    [
        when_zero[0] ^ (mask & (when_zero[0] ^ when_one[0])),
        when_zero[1] ^ (mask & (when_zero[1] ^ when_one[1])),
        when_zero[2] ^ (mask & (when_zero[2] ^ when_one[2])),
        when_zero[3] ^ (mask & (when_zero[3] ^ when_one[3])),
    ]
}

fn u256_lt(left: &U256, right: &U256) -> bool {
    let (_, borrow) = u256_sub_raw(left, right);
    borrow == 1
}

fn u256_add_mod(left: &U256, right: &U256, modulus: &U256) -> U256 {
    let (sum, carry) = u256_add_raw(left, right);
    let (reduced, borrow) = u256_sub_raw(&sum, modulus);
    u256_select(&sum, &reduced, carry | (1 - borrow))
}

fn u256_sub_mod(left: &U256, right: &U256, modulus: &U256) -> U256 {
    let (diff, borrow) = u256_sub_raw(left, right);
    let (wrapped, _) = u256_add_raw(&diff, modulus);
    u256_select(&diff, &wrapped, borrow)
}

fn u256_reduce_once(val: &U256, modulus: &U256) -> U256 {
    let (reduced, borrow) = u256_sub_raw(val, modulus);
    u256_select(val, &reduced, 1 - borrow)
}

impl MontMod {
    fn new(modulus: U256) -> Self {
        let m0_inv = neg_inv_mod_2_64(modulus[0]);
        let mut r1 = U256_ONE;
        for _ in 0..256 {
            r1 = u256_add_mod(&r1, &r1, &modulus);
        }
        let mut r2 = r1;
        for _ in 0..256 {
            r2 = u256_add_mod(&r2, &r2, &modulus);
        }
        Self {
            modulus,
            m0_inv,
            r1,
            r2,
        }
    }

    fn mul(&self, left: &U256, right: &U256) -> U256 {
        let mut acc = [0_u64; 6];
        for &l_limb in left {
            let mut carry = 0_u128;
            for (j, &r_limb) in right.iter().enumerate() {
                let sum = u128::from(acc[j]) + u128::from(l_limb) * u128::from(r_limb) + carry;
                acc[j] = sum as u64;
                carry = sum >> 64;
            }
            let sum_hi = u128::from(acc[4]) + carry;
            acc[4] = sum_hi as u64;
            acc[5] = (sum_hi >> 64) as u64;

            let factor = acc[0].wrapping_mul(self.m0_inv);
            let first = u128::from(acc[0]) + u128::from(factor) * u128::from(self.modulus[0]);
            let mut red_carry = first >> 64;
            for j in 1..4 {
                let sum = u128::from(acc[j])
                    + u128::from(factor) * u128::from(self.modulus[j])
                    + red_carry;
                acc[j - 1] = sum as u64;
                red_carry = sum >> 64;
            }
            let tail = u128::from(acc[4]) + red_carry;
            acc[3] = tail as u64;
            acc[4] = acc[5].wrapping_add((tail >> 64) as u64);
            acc[5] = 0;
        }
        let low = [acc[0], acc[1], acc[2], acc[3]];
        let (reduced, borrow) = u256_sub_raw(&low, &self.modulus);
        u256_select(&low, &reduced, acc[4] | (1 - borrow))
    }

    fn sq(&self, val: &U256) -> U256 {
        self.mul(val, val)
    }

    fn to_mont(&self, val: &U256) -> U256 {
        self.mul(val, &self.r2)
    }

    fn leave_mont(&self, val: &U256) -> U256 {
        self.mul(val, &U256_ONE)
    }

    fn add(&self, left: &U256, right: &U256) -> U256 {
        u256_add_mod(left, right, &self.modulus)
    }

    fn sub(&self, left: &U256, right: &U256) -> U256 {
        u256_sub_mod(left, right, &self.modulus)
    }

    fn inv_mont(&self, val_mont: &U256) -> U256 {
        let (exp, _) = u256_sub_raw(&self.modulus, &[2, 0, 0, 0]);
        let mut acc = self.r1;
        for idx in (0..256).rev() {
            acc = self.sq(&acc);
            let prod = self.mul(&acc, val_mont);
            let bit = (exp[idx >> 6] >> (idx & 63)) & 1;
            acc = u256_select(&acc, &prod, bit);
        }
        acc
    }

    fn inv(&self, val: &U256) -> U256 {
        let val_mont = self.to_mont(val);
        let inv_mont = self.inv_mont(&val_mont);
        self.leave_mont(&inv_mont)
    }
}

/// Jacobian projective point `(X, Y, Z)` over P-256 in Montgomery domain (`Z == 0` is infinity).
#[derive(Clone, Copy)]
struct JacPoint {
    x: U256,
    y: U256,
    z: U256,
}

impl JacPoint {
    const fn infinity() -> Self {
        Self {
            x: U256_ZERO,
            y: U256_ZERO,
            z: U256_ZERO,
        }
    }

    fn select(when_zero: &Self, when_one: &Self, cond: u64) -> Self {
        Self {
            x: u256_select(&when_zero.x, &when_one.x, cond),
            y: u256_select(&when_zero.y, &when_one.y, cond),
            z: u256_select(&when_zero.z, &when_one.z, cond),
        }
    }
}

fn p256_is_on_curve(fp: &MontMod, aff_x: &U256, aff_y: &U256) -> bool {
    if !u256_lt(aff_x, &P256_P) || !u256_lt(aff_y, &P256_P) {
        return false;
    }
    let xm = fp.to_mont(aff_x);
    let ym = fp.to_mont(aff_y);
    let bm = fp.to_mont(&P256_B);
    let three_m = fp.to_mont(&[3, 0, 0, 0]);
    let lhs = fp.sq(&ym);
    let rhs = fp.add(&fp.mul(&fp.sub(&fp.sq(&xm), &three_m), &xm), &bm);
    ct_eq(&u256_to_be_bytes(&lhs), &u256_to_be_bytes(&rhs))
}

fn p256_double(fp: &MontMod, pt: &JacPoint) -> JacPoint {
    let delta = fp.sq(&pt.z);
    let gamma = fp.sq(&pt.y);
    let beta = fp.mul(&pt.x, &gamma);
    let alpha_prod = fp.mul(&fp.sub(&pt.x, &delta), &fp.add(&pt.x, &delta));
    let alpha = fp.add(&fp.add(&alpha_prod, &alpha_prod), &alpha_prod);
    let beta2 = fp.add(&beta, &beta);
    let beta4 = fp.add(&beta2, &beta2);
    let beta8 = fp.add(&beta4, &beta4);
    let next_x = fp.sub(&fp.sq(&alpha), &beta8);
    let y_plus_z = fp.add(&pt.y, &pt.z);
    let next_z = fp.sub(&fp.sub(&fp.sq(&y_plus_z), &gamma), &delta);
    let gamma_sq = fp.sq(&gamma);
    let gamma_sq2 = fp.add(&gamma_sq, &gamma_sq);
    let gamma_sq4 = fp.add(&gamma_sq2, &gamma_sq2);
    let gamma_sq8 = fp.add(&gamma_sq4, &gamma_sq4);
    let next_y = fp.sub(&fp.mul(&alpha, &fp.sub(&beta4, &next_x)), &gamma_sq8);
    JacPoint {
        x: next_x,
        y: next_y,
        z: next_z,
    }
}

fn p256_add(fp: &MontMod, first: &JacPoint, second: &JacPoint) -> JacPoint {
    let z1_sq = fp.sq(&first.z);
    let z2_sq = fp.sq(&second.z);
    let u1 = fp.mul(&first.x, &z2_sq);
    let u2 = fp.mul(&second.x, &z1_sq);
    let s1 = fp.mul(&first.y, &fp.mul(&second.z, &z2_sq));
    let s2 = fp.mul(&second.y, &fp.mul(&first.z, &z1_sq));
    let delta_x = fp.sub(&u2, &u1);
    let delta_y = fp.sub(&s2, &s1);
    let dx_sq = fp.sq(&delta_x);
    let dx_cu = fp.mul(&delta_x, &dx_sq);
    let proj_v = fp.mul(&u1, &dx_sq);
    let next_x = fp.sub(&fp.sub(&fp.sq(&delta_y), &dx_cu), &fp.add(&proj_v, &proj_v));
    let next_y = fp.sub(
        &fp.mul(&delta_y, &fp.sub(&proj_v, &next_x)),
        &fp.mul(&s1, &dx_cu),
    );
    let next_z = fp.mul(&fp.mul(&first.z, &second.z), &delta_x);
    let general = JacPoint {
        x: next_x,
        y: next_y,
        z: next_z,
    };

    let doubled = p256_double(fp, first);
    let dx_zero = u256_is_zero(&delta_x);
    let dy_zero = u256_is_zero(&delta_y);
    let first_inf = u256_is_zero(&first.z);
    let second_inf = u256_is_zero(&second.z);

    let mut out = JacPoint::select(&general, &JacPoint::infinity(), dx_zero & (1 - dy_zero));
    out = JacPoint::select(&out, &doubled, dx_zero & dy_zero);
    out = JacPoint::select(&out, first, second_inf);
    JacPoint::select(&out, second, first_inf)
}

fn p256_scalar_mul(fp: &MontMod, scalar: &U256, point: &JacPoint) -> JacPoint {
    let mut r0 = JacPoint::infinity();
    let mut r1 = *point;
    for idx in (0..256).rev() {
        let bit = (scalar[idx >> 6] >> (idx & 63)) & 1;
        let sum = p256_add(fp, &r0, &r1);
        let dbl_r0 = p256_double(fp, &r0);
        let dbl_r1 = p256_double(fp, &r1);
        r0 = JacPoint::select(&dbl_r0, &sum, bit);
        r1 = JacPoint::select(&sum, &dbl_r1, bit);
    }
    r0
}

fn p256_to_affine(fp: &MontMod, point: &JacPoint) -> Option<(U256, U256)> {
    if u256_is_zero(&point.z) == 1 {
        return None;
    }
    let z_inv = fp.inv_mont(&point.z);
    let z_inv2 = fp.sq(&z_inv);
    let z_inv3 = fp.mul(&z_inv2, &z_inv);
    let aff_x = fp.leave_mont(&fp.mul(&point.x, &z_inv2));
    let aff_y = fp.leave_mont(&fp.mul(&point.y, &z_inv3));
    Some((aff_x, aff_y))
}

fn p256_basepoint(fp: &MontMod) -> JacPoint {
    JacPoint {
        x: fp.to_mont(&P256_GX),
        y: fp.to_mont(&P256_GY),
        z: fp.r1,
    }
}

fn p256_parse_private_scalar(bytes: &[u8; 32]) -> Result<U256, TlsError> {
    let scalar = u256_from_be_bytes(bytes);
    if u256_is_zero(&scalar) == 1 || !u256_lt(&scalar, &P256_N) {
        return Err(TlsError::Certificate("P-256 private scalar out of range"));
    }
    Ok(scalar)
}

fn p256_parse_uncompressed_point(fp: &MontMod, bytes: &[u8]) -> Result<JacPoint, TlsError> {
    if bytes.len() != 65 || bytes[0] != 0x04 {
        return Err(TlsError::Alert(
            ALERT_ILLEGAL_PARAMETER,
            "invalid P-256 uncompressed point encoding",
        ));
    }
    let mut x_bytes = [0_u8; 32];
    let mut y_bytes = [0_u8; 32];
    x_bytes.copy_from_slice(&bytes[1..33]);
    y_bytes.copy_from_slice(&bytes[33..65]);
    let aff_x = u256_from_be_bytes(&x_bytes);
    let aff_y = u256_from_be_bytes(&y_bytes);
    if !p256_is_on_curve(fp, &aff_x, &aff_y) {
        return Err(TlsError::Alert(
            ALERT_ILLEGAL_PARAMETER,
            "P-256 point does not lie on curve",
        ));
    }
    Ok(JacPoint {
        x: fp.to_mont(&aff_x),
        y: fp.to_mont(&aff_y),
        z: fp.r1,
    })
}

/// Generate a fresh random P-256 private scalar in `[1, n - 1]`.
pub(crate) fn p256_generate_private_key() -> Result<[u8; 32], TlsError> {
    for _ in 0..64 {
        let mut candidate = [0_u8; 32];
        fill_random(&mut candidate)?;
        if p256_parse_private_scalar(&candidate).is_ok() {
            return Ok(candidate);
        }
        wipe_bytes(&mut candidate);
    }
    Err(TlsError::Crypto("failed to sample valid P-256 scalar"))
}

/// Derive the 65-byte uncompressed P-256 public key `0x04 || X || Y` for `priv_scalar`.
pub(crate) fn p256_public_key(priv_scalar: &[u8; 32]) -> Result<[u8; 65], TlsError> {
    let mut scalar = p256_parse_private_scalar(priv_scalar)?;
    let fp = MontMod::new(P256_P);
    let base = p256_basepoint(&fp);
    let pub_jac = p256_scalar_mul(&fp, &scalar, &base);
    wipe_words(&mut scalar);
    let (aff_x, aff_y) = p256_to_affine(&fp, &pub_jac)
        .ok_or(TlsError::Crypto("P-256 public key collapsed to infinity"))?;
    let mut out = [0_u8; 65];
    out[0] = 0x04;
    out[1..33].copy_from_slice(&u256_to_be_bytes(&aff_x));
    out[33..65].copy_from_slice(&u256_to_be_bytes(&aff_y));
    Ok(out)
}

/// Compute P-256 ECDH shared x-coordinate after validating that the peer point lies on the curve.
pub(crate) fn p256_ecdh(
    priv_scalar: &[u8; 32],
    peer_uncompressed_65: &[u8],
) -> Result<[u8; 32], TlsError> {
    let mut scalar = p256_parse_private_scalar(priv_scalar)?;
    let fp = MontMod::new(P256_P);
    let peer_pt = p256_parse_uncompressed_point(&fp, peer_uncompressed_65)?;
    let shared_jac = p256_scalar_mul(&fp, &scalar, &peer_pt);
    wipe_words(&mut scalar);
    let (shared_x, _) = p256_to_affine(&fp, &shared_jac).ok_or(TlsError::Alert(
        ALERT_ILLEGAL_PARAMETER,
        "P-256 ECDH resulted in point at infinity",
    ))?;
    Ok(u256_to_be_bytes(&shared_x))
}

fn push_der_int(out: &mut Vec<u8>, bytes_be: &[u8; 32]) {
    let first_non_zero = bytes_be
        .iter()
        .position(|&byte| byte != 0)
        .unwrap_or(bytes_be.len() - 1);
    let trimmed = &bytes_be[first_non_zero..];
    let needs_pad = (trimmed[0] & 0x80) != 0;
    out.push(0x02);
    out.push((trimmed.len() + usize::from(needs_pad)) as u8);
    if needs_pad {
        out.push(0x00);
    }
    out.extend_from_slice(trimmed);
}

fn encode_ecdsa_der(sig_r: &U256, sig_s: &U256) -> Vec<u8> {
    let mut body = Vec::with_capacity(72_usize.min(MAX_TLS_PREALLOC));
    push_der_int(&mut body, &u256_to_be_bytes(sig_r));
    push_der_int(&mut body, &u256_to_be_bytes(sig_s));
    let mut der = Vec::with_capacity((body.len() + 2).min(MAX_TLS_PREALLOC));
    der.push(0x30);
    der.push(body.len() as u8);
    der.extend_from_slice(&body);
    der
}

fn read_der_sig_int(data: &[u8], pos: &mut usize) -> Result<U256, TlsError> {
    let &tag = data.get(*pos).ok_or(TlsError::Alert(
        ALERT_DECRYPT_ERROR,
        "truncated DER signature",
    ))?;
    if tag != 0x02 {
        return Err(TlsError::Alert(
            ALERT_DECRYPT_ERROR,
            "expected ASN.1 INTEGER in DER signature",
        ));
    }
    *pos += 1;
    let &len_byte = data.get(*pos).ok_or(TlsError::Alert(
        ALERT_DECRYPT_ERROR,
        "truncated DER signature integer length",
    ))?;
    *pos += 1;
    if len_byte == 0 || len_byte >= 0x80 {
        return Err(TlsError::Alert(
            ALERT_DECRYPT_ERROR,
            "invalid DER signature integer length",
        ));
    }
    let len = usize::from(len_byte);
    let end = pos
        .checked_add(len)
        .filter(|&limit| limit <= data.len())
        .ok_or(TlsError::Alert(
            ALERT_DECRYPT_ERROR,
            "truncated DER signature integer value",
        ))?;
    let raw = &data[*pos..end];
    *pos = end;
    if (raw[0] & 0x80) != 0 {
        return Err(TlsError::Alert(
            ALERT_DECRYPT_ERROR,
            "negative integer in DER signature",
        ));
    }
    let trimmed = if raw[0] == 0x00 {
        if len < 2 || (raw[1] & 0x80) == 0 {
            return Err(TlsError::Alert(
                ALERT_DECRYPT_ERROR,
                "non-minimal integer in DER signature",
            ));
        }
        &raw[1..]
    } else {
        raw
    };
    if trimmed.len() > 32 {
        return Err(TlsError::Alert(
            ALERT_DECRYPT_ERROR,
            "DER signature integer exceeds 256 bits",
        ));
    }
    let mut fixed = [0_u8; 32];
    fixed[32 - trimmed.len()..].copy_from_slice(trimmed);
    Ok(u256_from_be_bytes(&fixed))
}

fn parse_ecdsa_der(der: &[u8]) -> Result<(U256, U256), TlsError> {
    if der.len() < 8 || der[0] != 0x30 {
        return Err(TlsError::Alert(
            ALERT_DECRYPT_ERROR,
            "malformed ECDSA DER SEQUENCE",
        ));
    }
    let seq_len = usize::from(der[1]);
    if der[1] >= 0x80 || 2 + seq_len != der.len() {
        return Err(TlsError::Alert(
            ALERT_DECRYPT_ERROR,
            "invalid ECDSA DER SEQUENCE length",
        ));
    }
    let mut pos = 2_usize;
    let sig_r = read_der_sig_int(der, &mut pos)?;
    let sig_s = read_der_sig_int(der, &mut pos)?;
    if pos != der.len() {
        return Err(TlsError::Alert(
            ALERT_DECRYPT_ERROR,
            "trailing bytes in ECDSA DER signature",
        ));
    }
    Ok((sig_r, sig_s))
}

/// Sign a SHA-256 digest with NIST P-256 ECDSA using deterministic RFC 6979 nonces.
pub(crate) fn p256_ecdsa_sign_der(
    priv_scalar: &[u8; 32],
    sha256_digest: &[u8; 32],
) -> Result<Vec<u8>, TlsError> {
    let mut scalar_d = p256_parse_private_scalar(priv_scalar)?;
    let msg_z = u256_reduce_once(&u256_from_be_bytes(sha256_digest), &P256_N);
    let h1_bytes = u256_to_be_bytes(&msg_z);

    let fp = MontMod::new(P256_P);
    let fn_mod = MontMod::new(P256_N);
    let base = p256_basepoint(&fp);

    let mut state_v = [0x01_u8; 32];
    let mut state_k = [0x00_u8; 32];
    state_k = hmac_sha256_slices(&state_k, &[&state_v, &[0x00], priv_scalar, &h1_bytes]);
    state_v = hmac_sha256(&state_k, &state_v);
    state_k = hmac_sha256_slices(&state_k, &[&state_v, &[0x01], priv_scalar, &h1_bytes]);
    state_v = hmac_sha256(&state_k, &state_v);

    let mut result = Err(TlsError::Crypto("RFC 6979 nonce generation exhausted"));
    for _ in 0..128 {
        state_v = hmac_sha256(&state_k, &state_v);
        let mut nonce_k = u256_from_be_bytes(&state_v);
        if u256_is_zero(&nonce_k) == 0 && u256_lt(&nonce_k, &P256_N) {
            let r_jac = p256_scalar_mul(&fp, &nonce_k, &base);
            if let Some((rx, _)) = p256_to_affine(&fp, &r_jac) {
                let sig_r = u256_reduce_once(&rx, &P256_N);
                if u256_is_zero(&sig_r) == 0 {
                    let k_inv = fn_mod.inv(&nonce_k);
                    let rd = fn_mod.leave_mont(
                        &fn_mod.mul(&fn_mod.to_mont(&sig_r), &fn_mod.to_mont(&scalar_d)),
                    );
                    let z_plus_rd = fn_mod.add(&msg_z, &rd);
                    let mut sig_s = fn_mod.leave_mont(
                        &fn_mod.mul(&fn_mod.to_mont(&k_inv), &fn_mod.to_mont(&z_plus_rd)),
                    );
                    if u256_is_zero(&sig_s) == 0 {
                        // Emit canonical low-S signatures (`s <= n - s`).
                        let (s_neg, _) = u256_sub_raw(&P256_N, &sig_s);
                        if u256_lt(&s_neg, &sig_s) {
                            sig_s = s_neg;
                        }
                        wipe_words(&mut nonce_k);
                        result = Ok(encode_ecdsa_der(&sig_r, &sig_s));
                        break;
                    }
                }
            }
        }
        wipe_words(&mut nonce_k);
        state_k = hmac_sha256_slices(&state_k, &[&state_v, &[0x00]]);
        state_v = hmac_sha256(&state_k, &state_v);
    }

    wipe_words(&mut scalar_d);
    wipe_bytes(&mut state_v);
    wipe_bytes(&mut state_k);
    result
}

/// Verify an ASN.1 DER NIST P-256 ECDSA signature over `sha256_digest`.
pub(crate) fn p256_ecdsa_verify_der(
    pub_uncompressed_65: &[u8],
    sha256_digest: &[u8; 32],
    asn1_der_sig: &[u8],
) -> Result<(), TlsError> {
    let fp = MontMod::new(P256_P);
    let fn_mod = MontMod::new(P256_N);
    let pub_pt = p256_parse_uncompressed_point(&fp, pub_uncompressed_65)
        .map_err(|_| TlsError::Alert(ALERT_DECRYPT_ERROR, "invalid P-256 public key"))?;
    let (sig_r, sig_s) = parse_ecdsa_der(asn1_der_sig)?;
    if u256_is_zero(&sig_r) == 1
        || !u256_lt(&sig_r, &P256_N)
        || u256_is_zero(&sig_s) == 1
        || !u256_lt(&sig_s, &P256_N)
    {
        return Err(TlsError::Alert(
            ALERT_DECRYPT_ERROR,
            "ECDSA signature scalar out of range",
        ));
    }
    let msg_z = u256_reduce_once(&u256_from_be_bytes(sha256_digest), &P256_N);
    let s_inv = fn_mod.inv(&sig_s);
    let u1 = fn_mod.leave_mont(&fn_mod.mul(&fn_mod.to_mont(&msg_z), &fn_mod.to_mont(&s_inv)));
    let u2 = fn_mod.leave_mont(&fn_mod.mul(&fn_mod.to_mont(&sig_r), &fn_mod.to_mont(&s_inv)));

    let base = p256_basepoint(&fp);
    let p1 = p256_scalar_mul(&fp, &u1, &base);
    let p2 = p256_scalar_mul(&fp, &u2, &pub_pt);
    let sum = p256_add(&fp, &p1, &p2);
    let (px, _) = p256_to_affine(&fp, &sum).ok_or(TlsError::Alert(
        ALERT_DECRYPT_ERROR,
        "ECDSA verification hit infinity",
    ))?;
    let reduced_x = u256_reduce_once(&px, &P256_N);
    if ct_eq(&u256_to_be_bytes(&reduced_x), &u256_to_be_bytes(&sig_r)) {
        Ok(())
    } else {
        Err(TlsError::Alert(
            ALERT_DECRYPT_ERROR,
            "ECDSA signature verification failed",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex_decode(input: &str) -> Result<Vec<u8>, TlsError> {
        let bytes = input.as_bytes();
        if bytes.len() % 2 != 0 {
            return Err(TlsError::Crypto("odd hex string length"));
        }
        let nibble = |ch: u8| -> Result<u8, TlsError> {
            match ch {
                b'0'..=b'9' => Ok(ch - b'0'),
                b'a'..=b'f' => Ok(ch - b'a' + 10),
                b'A'..=b'F' => Ok(ch - b'A' + 10),
                _ => Err(TlsError::Crypto("invalid hex digit")),
            }
        };
        let mut out = Vec::with_capacity((bytes.len() / 2).min(MAX_TLS_PREALLOC));
        for pair in bytes.as_chunks::<2>().0 {
            out.push((nibble(pair[0])? << 4) | nibble(pair[1])?);
        }
        Ok(out)
    }

    #[test]
    fn rfc5869_hkdf_sha256_test_case_1() -> Result<(), TlsError> {
        let ikm = [0x0b_u8; 22];
        let salt = hex_decode("000102030405060708090a0b0c")?;
        let info = hex_decode("f0f1f2f3f4f5f6f7f8f9")?;
        let prk = hkdf_extract(&salt, &ikm);
        let expected_prk =
            hex_decode("077709362c2e32df0ddc3f0dc47bba6390b6c73bb50f9c3122ec844ad7c2b3e5")?;
        assert_eq!(prk.as_slice(), expected_prk.as_slice());

        let mut okm = [0_u8; 42];
        hkdf_expand(&prk, &info, &mut okm)?;
        let expected_okm = hex_decode(
            "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865",
        )?;
        assert_eq!(okm.as_slice(), expected_okm.as_slice());
        Ok(())
    }

    #[test]
    fn rfc8439_poly1305_and_chacha20_poly1305_vectors() -> Result<(), TlsError> {
        let poly_key_vec =
            hex_decode("85d6be7857556d337f4452fe42d506a80103808afb0db2fd4abff6af4149f51b")?;
        let poly_key: [u8; 32] = poly_key_vec
            .as_slice()
            .try_into()
            .map_err(|_| TlsError::Crypto("bad poly key len"))?;
        let mut poly = Poly1305::new(&poly_key);
        poly.update(b"Cryptographic Forum Research Group");
        let poly_tag = poly.finalize();
        let expected_poly_tag = hex_decode("a8061dc1305136c6c22b8baf0c0127a9")?;
        assert_eq!(poly_tag.as_slice(), expected_poly_tag.as_slice());

        let key_vec =
            hex_decode("808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f")?;
        let key: [u8; 32] = key_vec
            .as_slice()
            .try_into()
            .map_err(|_| TlsError::Crypto("bad chacha key len"))?;
        let nonce: [u8; 12] = [
            0x07, 0x00, 0x00, 0x00, 0x40, 0x41, 0x42, 0x43, 0x44, 0x45, 0x46, 0x47,
        ];
        let aad = [
            0x50, 0x51, 0x52, 0x53, 0xc0, 0xc1, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7,
        ];
        let plaintext = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";
        let mut buf = plaintext.to_vec();
        let tag = chacha20_poly1305_seal(&key, &nonce, &aad, &mut buf)?;

        let expected_ct = hex_decode(
            "d31a8d34648e60db7b86afbc53ef7ec2a4aded51296e08fea9e2b5a736ee62d6\
3dbea45e8ca9671282fafb69da92728b1a71de0a9e060b2905d6a5b67ecd3b36\
92ddbd7f2d778b8c9803aee328091b58fab324e4fad675945585808b4831d7bc\
3ff4def08e4b7a9de576d26586cec64b6116",
        )?;
        let expected_tag = hex_decode("1ae10b594f09e26a7e902ecbd0600691")?;
        assert_eq!(buf, expected_ct);
        assert_eq!(tag.as_slice(), expected_tag.as_slice());

        chacha20_poly1305_open(&key, &nonce, &aad, &mut buf, &tag)?;
        assert_eq!(buf.as_slice(), plaintext.as_slice());

        let mut bad_tag = tag;
        bad_tag[0] ^= 1;
        assert!(chacha20_poly1305_open(&key, &nonce, &aad, &mut buf, &bad_tag).is_err());
        Ok(())
    }

    #[test]
    fn fips197_and_sp800_38d_aes128_gcm_vectors() -> Result<(), TlsError> {
        let fips_key_vec = hex_decode("000102030405060708090a0b0c0d0e0f")?;
        let fips_key: [u8; 16] = fips_key_vec
            .as_slice()
            .try_into()
            .map_err(|_| TlsError::Crypto("bad aes key len"))?;
        let fips_pt_vec = hex_decode("00112233445566778899aabbccddeeff")?;
        let fips_pt: [u8; 16] = fips_pt_vec
            .as_slice()
            .try_into()
            .map_err(|_| TlsError::Crypto("bad aes block len"))?;
        let rk = aes128_expand_key(&fips_key);
        let ct = aes128_encrypt_block(&rk, &fips_pt);
        let expected_fips_ct = hex_decode("69c4e0d86a7b0430d8cdb78070b4c55a")?;
        assert_eq!(ct.as_slice(), expected_fips_ct.as_slice());

        // NIST SP 800-38D Test Case 1 (empty plaintext, empty AAD).
        let zero_key = [0_u8; 16];
        let zero_nonce = [0_u8; 12];
        let mut empty = [];
        let tc1_tag = aes_128_gcm_seal(&zero_key, &zero_nonce, &[], &mut empty);
        assert_eq!(
            tc1_tag.as_slice(),
            hex_decode("58e2fccefa7e3061367f1d57a4e7455a")?.as_slice()
        );

        // NIST SP 800-38D Test Case 2 (16-byte zero plaintext, empty AAD).
        let mut tc2_buf = [0_u8; 16];
        let tc2_tag = aes_128_gcm_seal(&zero_key, &zero_nonce, &[], &mut tc2_buf);
        assert_eq!(
            tc2_buf.as_slice(),
            hex_decode("0388dace60b6a392f328c2b971b2fe78")?.as_slice()
        );
        assert_eq!(
            tc2_tag.as_slice(),
            hex_decode("ab6e47d42cec13bdf53a67b21257bddf")?.as_slice()
        );
        aes_128_gcm_open(&zero_key, &zero_nonce, &[], &mut tc2_buf, &tc2_tag)?;
        assert_eq!(tc2_buf, [0_u8; 16]);

        let mut bad_tag = tc2_tag;
        bad_tag[15] ^= 0x80;
        assert!(aes_128_gcm_open(&zero_key, &zero_nonce, &[], &mut tc2_buf, &bad_tag).is_err());

        // Multi-block round-trip with non-empty AAD.
        let aad = b"tls13-aad-header";
        let message = b"pure safe rust AES-128-GCM verification payload across blocks";
        let mut sealed = message.to_vec();
        let tag = aes_128_gcm_seal(&fips_key, &[0x12_u8; 12], aad, &mut sealed);
        assert_ne!(sealed.as_slice(), message.as_slice());
        aes_128_gcm_open(&fips_key, &[0x12_u8; 12], aad, &mut sealed, &tag)?;
        assert_eq!(sealed.as_slice(), message.as_slice());
        Ok(())
    }

    #[test]
    fn rfc7748_x25519_alice_bob_dh_vector() -> Result<(), TlsError> {
        let alice_priv: [u8; 32] =
            hex_decode("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a")?
                .as_slice()
                .try_into()
                .map_err(|_| TlsError::Crypto("bad alice priv"))?;
        let bob_priv: [u8; 32] =
            hex_decode("5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb")?
                .as_slice()
                .try_into()
                .map_err(|_| TlsError::Crypto("bad bob priv"))?;
        let alice_pub = x25519_basepoint(&alice_priv);
        let bob_pub = x25519_basepoint(&bob_priv);
        assert_eq!(
            alice_pub.as_slice(),
            hex_decode("8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a")?
                .as_slice()
        );
        assert_eq!(
            bob_pub.as_slice(),
            hex_decode("de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f")?
                .as_slice()
        );
        let shared_a = x25519_scalarmult(&alice_priv, &bob_pub)?;
        let shared_b = x25519_scalarmult(&bob_priv, &alice_pub)?;
        let expected_shared =
            hex_decode("4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742")?;
        assert_eq!(shared_a.as_slice(), expected_shared.as_slice());
        assert_eq!(shared_b.as_slice(), expected_shared.as_slice());
        assert!(x25519_scalarmult(&alice_priv, &[0_u8; 32]).is_err());
        Ok(())
    }

    #[test]
    fn p256_curve_ecdh_and_ecdsa_round_trip() -> Result<(), TlsError> {
        let fp = MontMod::new(P256_P);
        assert!(p256_is_on_curve(&fp, &P256_GX, &P256_GY));
        let base = p256_basepoint(&fp);
        let order_times_g = p256_scalar_mul(&fp, &P256_N, &base);
        assert_eq!(u256_is_zero(&order_times_g.z), 1);

        let priv_a = p256_generate_private_key()?;
        let priv_b = p256_generate_private_key()?;
        let pub_a = p256_public_key(&priv_a)?;
        let pub_b = p256_public_key(&priv_b)?;
        assert_eq!(p256_ecdh(&priv_a, &pub_b)?, p256_ecdh(&priv_b, &pub_a)?);

        // Off-curve point rejected.
        let mut bad_pub = pub_b;
        bad_pub[64] ^= 0x01;
        assert!(p256_ecdh(&priv_a, &bad_pub).is_err());

        let digest = sha256(b"RFC 6979 deterministic ECDSA check");
        let sig = p256_ecdsa_sign_der(&priv_a, &digest)?;
        assert_eq!(sig, p256_ecdsa_sign_der(&priv_a, &digest)?);
        p256_ecdsa_verify_der(&pub_a, &digest, &sig)?;

        let mut bad_digest = digest;
        bad_digest[0] ^= 0x01;
        assert!(p256_ecdsa_verify_der(&pub_a, &bad_digest, &sig).is_err());
        let mut bad_sig = sig;
        let last_idx = bad_sig.len() - 1;
        bad_sig[last_idx] ^= 0x01;
        assert!(p256_ecdsa_verify_der(&pub_a, &digest, &bad_sig).is_err());
        Ok(())
    }

    #[test]
    fn rfc8032_ed25519_test_vector_1() -> Result<(), TlsError> {
        let seed: [u8; 32] =
            hex_decode("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60")?
                .as_slice()
                .try_into()
                .map_err(|_| TlsError::Crypto("bad ed25519 seed"))?;
        let pub_key = ed25519_public_key(&seed);
        assert_eq!(
            pub_key.as_slice(),
            hex_decode("d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a")?
                .as_slice()
        );
        let sig = ed25519_sign(&seed, b"");
        let expected_sig = hex_decode(
            "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e06522490155\
5fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b",
        )?;
        assert_eq!(sig.as_slice(), expected_sig.as_slice());
        ed25519_verify(&pub_key, b"", &sig)?;
        assert!(ed25519_verify(&pub_key, b"x", &sig).is_err());
        Ok(())
    }
}
