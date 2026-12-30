//! Pure-safe-Rust RSA (2048..4096-bit) modular exponentiation, RFC 8017 EMSA-PSS-SHA256
//! (`rsa_pss_rsae_sha256` `0x0804` and X.509 `id-RSASSA-PSS`), and EMSA-PKCS1-v1_5
//! (`sha256WithRSAEncryption` / `sha384WithRSAEncryption`) signing and verification.

use std::fmt;

use super::crypto::{SHA256_LEN, ct_eq, fill_random, sha256, wipe_bytes, wipe_words};
use super::record::{ALERT_BAD_CERTIFICATE, ALERT_DECRYPT_ERROR};
use super::sha384_aes256::sha384;
use super::{DerReader, MAX_TLS_PREALLOC, TlsError, parse_alg_id_oid};

/// Maximum RSA modulus width in 64-bit limbs (`64 * 64 = 4096` bits).
const MAX_LIMBS: usize = 64;
/// Maximum RSA modulus size in bytes (`4096 / 8`).
const MAX_MOD_BYTES: usize = MAX_LIMBS * 8;
/// Minimum accepted RSA modulus size in bits.
const MIN_RSA_BITS: usize = 2048;
/// Maximum accepted RSA modulus size in bits.
const MAX_RSA_BITS: usize = 4096;

/// ASN.1 DER OID payload for `rsaEncryption` (`1.2.840.113549.1.1.1`).
pub(crate) const OID_RSA_ENCRYPTION: &[u8] =
    &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01];
/// ASN.1 DER OID payload for `id-mgf1` (`1.2.840.113549.1.1.8`).
const OID_MGF1: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x08];
/// ASN.1 DER OID payload for `id-RSASSA-PSS` (`1.2.840.113549.1.1.10`).
pub(crate) const OID_RSASSA_PSS: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0a];
/// ASN.1 DER OID payload for `sha256WithRSAEncryption` (`1.2.840.113549.1.1.11`).
pub(crate) const OID_SHA256_WITH_RSA: &[u8] =
    &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b];
/// ASN.1 DER OID payload for `sha384WithRSAEncryption` (`1.2.840.113549.1.1.12`).
pub(crate) const OID_SHA384_WITH_RSA: &[u8] =
    &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0c];
/// ASN.1 DER OID payload for `id-sha256` (`2.16.840.1.101.3.4.2.1`).
const OID_SHA256: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01];
/// ASN.1 DER OID payload for `id-sha384` (`2.16.840.1.101.3.4.2.2`).
const OID_SHA384: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x02];

/// RFC 8017 §9.2 `DigestInfo` prefix for SHA-256.
const DIGEST_INFO_SHA256: [u8; 19] = [
    0x30, 0x31, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01, 0x05,
    0x00, 0x04, 0x20,
];

/// RFC 8017 §9.2 `DigestInfo` prefix for SHA-384.
const DIGEST_INFO_SHA384: [u8; 19] = [
    0x30, 0x41, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x02, 0x05,
    0x00, 0x04, 0x30,
];

/// Fixed-capacity little-endian unsigned integer supporting up to 4096 bits.
#[derive(Clone, Debug, PartialEq, Eq)]
struct BigUint {
    limbs: [u64; MAX_LIMBS],
    len: usize,
}

impl Default for BigUint {
    fn default() -> Self {
        Self::zero()
    }
}

impl BigUint {
    const fn zero() -> Self {
        Self {
            limbs: [0_u64; MAX_LIMBS],
            len: 0,
        }
    }

    fn trim(&mut self) {
        while self.len > 0 && self.limbs[self.len - 1] == 0 {
            self.len -= 1;
        }
    }

    fn wipe(&mut self) {
        wipe_words(&mut self.limbs);
        self.len = 0;
    }

    const fn is_zero(&self) -> bool {
        self.len == 0
    }

    const fn is_odd(&self) -> bool {
        self.len > 0 && (self.limbs[0] & 1) == 1
    }

    fn bit_len(&self) -> usize {
        if self.len == 0 {
            return 0;
        }
        (self.len - 1) * 64 + (64 - self.limbs[self.len - 1].leading_zeros() as usize)
    }

    fn from_be_bytes(bytes: &[u8]) -> Result<Self, TlsError> {
        let first_nz = bytes.iter().position(|&b| b != 0);
        let Some(start) = first_nz else {
            return Ok(Self::zero());
        };
        let sig = &bytes[start..];
        if sig.len() > MAX_MOD_BYTES {
            return Err(TlsError::Certificate("RSA integer exceeds 4096 bits"));
        }
        let mut out = Self::zero();
        let mut limb_idx = 0_usize;
        let mut pos = sig.len();
        while pos > 0 {
            let chunk_start = pos.saturating_sub(8);
            let mut buf = [0_u8; 8];
            let chunk = &sig[chunk_start..pos];
            buf[8 - chunk.len()..].copy_from_slice(chunk);
            out.limbs[limb_idx] = u64::from_be_bytes(buf);
            limb_idx += 1;
            pos = chunk_start;
        }
        out.len = limb_idx;
        out.trim();
        Ok(out)
    }

    fn to_be_bytes(&self, width: usize) -> Vec<u8> {
        let mut out = vec![0_u8; width];
        for (limb_idx, &limb) in self.limbs.iter().enumerate().take(self.len) {
            let be = limb.to_be_bytes();
            let base = limb_idx * 8;
            for (offset, &byte) in be.iter().rev().enumerate() {
                if base + offset < width {
                    out[width - 1 - (base + offset)] = byte;
                }
            }
        }
        out
    }

