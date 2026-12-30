//! Pure-safe-Rust SHA-384, HMAC-SHA-384, HKDF-SHA-384, and AES-256-GCM primitives for
//! `TLS_AES_256_GCM_SHA384` (`0x1302`).
//!
//! Reuses the branchless `GF(2^8)` AES S-box and `GF(2^128)` GHASH from [`super::crypto`] and
//! `sha2::Sha384` for FIPS 180-4 SHA-384 compression.

use sha2::{Digest, Sha384};

use super::TlsError;
use super::crypto::{
    AES_RCON, TAG_LEN, aes_gcm_j0, aes_sbox, aes_xtime, ct_eq, gcm_inc32, ghash, wipe_bytes,
};

/// SHA-384 digest length in bytes.
pub(crate) const SHA384_LEN: usize = 48;
/// SHA-384 compression block length in bytes (RFC 2104 / FIPS 180-4).
const SHA384_BLOCK_LEN: usize = 128;
/// Expanded AES-256 round key buffer length in bytes (`15 * 16`).
const AES256_ROUND_KEYS_LEN: usize = 240;

/// Incremental SHA-384 transcript hasher supporting non-consuming snapshots.
#[derive(Clone)]
pub(crate) struct Sha384Hasher {
    inner: Sha384,
}

impl Sha384Hasher {
    /// Start an empty SHA-384 digest state.
    pub(crate) fn new() -> Self {
        Self {
            inner: Sha384::new(),
        }
    }

    /// Feed `data` into the running digest.
    pub(crate) fn update(&mut self, data: &[u8]) {
        self.inner.update(data);
    }

    /// Snapshot the 48-byte digest of all bytes fed so far without consuming the hasher.
    pub(crate) fn current_hash(&self) -> [u8; SHA384_LEN] {
        let digest = self.inner.clone().finalize();
        let mut out = [0_u8; SHA384_LEN];
        out.copy_from_slice(&digest);
        out
    }
}

/// Compute FIPS 180-4 SHA-384 over `data`.
pub(crate) fn sha384(data: &[u8]) -> [u8; SHA384_LEN] {
    let digest = Sha384::digest(data);
    let mut out = [0_u8; SHA384_LEN];
    out.copy_from_slice(&digest);
    out
}