    fn cmp_raw(left: &[u64; MAX_LIMBS], right: &[u64; MAX_LIMBS], k: usize) -> std::cmp::Ordering {
        for idx in (0..k).rev() {
            match left[idx].cmp(&right[idx]) {
                std::cmp::Ordering::Equal => {}
                other => return other,
            }
        }
        std::cmp::Ordering::Equal
    }

    fn lt(&self, other: &Self) -> bool {
        let k = self.len.max(other.len);
        Self::cmp_raw(&self.limbs, &other.limbs, k) == std::cmp::Ordering::Less
    }

    fn ge_slice(&self, other: &Self, k: usize) -> bool {
        Self::cmp_raw(&self.limbs, &other.limbs, k) != std::cmp::Ordering::Less
    }

    fn get_bit(&self, bit_idx: usize) -> u64 {
        let limb_idx = bit_idx / 64;
        if limb_idx >= self.len {
            0
        } else {
            (self.limbs[limb_idx] >> (bit_idx % 64)) & 1
        }
    }
}

/// Constant-time conditional subtraction `a = a - m` when `carry_out != 0 || a >= m`.
fn ct_sub_mod_in_place(a: &mut [u64; MAX_LIMBS], m: &[u64; MAX_LIMBS], k: usize, carry_out: u64) {
    let mut diff = [0_u64; MAX_LIMBS];
    let mut borrow = 0_u128;
    for j in 0..k {
        let sub = u128::from(a[j])
            .wrapping_sub(u128::from(m[j]))
            .wrapping_sub(borrow);
        diff[j] = sub as u64;
        borrow = (sub >> 127) & 1;
    }
    let do_sub = carry_out != 0 || borrow == 0;
    let mask = 0_u64.wrapping_sub(u64::from(do_sub));
    for j in 0..k {
        a[j] = (a[j] & !mask) | (diff[j] & mask);
    }
}

/// Compute `a = (2 * a) mod m` for `a < m` (with `m` having `k` limbs).
fn double_mod(a: &mut [u64; MAX_LIMBS], m: &[u64; MAX_LIMBS], k: usize) {
    let mut carry = 0_u64;
    for slot in &mut a[..k] {
        let next_carry = *slot >> 63;
        *slot = (*slot << 1) | carry;
        carry = next_carry;
    }
    ct_sub_mod_in_place(a, m, k, carry);
}

/// Reduce an arbitrary non-negative `x` modulo `m` (assuming `m > 0`).
fn mod_reduce(x: &BigUint, m: &BigUint) -> BigUint {
    let k = m.len;
    if x.len < k || (x.len == k && !x.ge_slice(m, k)) {
        return x.clone();
    }
    let mut rem = [0_u64; MAX_LIMBS];
    let bits = x.bit_len();
    for bit_idx in (0..bits).rev() {
        let mut carry = x.get_bit(bit_idx);
        for slot in &mut rem[..k] {
            let next_carry = *slot >> 63;
            *slot = (*slot << 1) | carry;
            carry = next_carry;
        }
        ct_sub_mod_in_place(&mut rem, &m.limbs, k, carry);
    }
    let mut out = BigUint { limbs: rem, len: k };
    out.trim();
    out
}

/// Compute `-m0^{-1} mod 2^64` via Newton-Raphson iteration (requires odd `m0`).
fn mont_n0_inv(m0: u64) -> u64 {
    let mut inv = m0;
    for _ in 0..5 {
        inv = inv.wrapping_mul(2_u64.wrapping_sub(m0.wrapping_mul(inv)));
    }
    inv.wrapping_neg()
}

/// Compute `R^2 mod m` where `R = 2^{64 * k}`.
fn mont_r2(m: &BigUint) -> [u64; MAX_LIMBS] {
    let mut r2 = [0_u64; MAX_LIMBS];
    r2[0] = 1;
    let total_doublings = 128 * m.len;
    for _ in 0..total_doublings {
        double_mod(&mut r2, &m.limbs, m.len);
    }
    r2
}

/// CIOS Montgomery multiplication: returns `lhs * rhs * R^{-1} mod modulus` for `lhs, rhs < modulus`.
fn mont_mul(
    lhs: &[u64; MAX_LIMBS],
    rhs: &[u64; MAX_LIMBS],
    modulus: &[u64; MAX_LIMBS],
    limb_len: usize,
    n0_inv: u64,
) -> [u64; MAX_LIMBS] {
    let mut acc = [0_u64; MAX_LIMBS + 2];
    for &lhs_limb in &lhs[..limb_len] {
        let ai_w = u128::from(lhs_limb);
        let mut carry = 0_u128;
        for j in 0..limb_len {
            let sum = u128::from(acc[j]) + ai_w * u128::from(rhs[j]) + carry;
            acc[j] = sum as u64;
            carry = sum >> 64;
        }
        let sum = u128::from(acc[limb_len]) + carry;
        acc[limb_len] = sum as u64;
        acc[limb_len + 1] = (sum >> 64) as u64;

        let factor = acc[0].wrapping_mul(n0_inv);
        let u_w = u128::from(factor);
        let sum0 = u128::from(acc[0]) + u_w * u128::from(modulus[0]);
        let mut red_carry = sum0 >> 64;
        for j in 1..limb_len {
            let sum = u128::from(acc[j]) + u_w * u128::from(modulus[j]) + red_carry;
            acc[j - 1] = sum as u64;
            red_carry = sum >> 64;
        }
        let sum_top = u128::from(acc[limb_len]) + red_carry;
        acc[limb_len - 1] = sum_top as u64;
        acc[limb_len] = acc[limb_len + 1] + (sum_top >> 64) as u64;
        acc[limb_len + 1] = 0;
    }

    let mut out = [0_u64; MAX_LIMBS];
    out[..limb_len].copy_from_slice(&acc[..limb_len]);
    ct_sub_mod_in_place(&mut out, modulus, limb_len, acc[limb_len]);
    wipe_words(&mut acc);
    out
}