/// Compute HMAC-SHA-384 (RFC 2104) over a sequence of slices using `key`.
pub(crate) fn hmac_sha384_slices(key: &[u8], parts: &[&[u8]]) -> [u8; SHA384_LEN] {
    let mut key_block = [0_u8; SHA384_BLOCK_LEN];
    if key.len() > SHA384_BLOCK_LEN {
        let hashed = sha384(key);
        key_block[..SHA384_LEN].copy_from_slice(&hashed);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = key_block.map(|byte| byte ^ 0x36);
    let mut opad = key_block.map(|byte| byte ^ 0x5c);

    let mut inner_hasher = Sha384::new();
    inner_hasher.update(ipad);
    for part in parts {
        inner_hasher.update(part);
    }
    let mut inner_digest = [0_u8; SHA384_LEN];
    inner_digest.copy_from_slice(&inner_hasher.finalize());

    let mut outer_hasher = Sha384::new();
    outer_hasher.update(opad);
    outer_hasher.update(inner_digest);
    let mut mac = [0_u8; SHA384_LEN];
    mac.copy_from_slice(&outer_hasher.finalize());

    wipe_bytes(&mut key_block);
    wipe_bytes(&mut ipad);
    wipe_bytes(&mut opad);
    wipe_bytes(&mut inner_digest);
    mac
}

/// Compute HMAC-SHA-384 (RFC 2104) over `data` using `key`.
pub(crate) fn hmac_sha384(key: &[u8], data: &[u8]) -> [u8; SHA384_LEN] {
    hmac_sha384_slices(key, &[data])
}

/// RFC 5869 `HKDF-Extract(salt, ikm)` over SHA-384.
pub(crate) fn hkdf_extract_sha384(salt: &[u8], ikm: &[u8]) -> [u8; SHA384_LEN] {
    let zero_salt = [0_u8; SHA384_LEN];
    let effective_salt = if salt.is_empty() {
        &zero_salt[..]
    } else {
        salt
    };
    hmac_sha384(effective_salt, ikm)
}

/// RFC 5869 `HKDF-Expand(prk, info, out.len())` over SHA-384.
pub(crate) fn hkdf_expand_sha384(
    prk: &[u8; SHA384_LEN],
    info: &[u8],
    out: &mut [u8],
) -> Result<(), TlsError> {
    if out.len() > 255 * SHA384_LEN {
        return Err(TlsError::Crypto(
            "HKDF-SHA-384 output length exceeds RFC 5869 limit",
        ));
    }
    let mut prev = [0_u8; SHA384_LEN];
    let mut prev_len = 0_usize;
    let mut offset = 0_usize;
    let mut counter = 1_u8;

    while offset < out.len() {
        let block = hmac_sha384_slices(prk, &[&prev[..prev_len], info, &[counter]]);
        prev = block;
        prev_len = SHA384_LEN;

        let take = (out.len() - offset).min(SHA384_LEN);
        out[offset..offset + take].copy_from_slice(&prev[..take]);
        offset += take;
        if offset < out.len() {
            counter = counter
                .checked_add(1)
                .ok_or(TlsError::Crypto("HKDF-SHA-384 counter overflow"))?;
        }
    }
    wipe_bytes(&mut prev);
    Ok(())
}

/// Expand a 256-bit key into 15 AES-256 round keys (240 bytes) per FIPS 197 §5.2.
fn aes256_expand_key(key: &[u8; 32]) -> [u8; AES256_ROUND_KEYS_LEN] {
    let mut round_keys = [0_u8; AES256_ROUND_KEYS_LEN];
    round_keys[..32].copy_from_slice(key);
    for word_idx in 8..60 {
        let prev_start = (word_idx - 1) * 4;
        let mut temp = [
            round_keys[prev_start],
            round_keys[prev_start + 1],
            round_keys[prev_start + 2],
            round_keys[prev_start + 3],
        ];
        if word_idx % 8 == 0 {
            let rotated = [
                aes_sbox(temp[1]) ^ AES_RCON[(word_idx / 8) - 1],
                aes_sbox(temp[2]),
                aes_sbox(temp[3]),
                aes_sbox(temp[0]),
            ];
            temp = rotated;
        } else if word_idx % 8 == 4 {
            temp = [
                aes_sbox(temp[0]),
                aes_sbox(temp[1]),
                aes_sbox(temp[2]),
                aes_sbox(temp[3]),
            ];
        }
        let back_start = (word_idx - 8) * 4;
        let dst_start = word_idx * 4;
        for lane in 0..4 {
            round_keys[dst_start + lane] = round_keys[back_start + lane] ^ temp[lane];
        }
    }
    round_keys
}

/// Encrypt one 16-byte block with 14-round expanded AES-256 round keys.
fn aes256_encrypt_block(round_keys: &[u8; AES256_ROUND_KEYS_LEN], input: &[u8; 16]) -> [u8; 16] {
    let mut state = *input;
    for (slot, &rk) in state.iter_mut().zip(&round_keys[..16]) {
        *slot ^= rk;
    }

    for round in 1..=14 {
        for slot in &mut state {
            *slot = aes_sbox(*slot);
        }
        // ShiftRows (column-major layout: index = row + 4 * col).
        let shifted = [
            state[0], state[5], state[10], state[15], state[4], state[9], state[14], state[3],
            state[8], state[13], state[2], state[7], state[12], state[1], state[6], state[11],
        ];
        state = shifted;

        if round < 14 {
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

fn gcm256_ctr_xor(round_keys: &[u8; AES256_ROUND_KEYS_LEN], j0: &[u8; 16], data: &mut [u8]) {
    let mut counter = *j0;
    for chunk in data.chunks_mut(16) {
        gcm_inc32(&mut counter);
        let mut mask = aes256_encrypt_block(round_keys, &counter);
        for (dst, &keystream_byte) in chunk.iter_mut().zip(&mask) {
            *dst ^= keystream_byte;
        }
        wipe_bytes(&mut mask);
    }
}

/// Encrypt `data` in place with AES-256-GCM (96-bit nonce) and return the 16-byte tag.
pub(crate) fn aes_256_gcm_seal(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    data: &mut [u8],
) -> [u8; TAG_LEN] {
    let mut round_keys = aes256_expand_key(key);
    let mut subkey = aes256_encrypt_block(&round_keys, &[0_u8; 16]);
    let j0 = aes_gcm_j0(nonce);
    let mut tag_mask = aes256_encrypt_block(&round_keys, &j0);

    gcm256_ctr_xor(&round_keys, &j0, data);
    let mut tag = ghash(&subkey, aad, data);
    for (dst, &mask_byte) in tag.iter_mut().zip(&tag_mask) {
        *dst ^= mask_byte;
    }

    wipe_bytes(&mut round_keys);
    wipe_bytes(&mut subkey);
    wipe_bytes(&mut tag_mask);
    tag
}

/// Authenticate `tag` and decrypt `data` in place with AES-256-GCM (96-bit nonce).
pub(crate) fn aes_256_gcm_open(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    data: &mut [u8],
    tag: &[u8; TAG_LEN],
) -> Result<(), TlsError> {
    let mut round_keys = aes256_expand_key(key);
    let mut subkey = aes256_encrypt_block(&round_keys, &[0_u8; 16]);
    let j0 = aes_gcm_j0(nonce);
    let mut tag_mask = aes256_encrypt_block(&round_keys, &j0);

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
        return Err(TlsError::Crypto("AES-256-GCM authentication failed"));
    }
    gcm256_ctr_xor(&round_keys, &j0, data);
    wipe_bytes(&mut round_keys);
    Ok(())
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
        let mut out = Vec::with_capacity(bytes.len() / 2);
        for pair in bytes.as_chunks::<2>().0 {
            out.push((nibble(pair[0])? << 4) | nibble(pair[1])?);
        }
        Ok(out)
    }

    #[test]
    fn fips180_4_sha384_and_rfc4231_hmac_sha384_vectors() -> Result<(), TlsError> {
        let empty = sha384(b"");
        assert_eq!(
            empty.as_slice(),
            hex_decode(
                "38b060a751ac96384cd9327eb1b1e36a21fdb71114be0743\
4c0cc7bf63f6e1da274edebfe76f65fbd51ad2f14898b95b"
            )?
            .as_slice()
        );

        let mut hasher = Sha384Hasher::new();
        hasher.update(b"ab");
        hasher.update(b"c");
        assert_eq!(
            hasher.current_hash().as_slice(),
            hex_decode(
                "cb00753f45a35e8bb5a03d699ac65007272c32ab0eded163\
1a8b605a43ff5bed8086072ba1e7cc2358baeca134c825a7"
            )?
            .as_slice()
        );

        // RFC 4231 Test Case 2 (HMAC-SHA-384).
        let mac = hmac_sha384(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            mac.as_slice(),
            hex_decode(
                "af45d2e376484031617f78d2b58a6b1b9c7ef464f5a01b47\
e42ec3736322445e8e2240ca5e69e2c78b3239ecfab21649"
            )?
            .as_slice()
        );

        // Long key (> 128 bytes) triggers SHA-384 key hashing in HMAC.
        let long_key = [0xaa_u8; 131];
        let hashed_key = sha384(&long_key);
        assert_eq!(
            hmac_sha384(&long_key, b"payload"),
            hmac_sha384(&hashed_key, b"payload")
        );

        // HKDF-SHA-384 extract + multi-block expand matches manual RFC 5869 blocks.
        let prk = hkdf_extract_sha384(b"salt", b"ikm");
        let mut okm = [0_u8; 80];
        hkdf_expand_sha384(&prk, b"info", &mut okm)?;
        let t1 = hmac_sha384_slices(&prk, &[b"info", &[1]]);
        let t2 = hmac_sha384_slices(&prk, &[&t1, b"info", &[2]]);
        assert_eq!(&okm[..48], &t1);
        assert_eq!(&okm[48..], &t2[..32]);
        Ok(())
    }

    #[test]
    fn fips197_c3_and_sp800_38d_aes256_gcm_vectors() -> Result<(), TlsError> {
        // FIPS 197 Appendix C.3 AES-256 ECB test vector.
        let key_vec =
            hex_decode("000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f")?;
        let key: [u8; 32] = key_vec
            .as_slice()
            .try_into()
            .map_err(|_| TlsError::Crypto("bad aes-256 key len"))?;
        let pt_vec = hex_decode("00112233445566778899aabbccddeeff")?;
        let pt: [u8; 16] = pt_vec
            .as_slice()
            .try_into()
            .map_err(|_| TlsError::Crypto("bad aes block len"))?;
        let rk = aes256_expand_key(&key);
        let ct = aes256_encrypt_block(&rk, &pt);
        assert_eq!(
            ct.as_slice(),
            hex_decode("8ea2b7ca516745bfeafc49904b496089")?.as_slice()
        );

        // NIST SP 800-38D Test Case 13 (zero key, zero IV, empty PT, empty AAD).
        let zero_key = [0_u8; 32];
        let zero_nonce = [0_u8; 12];
        let mut empty = [];
        let tc13_tag = aes_256_gcm_seal(&zero_key, &zero_nonce, &[], &mut empty);
        assert_eq!(
            tc13_tag.as_slice(),
            hex_decode("530f8afbc74536b9a963b4f1c4cb738b")?.as_slice()
        );

        // NIST SP 800-38D Test Case 14 (zero key, zero IV, 16-byte zero PT, empty AAD).
        let mut tc14_buf = [0_u8; 16];
        let tc14_tag = aes_256_gcm_seal(&zero_key, &zero_nonce, &[], &mut tc14_buf);
        assert_eq!(
            tc14_buf.as_slice(),
            hex_decode("cea7403d4d606b6e074ec5d3baf39d18")?.as_slice()
        );
        assert_eq!(
            tc14_tag.as_slice(),
            hex_decode("d0d1c8a799996bf0265b98b5d48ab919")?.as_slice()
        );
        aes_256_gcm_open(&zero_key, &zero_nonce, &[], &mut tc14_buf, &tc14_tag)?;
        assert_eq!(tc14_buf, [0_u8; 16]);

        let mut bad_tag = tc14_tag;
        bad_tag[0] ^= 0x01;
        assert!(aes_256_gcm_open(&zero_key, &zero_nonce, &[], &mut tc14_buf, &bad_tag).is_err());

        // Multi-block seal/open round-trip with non-empty AAD.
        let aad = b"tls13-aes256-aad";
        let message = b"enterprise TLS_AES_256_GCM_SHA384 verification payload";
        let mut buf = message.to_vec();
        let tag = aes_256_gcm_seal(&key, &[0x42_u8; 12], aad, &mut buf);
        assert_ne!(buf.as_slice(), message.as_slice());
        aes_256_gcm_open(&key, &[0x42_u8; 12], aad, &mut buf, &tag)?;
        assert_eq!(buf.as_slice(), message.as_slice());
        Ok(())
    }
}