/// Compute `base^exp mod m` for odd modulus `m`. When `secret_exp` is true, avoids branching on
/// exponent bits and wipes intermediate Montgomery accumulators.
fn mod_exp(base: &BigUint, exp: &BigUint, m: &BigUint, secret_exp: bool) -> BigUint {
    let k = m.len;
    if k == 0 || !m.is_odd() {
        return BigUint::zero();
    }
    let reduced = mod_reduce(base, m);
    let n0_inv = mont_n0_inv(m.limbs[0]);
    let r2 = mont_r2(m);
    let mut one_raw = [0_u64; MAX_LIMBS];
    one_raw[0] = 1;

    let mut base_mont = mont_mul(&reduced.limbs, &r2, &m.limbs, k, n0_inv);
    let mut acc = mont_mul(&one_raw, &r2, &m.limbs, k, n0_inv);
    let exp_bits = exp.bit_len();

    for bit_idx in (0..exp_bits).rev() {
        acc = mont_mul(&acc, &acc, &m.limbs, k, n0_inv);
        let bit = exp.get_bit(bit_idx);
        if secret_exp {
            let mut prod = mont_mul(&acc, &base_mont, &m.limbs, k, n0_inv);
            let mask = 0_u64.wrapping_sub(bit);
            for j in 0..k {
                acc[j] = (acc[j] & !mask) | (prod[j] & mask);
            }
            wipe_words(&mut prod);
        } else if bit == 1 {
            acc = mont_mul(&acc, &base_mont, &m.limbs, k, n0_inv);
        }
    }

    let result_limbs = mont_mul(&acc, &one_raw, &m.limbs, k, n0_inv);
    if secret_exp {
        wipe_words(&mut base_mont);
        wipe_words(&mut acc);
    }
    let mut out = BigUint {
        limbs: result_limbs,
        len: k,
    };
    out.trim();
    out
}

/// Exact integer multiplication `a * b` (assuming product fits in `MAX_LIMBS`).
fn big_mul_fits(a: &BigUint, b: &BigUint) -> Result<BigUint, TlsError> {
    if a.len + b.len > MAX_LIMBS + 1 {
        return Err(TlsError::Crypto("RSA CRT product exceeds 4096 bits"));
    }
    let mut out = BigUint::zero();
    for i in 0..a.len {
        let ai = u128::from(a.limbs[i]);
        let mut carry = 0_u128;
        for j in 0..b.len {
            if i + j >= MAX_LIMBS {
                return Err(TlsError::Crypto("RSA CRT product overflow"));
            }
            let sum = u128::from(out.limbs[i + j]) + ai * u128::from(b.limbs[j]) + carry;
            out.limbs[i + j] = sum as u64;
            carry = sum >> 64;
        }
        if carry != 0 {
            if i + b.len >= MAX_LIMBS {
                return Err(TlsError::Crypto("RSA CRT product carry overflow"));
            }
            out.limbs[i + b.len] = carry as u64;
        }
    }
    out.len = (a.len + b.len).min(MAX_LIMBS);
    out.trim();
    Ok(out)
}

/// Exact addition `a + b` (assuming sum fits in `MAX_LIMBS`).
fn big_add_fits(a: &BigUint, b: &BigUint) -> Result<BigUint, TlsError> {
    let mut out = BigUint::zero();
    let max_len = a.len.max(b.len);
    let mut carry = 0_u128;
    for idx in 0..max_len {
        let sum = u128::from(a.limbs[idx]) + u128::from(b.limbs[idx]) + carry;
        out.limbs[idx] = sum as u64;
        carry = sum >> 64;
    }
    if carry != 0 {
        if max_len >= MAX_LIMBS {
            return Err(TlsError::Crypto("RSA CRT sum overflow"));
        }
        out.limbs[max_len] = carry as u64;
        out.len = max_len + 1;
    } else {
        out.len = max_len;
    }
    out.trim();
    Ok(out)
}

/// Modular subtraction `(a - b) mod m` assuming `a < m` and `b < m`.
fn sub_mod(a: &BigUint, b: &BigUint, m: &BigUint) -> BigUint {
    let k = m.len;
    let mut diff = [0_u64; MAX_LIMBS];
    let mut borrow = 0_u128;
    for j in 0..k {
        let sub = u128::from(a.limbs[j])
            .wrapping_sub(u128::from(b.limbs[j]))
            .wrapping_sub(borrow);
        diff[j] = sub as u64;
        borrow = (sub >> 127) & 1;
    }
    let mask = 0_u64.wrapping_sub((borrow & 1) as u64);
    let mut carry = 0_u128;
    for j in 0..k {
        let sum = u128::from(diff[j]) + (u128::from(m.limbs[j]) & u128::from(mask)) + carry;
        diff[j] = sum as u64;
        carry = sum >> 64;
    }
    let mut out = BigUint {
        limbs: diff,
        len: k,
    };
    out.trim();
    out
}

/// Modular multiplication `(a * b) mod m` for odd `m`.
fn mul_mod(a: &BigUint, b: &BigUint, m: &BigUint) -> BigUint {
    let k = m.len;
    let n0_inv = mont_n0_inv(m.limbs[0]);
    let r2 = mont_r2(m);
    let a_m = mont_mul(&a.limbs, &r2, &m.limbs, k, n0_inv);
    let b_m = mont_mul(&b.limbs, &r2, &m.limbs, k, n0_inv);
    let prod_m = mont_mul(&a_m, &b_m, &m.limbs, k, n0_inv);
    let mut one_raw = [0_u64; MAX_LIMBS];
    one_raw[0] = 1;
    let res = mont_mul(&prod_m, &one_raw, &m.limbs, k, n0_inv);
    let mut out = BigUint { limbs: res, len: k };
    out.trim();
    out
}

/// Validated RSA public key (`2048..=4096` bits).
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct RsaPublicKey {
    modulus: BigUint,
    exponent: BigUint,
    mod_bits: usize,
    mod_bytes: usize,
}

impl fmt::Debug for RsaPublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RsaPublicKey")
            .field("mod_bits", &self.mod_bits)
            .finish_non_exhaustive()
    }
}

impl RsaPublicKey {
    fn verify_raw(&self, sig: &[u8]) -> Result<Vec<u8>, TlsError> {
        if sig.len() != self.mod_bytes {
            return Err(TlsError::Alert(
                ALERT_DECRYPT_ERROR,
                "RSA signature length does not match modulus",
            ));
        }
        let s = BigUint::from_be_bytes(sig)
            .map_err(|_| TlsError::Alert(ALERT_DECRYPT_ERROR, "invalid RSA signature integer"))?;
        if !s.lt(&self.modulus) {
            return Err(TlsError::Alert(
                ALERT_DECRYPT_ERROR,
                "RSA signature integer exceeds modulus",
            ));
        }
        let m = mod_exp(&s, &self.exponent, &self.modulus, false);
        Ok(m.to_be_bytes(self.mod_bytes))
    }
}

/// Validated RSA private key with optional CRT components (`2048..=4096` bits).
pub(crate) struct RsaPrivateKey {
    pub(crate) public: RsaPublicKey,
    d: BigUint,
    p: BigUint,
    q: BigUint,
    dp: BigUint,
    dq: BigUint,
    qinv: BigUint,
}

impl Drop for RsaPrivateKey {
    fn drop(&mut self) {
        self.d.wipe();
        self.p.wipe();
        self.q.wipe();
        self.dp.wipe();
        self.dq.wipe();
        self.qinv.wipe();
    }
}

impl fmt::Debug for RsaPrivateKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RsaPrivateKey")
            .field("mod_bits", &self.public.mod_bits)
            .field("d", &"[REDACTED]")
            .finish_non_exhaustive()
    }
}

impl RsaPrivateKey {
    fn sign_raw(&self, em: &[u8]) -> Result<Vec<u8>, TlsError> {
        if em.len() != self.public.mod_bytes {
            return Err(TlsError::Crypto("RSA encoded message length mismatch"));
        }
        let mut msg = BigUint::from_be_bytes(em)?;
        if !msg.lt(&self.public.modulus) {
            msg.wipe();
            return Err(TlsError::Crypto("RSA encoded message exceeds modulus"));
        }

        let has_crt = self.p.is_odd()
            && self.q.is_odd()
            && !self.dp.is_zero()
            && !self.dq.is_zero()
            && !self.qinv.is_zero();

        let mut sig = if has_crt {
            let mut mp = mod_reduce(&msg, &self.p);
            let mut mq = mod_reduce(&msg, &self.q);
            let mut s1 = mod_exp(&mp, &self.dp, &self.p, true);
            let mut s2 = mod_exp(&mq, &self.dq, &self.q, true);
            let mut s2_p = mod_reduce(&s2, &self.p);
            let mut diff = sub_mod(&s1, &s2_p, &self.p);
            let mut h = mul_mod(&self.qinv, &diff, &self.p);
            let mut hq = big_mul_fits(&h, &self.q)?;
            let res = big_add_fits(&s2, &hq)?;
            mp.wipe();
            mq.wipe();
            s1.wipe();
            s2.wipe();
            s2_p.wipe();
            diff.wipe();
            h.wipe();
            hq.wipe();
            res
        } else {
            mod_exp(&msg, &self.d, &self.public.modulus, true)
        };

        // Verify signature against the public key to guard against key corruption or faults.
        let check = mod_exp(&sig, &self.public.exponent, &self.public.modulus, false);
        let ok = check == msg;
        msg.wipe();
        if !ok {
            sig.wipe();
            return Err(TlsError::Crypto(
                "RSA private key signature self-check failed",
            ));
        }
        let bytes = sig.to_be_bytes(self.public.mod_bytes);
        sig.wipe();
        Ok(bytes)
    }
}

/// Validate and decode a non-negative minimal ASN.1 DER INTEGER payload.
fn parse_der_uint(val: &[u8]) -> Result<BigUint, TlsError> {
    if val.is_empty() {
        return Err(TlsError::Certificate("empty DER INTEGER"));
    }
    if (val[0] & 0x80) != 0 {
        return Err(TlsError::Certificate("negative RSA DER INTEGER"));
    }
    let trimmed = if val[0] == 0x00 {
        if val.len() > 1 && (val[1] & 0x80) == 0 {
            return Err(TlsError::Certificate("non-minimal DER INTEGER"));
        }
        &val[1..]
    } else {
        val
    };
    BigUint::from_be_bytes(trimmed)
}

fn validate_rsa_public(modulus: BigUint, exponent: BigUint) -> Result<RsaPublicKey, TlsError> {
    let mod_bits = modulus.bit_len();
    if !(MIN_RSA_BITS..=MAX_RSA_BITS).contains(&mod_bits) || !modulus.is_odd() {
        return Err(TlsError::Certificate(
            "RSA modulus must be odd and between 2048 and 4096 bits",
        ));
    }
    let three = BigUint {
        limbs: {
            let mut l = [0_u64; MAX_LIMBS];
            l[0] = 3;
            l
        },
        len: 1,
    };
    if !exponent.is_odd() || exponent.lt(&three) || !exponent.lt(&modulus) {
        return Err(TlsError::Certificate("invalid RSA public exponent"));
    }
    Ok(RsaPublicKey {
        modulus,
        exponent,
        mod_bits,
        mod_bytes: mod_bits.div_ceil(8),
    })
}

/// Parse an ASN.1 DER `RSAPublicKey` (from `SubjectPublicKeyInfo` BIT STRING payload).
pub(crate) fn parse_rsa_public_key_der(der: &[u8]) -> Result<RsaPublicKey, TlsError> {
    let mut outer = DerReader::new(der);
    let (_, body) = outer.expect_tag(0x30)?;
    if !outer.is_empty() {
        return Err(TlsError::Certificate("trailing bytes after RSAPublicKey"));
    }
    let mut seq = DerReader::new(body);
    let (_, n_bytes) = seq.expect_tag(0x02)?;
    let (_, e_bytes) = seq.expect_tag(0x02)?;
    if !seq.is_empty() {
        return Err(TlsError::Certificate("trailing fields in RSAPublicKey"));
    }
    let modulus = parse_der_uint(n_bytes)?;
    let exponent = parse_der_uint(e_bytes)?;
    validate_rsa_public(modulus, exponent)
}

/// Parse an ASN.1 DER PKCS#1 `RSAPrivateKey`.
pub(crate) fn parse_rsa_private_key_pkcs1(der: &[u8]) -> Result<RsaPrivateKey, TlsError> {
    let mut outer = DerReader::new(der);
    let (_, body) = outer.expect_tag(0x30)?;
    if !outer.is_empty() {
        return Err(TlsError::Certificate("trailing bytes after RSAPrivateKey"));
    }
    let mut seq = DerReader::new(body);
    let (_, version) = seq.expect_tag(0x02)?;
    if version != [0x00] {
        return Err(TlsError::Certificate("unsupported RSAPrivateKey version"));
    }
    let (_, n_bytes) = seq.expect_tag(0x02)?;
    let (_, e_bytes) = seq.expect_tag(0x02)?;
    let (_, d_bytes) = seq.expect_tag(0x02)?;
    let (_, p_bytes) = seq.expect_tag(0x02)?;
    let (_, q_bytes) = seq.expect_tag(0x02)?;
    let (_, dp_bytes) = seq.expect_tag(0x02)?;
    let (_, dq_bytes) = seq.expect_tag(0x02)?;
    let (_, qinv_bytes) = seq.expect_tag(0x02)?;
    if !seq.is_empty() {
        return Err(TlsError::Certificate("trailing fields in RSAPrivateKey"));
    }

    let public = validate_rsa_public(parse_der_uint(n_bytes)?, parse_der_uint(e_bytes)?)?;
    let mut d = parse_der_uint(d_bytes)?;
    let mut p = parse_der_uint(p_bytes)?;
    let mut q = parse_der_uint(q_bytes)?;
    let mut dp = parse_der_uint(dp_bytes)?;
    let mut dq = parse_der_uint(dq_bytes)?;
    let mut qinv = parse_der_uint(qinv_bytes)?;

    if d.is_zero() || !d.lt(&public.modulus) {
        d.wipe();
        p.wipe();
        q.wipe();
        dp.wipe();
        dq.wipe();
        qinv.wipe();
        return Err(TlsError::Certificate("invalid RSA private exponent"));
    }
    if p.is_odd() && q.is_odd() {
        let product = big_mul_fits(&p, &q)?;
        if product != public.modulus {
            d.wipe();
            p.wipe();
            q.wipe();
            dp.wipe();
            dq.wipe();
            qinv.wipe();
            return Err(TlsError::Certificate(
                "RSA CRT factors do not match modulus",
            ));
        }
    }

    Ok(RsaPrivateKey {
        public,
        d,
        p,
        q,
        dp,
        dq,
        qinv,
    })
}

/// Parse an ASN.1 DER PKCS#8 `PrivateKeyInfo` wrapping an RSA private key.
pub(crate) fn parse_rsa_private_key_pkcs8(pkcs8: &[u8]) -> Result<RsaPrivateKey, TlsError> {
    let mut outer = DerReader::new(pkcs8);
    let (_, pki_body) = outer.expect_tag(0x30)?;
    if !outer.is_empty() {
        return Err(TlsError::Certificate("trailing bytes after PKCS#8 RSA key"));
    }
    let mut pki = DerReader::new(pki_body);
    let (_, version) = pki.expect_tag(0x02)?;
    if version != [0x00] && version != [0x01] {
        return Err(TlsError::Certificate("unsupported PKCS#8 version"));
    }
    let (_, alg_body) = pki.expect_tag(0x30)?;
    let (key_oid, key_param) = parse_alg_id_oid(alg_body)?;
    if key_oid != OID_RSA_ENCRYPTION || key_param.is_some() {
        return Err(TlsError::Certificate("expected RSA PKCS#8 private key"));
    }
    let (_, pkcs1_der) = pki.expect_tag(0x04)?;
    while !pki.is_empty() {
        let (tag, _, _) = pki.read_tlv()?;
        if tag != 0xa0 && tag != 0xa1 {
            return Err(TlsError::Certificate("unexpected field in PKCS#8 RSA key"));
        }
    }
    parse_rsa_private_key_pkcs1(pkcs1_der)
}

/// Hash algorithm supported for X.509 RSA-PSS and PKCS#1 v1.5 verification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RsaHash {
    Sha256,
    Sha384,
}

impl RsaHash {
    const fn len(self) -> usize {
        match self {
            Self::Sha256 => SHA256_LEN,
            Self::Sha384 => 48,
        }
    }

    fn digest(self, data: &[u8]) -> Vec<u8> {
        match self {
            Self::Sha256 => sha256(data).to_vec(),
            Self::Sha384 => sha384(data).to_vec(),
        }
    }
}

/// RFC 8017 Appendix B.2.1 `MGF1` over SHA-256 or SHA-384.
fn mgf1(alg: RsaHash, seed: &[u8], out_len: usize) -> Result<Vec<u8>, TlsError> {
    let mut out = Vec::with_capacity(out_len);
    let mut buf = Vec::with_capacity(seed.len() + 4);
    buf.extend_from_slice(seed);
    buf.extend_from_slice(&[0_u8; 4]);
    let mut counter = 0_u32;
    while out.len() < out_len {
        buf[seed.len()..].copy_from_slice(&counter.to_be_bytes());
        let block = alg.digest(&buf);
        let take = (out_len - out.len()).min(block.len());
        out.extend_from_slice(&block[..take]);
        if out.len() < out_len {
            counter = counter
                .checked_add(1)
                .ok_or(TlsError::Crypto("MGF1 counter overflow"))?;
        }
    }
    Ok(out)
}

/// RFC 8017 §9.1.1 `EMSA-PSS-ENCODE` using SHA-256, MGF1-SHA-256, and 32-byte random salt.
fn emsa_pss_encode_sha256(message: &[u8], em_bits: usize) -> Result<Vec<u8>, TlsError> {
    let em_len = em_bits.div_ceil(8);
    let h_len = SHA256_LEN;
    let s_len = SHA256_LEN;
    if em_len < h_len + s_len + 2 {
        return Err(TlsError::Crypto("RSA modulus too small for PSS-SHA256"));
    }
    let m_hash = sha256(message);
    let mut salt = [0_u8; SHA256_LEN];
    fill_random(&mut salt)?;

    let mut m_prime = [0_u8; 8 + SHA256_LEN + SHA256_LEN];
    m_prime[8..8 + SHA256_LEN].copy_from_slice(&m_hash);
    m_prime[8 + SHA256_LEN..].copy_from_slice(&salt);
    let h = sha256(&m_prime);

    let db_len = em_len - h_len - 1;
    let ps_len = db_len - s_len - 1;
    let mut db = vec![0_u8; db_len];
    db[ps_len] = 0x01;
    db[ps_len + 1..].copy_from_slice(&salt);
    wipe_bytes(&mut salt);
    wipe_bytes(&mut m_prime);

    let db_mask = mgf1(RsaHash::Sha256, &h, db_len)?;
    for (dst, mask_byte) in db.iter_mut().zip(&db_mask) {
        *dst ^= *mask_byte;
    }
    let top_zero_bits = 8 * em_len - em_bits;
    if top_zero_bits > 0 {
        let mask = 0xff_u8 << (8 - top_zero_bits);
        db[0] &= !mask;
    }

    let mut em = Vec::with_capacity(em_len.min(MAX_TLS_PREALLOC));
    em.extend_from_slice(&db);
    em.extend_from_slice(&h);
    em.push(0xbc);
    Ok(em)
}

/// RFC 8017 §9.1.2 `EMSA-PSS-VERIFY`.
fn emsa_pss_verify(
    alg: RsaHash,
    s_len: usize,
    message: &[u8],
    em_full: &[u8],
    mod_bits: usize,
) -> Result<(), TlsError> {
    let em_bits = mod_bits - 1;
    let em_len = em_bits.div_ceil(8);
    let em = if em_full.len() == em_len {
        em_full
    } else if em_full.len() == em_len + 1 && em_full[0] == 0x00 {
        &em_full[1..]
    } else {
        return Err(TlsError::Alert(
            ALERT_DECRYPT_ERROR,
            "RSA-PSS encoded message length mismatch",
        ));
    };
    let h_len = alg.len();
    if em_len < h_len + s_len + 2 || em[em_len - 1] != 0xbc {
        return Err(TlsError::Alert(
            ALERT_DECRYPT_ERROR,
            "RSA-PSS trailer or size invalid",
        ));
    }
    let masked_db_len = em_len - h_len - 1;
    let masked_db = &em[..masked_db_len];
    let h = &em[masked_db_len..masked_db_len + h_len];

    let top_zero_bits = 8 * em_len - em_bits;
    if top_zero_bits > 0 {
        let mask = 0xff_u8 << (8 - top_zero_bits);
        if (masked_db[0] & mask) != 0 {
            return Err(TlsError::Alert(
                ALERT_DECRYPT_ERROR,
                "RSA-PSS leading padding bits non-zero",
            ));
        }
    }

    let db_mask = mgf1(alg, h, masked_db_len)?;
    let mut db = Vec::with_capacity(masked_db_len.min(MAX_TLS_PREALLOC));
    for (&m_byte, &mask_byte) in masked_db.iter().zip(&db_mask) {
        db.push(m_byte ^ mask_byte);
    }
    if top_zero_bits > 0 {
        let mask = 0xff_u8 << (8 - top_zero_bits);
        db[0] &= !mask;
    }

    let ps_len = em_len - h_len - s_len - 2;
    if !db[..ps_len].iter().all(|&b| b == 0) || db[ps_len] != 0x01 {
        return Err(TlsError::Alert(
            ALERT_DECRYPT_ERROR,
            "RSA-PSS separator padding invalid",
        ));
    }
    let salt = &db[ps_len + 1..];
    let m_hash = alg.digest(message);

    let mut m_prime = Vec::with_capacity((8 + h_len + s_len).min(MAX_TLS_PREALLOC));
    m_prime.extend_from_slice(&[0_u8; 8]);
    m_prime.extend_from_slice(&m_hash);
    m_prime.extend_from_slice(salt);
    let h_prime = alg.digest(&m_prime);
    if ct_eq(h, &h_prime) {
        Ok(())
    } else {
        Err(TlsError::Alert(
            ALERT_DECRYPT_ERROR,
            "RSA-PSS digest verification failed",
        ))
    }
}

/// Sign `message` with TLS 1.3 `rsa_pss_rsae_sha256` (`0x0804`).
pub(crate) fn rsa_pss_sign_sha256(
    key: &RsaPrivateKey,
    message: &[u8],
) -> Result<Vec<u8>, TlsError> {
    let mut em = emsa_pss_encode_sha256(message, key.public.mod_bits - 1)?;
    if em.len() < key.public.mod_bytes {
        let mut padded = vec![0_u8; key.public.mod_bytes];
        padded[key.public.mod_bytes - em.len()..].copy_from_slice(&em);
        em = padded;
    }
    let sig = key.sign_raw(&em);
    wipe_bytes(&mut em);
    sig
}

/// Verify a TLS 1.3 `rsa_pss_rsae_sha256` (`0x0804`) signature over `message`.
pub(crate) fn rsa_pss_verify_sha256(
    key: &RsaPublicKey,
    message: &[u8],
    sig: &[u8],
) -> Result<(), TlsError> {
    let em = key.verify_raw(sig)?;
    emsa_pss_verify(RsaHash::Sha256, SHA256_LEN, message, &em, key.mod_bits)
}

/// Verify an X.509 `sha256WithRSAEncryption` or `sha384WithRSAEncryption` PKCS#1 v1.5 signature.
pub(crate) fn rsa_pkcs1_verify(
    key: &RsaPublicKey,
    message: &[u8],
    sig: &[u8],
    use_sha384: bool,
) -> Result<(), TlsError> {
    let em = key.verify_raw(sig).map_err(|_| {
        TlsError::Alert(ALERT_BAD_CERTIFICATE, "X.509 RSA PKCS#1 signature invalid")
    })?;
    let (prefix, m_hash) = if use_sha384 {
        (DIGEST_INFO_SHA384.as_slice(), sha384(message).to_vec())
    } else {
        (DIGEST_INFO_SHA256.as_slice(), sha256(message).to_vec())
    };
    let t_len = prefix.len() + m_hash.len();
    if em.len() < t_len + 11 || em[0] != 0x00 || em[1] != 0x01 {
        return Err(TlsError::Alert(
            ALERT_BAD_CERTIFICATE,
            "X.509 RSA PKCS#1 padding invalid",
        ));
    }
    let ps_len = em.len() - t_len - 3;
    if !em[2..2 + ps_len].iter().all(|&b| b == 0xff) || em[2 + ps_len] != 0x00 {
        return Err(TlsError::Alert(
            ALERT_BAD_CERTIFICATE,
            "X.509 RSA PKCS#1 padding bytes invalid",
        ));
    }
    let info_start = 3 + ps_len;
    let hash_start = info_start + prefix.len();
    let ok_prefix = ct_eq(&em[info_start..hash_start], prefix);
    let ok_hash = ct_eq(&em[hash_start..], &m_hash);
    if ok_prefix && ok_hash {
        Ok(())
    } else {
        Err(TlsError::Alert(
            ALERT_BAD_CERTIFICATE,
            "X.509 RSA PKCS#1 digest mismatch",
        ))
    }
}

/// Parse ASN.1 `RSASSA-PSS-params` and verify an X.509 `id-RSASSA-PSS` certificate signature.
pub(crate) fn rsa_pss_verify_x509(
    key: &RsaPublicKey,
    message: &[u8],
    sig: &[u8],
    params_der: Option<&[u8]>,
) -> Result<(), TlsError> {
    let params_body = params_der.ok_or(TlsError::Alert(
        ALERT_BAD_CERTIFICATE,
        "missing RSASSA-PSS parameters in X.509 certificate",
    ))?;
    let mut outer = DerReader::new(params_body);
    let (_, body) = outer.expect_tag(0x30)?;
    if !outer.is_empty() {
        return Err(TlsError::Alert(
            ALERT_BAD_CERTIFICATE,
            "trailing bytes in RSASSA-PSS parameters",
        ));
    }

    let mut hash_alg: Option<RsaHash> = None;
    let mut mgf_hash: Option<RsaHash> = None;
    let mut salt_len: usize = 20;

    let mut r = DerReader::new(body);
    while !r.is_empty() {
        let (tag, _, val) = r.read_tlv()?;
        match tag {
            0xa0 => {
                let mut hr = DerReader::new(val);
                let (_, alg_seq) = hr.expect_tag(0x30)?;
                if !hr.is_empty() {
                    return Err(TlsError::Alert(
                        ALERT_BAD_CERTIFICATE,
                        "malformed RSASSA-PSS hashAlgorithm",
                    ));
                }
                let (oid, _) = parse_alg_id_oid(alg_seq)?;
                hash_alg = match oid {
                    o if o == OID_SHA256 => Some(RsaHash::Sha256),
                    o if o == OID_SHA384 => Some(RsaHash::Sha384),
                    _ => {
                        return Err(TlsError::Alert(
                            ALERT_BAD_CERTIFICATE,
                            "unsupported RSASSA-PSS hash algorithm",
                        ));
                    }
                };
            }
            0xa1 => {
                let mut mr = DerReader::new(val);
                let (_, mgf_seq) = mr.expect_tag(0x30)?;
                if !mr.is_empty() {
                    return Err(TlsError::Alert(
                        ALERT_BAD_CERTIFICATE,
                        "malformed RSASSA-PSS maskGenAlgorithm",
                    ));
                }
                let mut mgf = DerReader::new(mgf_seq);
                let (_, mgf_oid) = mgf.expect_tag(0x06)?;
                if mgf_oid != OID_MGF1 {
                    return Err(TlsError::Alert(
                        ALERT_BAD_CERTIFICATE,
                        "unsupported RSASSA-PSS mask generator",
                    ));
                }
                let (_, inner_alg) = mgf.expect_tag(0x30)?;
                if !mgf.is_empty() {
                    return Err(TlsError::Alert(
                        ALERT_BAD_CERTIFICATE,
                        "trailing bytes in MGF1 algorithm identifier",
                    ));
                }
                let (inner_oid, _) = parse_alg_id_oid(inner_alg)?;
                mgf_hash = match inner_oid {
                    o if o == OID_SHA256 => Some(RsaHash::Sha256),
                    o if o == OID_SHA384 => Some(RsaHash::Sha384),
                    _ => {
                        return Err(TlsError::Alert(
                            ALERT_BAD_CERTIFICATE,
                            "unsupported MGF1 hash algorithm",
                        ));
                    }
                };
            }
            0xa2 => {
                let mut sr = DerReader::new(val);
                let (_, int_bytes) = sr.expect_tag(0x02)?;
                if !sr.is_empty() || int_bytes.is_empty() || (int_bytes[0] & 0x80) != 0 {
                    return Err(TlsError::Alert(
                        ALERT_BAD_CERTIFICATE,
                        "invalid RSASSA-PSS saltLength",
                    ));
                }
                let mut parsed = 0_usize;
                for &byte in int_bytes {
                    parsed = parsed
                        .checked_mul(256)
                        .and_then(|v| v.checked_add(usize::from(byte)))
                        .ok_or(TlsError::Alert(
                            ALERT_BAD_CERTIFICATE,
                            "RSASSA-PSS saltLength overflow",
                        ))?;
                }
                salt_len = parsed;
            }
            0xa3 => {
                let mut tr = DerReader::new(val);
                let (_, int_bytes) = tr.expect_tag(0x02)?;
                if !tr.is_empty() || int_bytes != [1] {
                    return Err(TlsError::Alert(
                        ALERT_BAD_CERTIFICATE,
                        "unsupported RSASSA-PSS trailerField",
                    ));
                }
            }
            _ => {
                return Err(TlsError::Alert(
                    ALERT_BAD_CERTIFICATE,
                    "unexpected field in RSASSA-PSS parameters",
                ));
            }
        }
    }

    let alg = hash_alg.ok_or(TlsError::Alert(
        ALERT_BAD_CERTIFICATE,
        "RSASSA-PSS missing SHA-256/SHA-384 hashAlgorithm",
    ))?;
    if mgf_hash != Some(alg) {
        return Err(TlsError::Alert(
            ALERT_BAD_CERTIFICATE,
            "RSASSA-PSS maskGenAlgorithm does not match hashAlgorithm",
        ));
    }

    let em = key
        .verify_raw(sig)
        .map_err(|_| TlsError::Alert(ALERT_BAD_CERTIFICATE, "X.509 RSA-PSS signature invalid"))?;
    emsa_pss_verify(alg, salt_len, message, &em, key.mod_bits)
        .map_err(|_| TlsError::Alert(ALERT_BAD_CERTIFICATE, "X.509 RSA-PSS signature invalid"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn biguint_montgomery_modular_exponentiation_matches_small_reference() -> Result<(), TlsError> {
        let m = BigUint::from_be_bytes(&[0x00, 0xfb])?; // 251 (odd prime)
        let base = BigUint::from_be_bytes(&[0x13])?; // 19
        let exp = BigUint::from_be_bytes(&[0x11])?; // 17
        let got = mod_exp(&base, &exp, &m, true);
        let mut expected = 1_u64;
        for _ in 0..17 {
            expected = (expected * 19) % 251;
        }
        assert_eq!(got.to_be_bytes(1), [expected as u8]);
        assert_eq!(mod_exp(&base, &exp, &m, false), got);
        assert_eq!(
            sub_mod(
                &BigUint::from_be_bytes(&[3])?,
                &BigUint::from_be_bytes(&[10])?,
                &m
            )
            .to_be_bytes(1),
            [244]
        );
        Ok(())
    }

    #[test]
    fn mgf1_sha256_and_emsa_pss_encode_verify_round_trip() -> Result<(), TlsError> {
        // Test EMSA-PSS encode/verify for a 2048-bit modulus boundary without needing a keypair.
        let msg = b"TLS 1.3, server CertificateVerify\0transcript-hash";
        let em = emsa_pss_encode_sha256(msg, 2047)?;
        assert_eq!(em.len(), 256);
        assert_eq!(em[255], 0xbc);
        assert_eq!(em[0] & 0x80, 0);
        emsa_pss_verify(RsaHash::Sha256, SHA256_LEN, msg, &em, 2048)?;

        let mut tampered_msg = msg.to_vec();
        tampered_msg[0] ^= 0x01;
        assert!(emsa_pss_verify(RsaHash::Sha256, SHA256_LEN, &tampered_msg, &em, 2048).is_err());

        let mut tampered_em = em;
        tampered_em[100] ^= 0x01;
        assert!(emsa_pss_verify(RsaHash::Sha256, SHA256_LEN, msg, &tampered_em, 2048).is_err());
        Ok(())
    }

    #[test]
    fn rsa_public_key_rejects_short_or_even_modulus() {
        let mut short_mod = vec![0x01_u8; 128]; // 1024 bits -> too short
        short_mod[127] |= 1;
        let short_n = BigUint::from_be_bytes(&short_mod);
        let e = BigUint::from_be_bytes(&[0x01, 0x00, 0x01]);
        assert!(short_n.is_ok() && e.is_ok());
        if let (Ok(n), Ok(exp)) = (short_n, e) {
            assert!(validate_rsa_public(n, exp).is_err());
        }

        let mut even_mod = vec![0x80_u8; 256];
        even_mod[255] = 0x02;
        if let (Ok(n), Ok(exp)) = (
            BigUint::from_be_bytes(&even_mod),
            BigUint::from_be_bytes(&[0x01, 0x00, 0x01]),
        ) {
            assert!(validate_rsa_public(n, exp).is_err());
        }
    }
}
