//! RFC 8446 §7.1 TLS 1.3 key schedule and transcript hashing over SHA-256 and SHA-384.

use std::fmt;

use super::TlsError;
use super::crypto::{Sha256Hasher, ct_eq, hkdf_expand, wipe_bytes};
pub(crate) use super::crypto::{hmac_sha256, sha256};
use super::sha384_aes256::{
    SHA384_LEN, Sha384Hasher, hkdf_expand_sha384, hkdf_extract_sha384, hmac_sha384, sha384,
};

/// SHA-256 digest length in bytes.
pub(crate) const HASH_LEN: usize = 32;
/// Maximum digest length across supported TLS 1.3 hash algorithms (SHA-384).
pub(crate) const MAX_HASH_LEN: usize = SHA384_LEN;

/// TLS 1.3 AEAD IV length in bytes (RFC 8446 §5.3).
pub(crate) const IV_LEN: usize = 12;

/// Maximum `HkdfLabel` encoding size: 2-byte length + 1-byte label length + 255-byte label +
/// 1-byte context length + 255-byte context.
const MAX_HKDF_INFO_LEN: usize = 2 + 1 + 255 + 1 + 255;

/// TLS 1.3 label prefix required by RFC 8446 §7.1.
const LABEL_PREFIX: &[u8] = b"tls13 ";

/// Transcript and HKDF hash algorithm bound to a negotiated TLS 1.3 cipher suite.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HashAlg {
    /// SHA-256 (32-byte digests, used by `0x1301` and `0x1303`).
    Sha256,
    /// SHA-384 (48-byte digests, used by `0x1302`).
    Sha384,
}

impl HashAlg {
    /// Digest length in bytes.
    pub(crate) const fn len(self) -> usize {
        match self {
            Self::Sha256 => HASH_LEN,
            Self::Sha384 => SHA384_LEN,
        }
    }

    /// Digest of the empty byte string.
    fn empty_hash(self) -> DigestBuf {
        match self {
            Self::Sha256 => DigestBuf::from_sha256(sha256(&[])),
            Self::Sha384 => DigestBuf::from_sha384(sha384(&[])),
        }
    }
}

/// Fixed-capacity digest buffer carrying either a 32-byte SHA-256 or 48-byte SHA-384 digest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DigestBuf {
    alg: HashAlg,
    buf: [u8; MAX_HASH_LEN],
}

impl DigestBuf {
    /// Wrap a SHA-256 digest.
    pub(crate) fn from_sha256(bytes: [u8; HASH_LEN]) -> Self {
        let mut buf = [0_u8; MAX_HASH_LEN];
        buf[..HASH_LEN].copy_from_slice(&bytes);
        Self {
            alg: HashAlg::Sha256,
            buf,
        }
    }

    /// Wrap a SHA-384 digest.
    pub(crate) const fn from_sha384(bytes: [u8; SHA384_LEN]) -> Self {
        Self {
            alg: HashAlg::Sha384,
            buf: bytes,
        }
    }

    /// Borrow the active digest bytes (`32` for SHA-256, `48` for SHA-384).
    pub(crate) fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.alg.len()]
    }

    /// Hash algorithm that produced this digest.
    #[cfg(test)]
    pub(crate) const fn alg(&self) -> HashAlg {
        self.alg
    }
}

/// TLS 1.3 cipher suite identifiers supported by this implementation (RFC 8446 §B.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CipherSuite {
    /// `TLS_AES_128_GCM_SHA256` (`0x1301`).
    Aes128GcmSha256,
    /// `TLS_AES_256_GCM_SHA384` (`0x1302`).
    Aes256GcmSha384,
    /// `TLS_CHACHA20_POLY1305_SHA256` (`0x1303`).
    Chacha20Poly1305Sha256,
}

impl CipherSuite {
    /// Two-byte wire identifier as encoded in `ClientHello` and `ServerHello`.
    #[must_use]
    pub const fn wire_id(self) -> u16 {
        match self {
            Self::Aes128GcmSha256 => 0x1301,
            Self::Aes256GcmSha384 => 0x1302,
            Self::Chacha20Poly1305Sha256 => 0x1303,
        }
    }

    /// Decode a two-byte wire identifier into a supported cipher suite.
    #[must_use]
    pub const fn from_wire_id(id: u16) -> Option<Self> {
        match id {
            0x1301 => Some(Self::Aes128GcmSha256),
            0x1302 => Some(Self::Aes256GcmSha384),
            0x1303 => Some(Self::Chacha20Poly1305Sha256),
            _ => None, // exhaustive-ok: only TLS_AES_128_GCM_SHA256, TLS_AES_256_GCM_SHA384, and TLS_CHACHA20_POLY1305_SHA256 are supported
        }
    }

    /// Symmetric key length in bytes.
    #[must_use]
    pub const fn key_len(self) -> usize {
        match self {
            Self::Aes128GcmSha256 => 16,
            Self::Aes256GcmSha384 | Self::Chacha20Poly1305Sha256 => 32,
        }
    }

    /// Hash algorithm used by this cipher suite's key schedule and transcript.
    pub(crate) const fn hash_alg(self) -> HashAlg {
        match self {
            Self::Aes128GcmSha256 | Self::Chacha20Poly1305Sha256 => HashAlg::Sha256,
            Self::Aes256GcmSha384 => HashAlg::Sha384,
        }
    }

    /// Server preference order when selecting a suite from `ClientHello`.
    pub(crate) const PREFERRED: [Self; 3] = [
        Self::Aes256GcmSha384,
        Self::Aes128GcmSha256,
        Self::Chacha20Poly1305Sha256,
    ];
}

/// Zeroizing 32-byte or 48-byte key-schedule secret.
pub(crate) struct Secret {
    alg: HashAlg,
    buf: [u8; MAX_HASH_LEN],
}

impl Secret {
    /// Construct from a SHA-256 secret.
    pub(crate) fn from_sha256(bytes: [u8; HASH_LEN]) -> Self {
        let mut buf = [0_u8; MAX_HASH_LEN];
        buf[..HASH_LEN].copy_from_slice(&bytes);
        Self {
            alg: HashAlg::Sha256,
            buf,
        }
    }

    /// Construct from a SHA-384 secret.
    pub(crate) const fn from_sha384(bytes: [u8; SHA384_LEN]) -> Self {
        Self {
            alg: HashAlg::Sha384,
            buf: bytes,
        }
    }

    /// Borrow the active raw secret bytes.
    pub(crate) fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.alg.len()]
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(..)")
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        wipe_bytes(&mut self.buf);
    }
}

/// Derived AEAD key and static IV for one direction of a TLS 1.3 connection.
pub(crate) struct TrafficKeys {
    pub(crate) suite: CipherSuite,
    pub(crate) key: Vec<u8>,
    pub(crate) iv: [u8; IV_LEN],
}

impl fmt::Debug for TrafficKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TrafficKeys")
            .field("suite", &self.suite)
            .field("key", &"[REDACTED]")
            .field("iv", &"[REDACTED]")
            .finish()
    }
}

impl Drop for TrafficKeys {
    fn drop(&mut self) {
        wipe_bytes(&mut self.key);
        wipe_bytes(&mut self.iv);
    }
}

/// Running handshake transcript hash over both SHA-256 and SHA-384 until the suite is fixed
/// (RFC 8446 §4.4.1).
#[derive(Clone)]
pub(crate) struct Transcript {
    sha256: Sha256Hasher,
    sha384: Sha384Hasher,
}

impl Transcript {
    /// Start an empty dual-hash transcript.
    pub(crate) fn new() -> Self {
        Self {
            sha256: Sha256Hasher::new(),
            sha384: Sha384Hasher::new(),
        }
    }

    /// Append one serialized handshake message (type + uint24 length + body).
    pub(crate) fn update(&mut self, handshake_message: &[u8]) {
        self.sha256.update(handshake_message);
        self.sha384.update(handshake_message);
    }

    /// Compute the digest for `alg` over all handshake messages appended so far without
    /// consuming the transcript.
    pub(crate) fn current_hash(&self, alg: HashAlg) -> DigestBuf {
        match alg {
            HashAlg::Sha256 => DigestBuf::from_sha256(self.sha256.current_hash()),
            HashAlg::Sha384 => DigestBuf::from_sha384(self.sha384.current_hash()),
        }
    }
}

/// Handshake-stage secrets produced after ECDHE agreement (RFC 8446 §7.1).
pub(crate) struct HandshakeSecrets {
    pub(crate) client_hs_traffic: Secret,
    pub(crate) server_hs_traffic: Secret,
    master_secret: Secret,
}

impl HandshakeSecrets {
    /// Derive client and server application traffic secrets using the transcript hash
    /// covering `ClientHello..server Finished`.
    pub(crate) fn derive_application_secrets(
        &self,
        ch_to_server_finished_hash: &DigestBuf,
    ) -> Result<ApplicationSecrets, TlsError> {
        let client_ap_traffic = derive_secret(
            &self.master_secret,
            b"c ap traffic",
            ch_to_server_finished_hash,
        )?;
        let server_ap_traffic = derive_secret(
            &self.master_secret,
            b"s ap traffic",
            ch_to_server_finished_hash,
        )?;
        Ok(ApplicationSecrets {
            client_ap_traffic,
            server_ap_traffic,
        })
    }
}

/// Application-stage traffic secrets derived after server `Finished`.
pub(crate) struct ApplicationSecrets {
    pub(crate) client_ap_traffic: Secret,
    pub(crate) server_ap_traffic: Secret,
}

/// Initial TLS 1.3 key schedule state (no PSK).
pub(crate) struct KeySchedule {
    alg: HashAlg,
    derived_early: Secret,
}

impl KeySchedule {
    /// Initialize the early secret (zero PSK) and `derived` intermediate secret for `alg`.
    pub(crate) fn new(alg: HashAlg) -> Result<Self, TlsError> {
        let zeros = [0_u8; MAX_HASH_LEN];
        let zero_slice = &zeros[..alg.len()];
        let early_secret = hkdf_extract(alg, zero_slice, zero_slice);
        let empty_hash = alg.empty_hash();
        let derived_early = derive_secret(&early_secret, b"derived", &empty_hash)?;
        Ok(Self { alg, derived_early })
    }

    /// Advance from the early secret to handshake traffic secrets and the master secret.
    pub(crate) fn derive_handshake_secrets(
        self,
        shared_secret: &[u8],
        ch_sh_hash: &DigestBuf,
    ) -> Result<HandshakeSecrets, TlsError> {
        let zeros = [0_u8; MAX_HASH_LEN];
        let zero_slice = &zeros[..self.alg.len()];
        let handshake_secret = hkdf_extract(self.alg, self.derived_early.as_bytes(), shared_secret);
        let client_hs_traffic = derive_secret(&handshake_secret, b"c hs traffic", ch_sh_hash)?;
        let server_hs_traffic = derive_secret(&handshake_secret, b"s hs traffic", ch_sh_hash)?;
        let empty_hash = self.alg.empty_hash();
        let derived_hs = derive_secret(&handshake_secret, b"derived", &empty_hash)?;
        let master_secret = hkdf_extract(self.alg, derived_hs.as_bytes(), zero_slice);
        Ok(HandshakeSecrets {
            client_hs_traffic,
            server_hs_traffic,
            master_secret,
        })
    }
}

/// RFC 5869 `HKDF-Extract(salt, ikm)` over `alg`.
pub(crate) fn hkdf_extract(alg: HashAlg, salt: &[u8], ikm: &[u8]) -> Secret {
    match alg {
        HashAlg::Sha256 => Secret::from_sha256(super::crypto::hkdf_extract(salt, ikm)),
        HashAlg::Sha384 => Secret::from_sha384(hkdf_extract_sha384(salt, ikm)),
    }
}

/// RFC 8446 §7.1 `HKDF-Expand-Label(Secret, Label, Context, Length)`.
pub(crate) fn hkdf_expand_label(
    secret: &Secret,
    label: &[u8],
    context: &[u8],
    out: &mut [u8],
) -> Result<(), TlsError> {
    let out_len = u16::try_from(out.len())
        .map_err(|_| TlsError::Crypto("HKDF-Expand-Label length exceeds u16"))?;
    let full_label_len = LABEL_PREFIX
        .len()
        .checked_add(label.len())
        .filter(|&len| u8::try_from(len).is_ok())
        .ok_or(TlsError::Crypto("HKDF-Expand-Label label too long"))?;
    let context_len = u8::try_from(context.len())
        .map_err(|_| TlsError::Crypto("HKDF-Expand-Label context too long"))?;

    let info_len = (2 + 1 + full_label_len + 1 + context.len()).min(MAX_HKDF_INFO_LEN);
    let mut info = Vec::with_capacity(info_len.min(MAX_HKDF_INFO_LEN));
    info.extend_from_slice(&out_len.to_be_bytes());
    info.push(full_label_len as u8);
    info.extend_from_slice(LABEL_PREFIX);
    info.extend_from_slice(label);
    info.push(context_len);
    info.extend_from_slice(context);

    let result = match secret.alg {
        HashAlg::Sha256 => {
            let prk: &[u8; HASH_LEN] = secret
                .as_bytes()
                .try_into()
                .map_err(|_| TlsError::Crypto("invalid SHA-256 PRK length"))?;
            hkdf_expand(prk, &info, out)
        }
        HashAlg::Sha384 => {
            let prk: &[u8; SHA384_LEN] = secret
                .as_bytes()
                .try_into()
                .map_err(|_| TlsError::Crypto("invalid SHA-384 PRK length"))?;
            hkdf_expand_sha384(prk, &info, out)
        }
    };
    wipe_bytes(&mut info);
    result
}

/// RFC 8446 §7.1 `Derive-Secret(Secret, Label, Messages)` given `Hash(Messages)`.
pub(crate) fn derive_secret(
    secret: &Secret,
    label: &[u8],
    transcript_hash: &DigestBuf,
) -> Result<Secret, TlsError> {
    if secret.alg != transcript_hash.alg {
        return Err(TlsError::Crypto("transcript hash algorithm mismatch"));
    }
    let mut out = [0_u8; MAX_HASH_LEN];
    let len = secret.alg.len();
    hkdf_expand_label(secret, label, transcript_hash.as_bytes(), &mut out[..len])?;
    Ok(Secret {
        alg: secret.alg,
        buf: out,
    })
}

/// Derive the AEAD key and static IV from a traffic secret (RFC 8446 §7.3).
pub(crate) fn traffic_keys(secret: &Secret, suite: CipherSuite) -> Result<TrafficKeys, TlsError> {
    if secret.alg != suite.hash_alg() {
        return Err(TlsError::Crypto("traffic secret hash algorithm mismatch"));
    }
    let mut key = vec![0_u8; suite.key_len()];
    let mut iv = [0_u8; IV_LEN];
    if let Err(err) = hkdf_expand_label(secret, b"key", &[], &mut key) {
        wipe_bytes(&mut key);
        return Err(err);
    }
    if let Err(err) = hkdf_expand_label(secret, b"iv", &[], &mut iv) {
        wipe_bytes(&mut key);
        wipe_bytes(&mut iv);
        return Err(err);
    }
    Ok(TrafficKeys { suite, key, iv })
}

/// Advance an application traffic secret for `KeyUpdate` (RFC 8446 §7.2).
pub(crate) fn update_traffic_secret(secret: &Secret) -> Result<Secret, TlsError> {
    let mut next = [0_u8; MAX_HASH_LEN];
    let len = secret.alg.len();
    hkdf_expand_label(secret, b"traffic upd", &[], &mut next[..len])?;
    Ok(Secret {
        alg: secret.alg,
        buf: next,
    })
}

/// Compute `Finished.verify_data` (RFC 8446 §4.4.4).
pub(crate) fn finished_verify_data(
    base_key: &Secret,
    transcript_hash: &DigestBuf,
) -> Result<DigestBuf, TlsError> {
    if base_key.alg != transcript_hash.alg {
        return Err(TlsError::Crypto("Finished hash algorithm mismatch"));
    }
    let len = base_key.alg.len();
    let mut finished_key = [0_u8; MAX_HASH_LEN];
    hkdf_expand_label(base_key, b"finished", &[], &mut finished_key[..len])?;
    let mac = match base_key.alg {
        HashAlg::Sha256 => DigestBuf::from_sha256(hmac_sha256(
            &finished_key[..len],
            transcript_hash.as_bytes(),
        )),
        HashAlg::Sha384 => DigestBuf::from_sha384(hmac_sha384(
            &finished_key[..len],
            transcript_hash.as_bytes(),
        )),
    };
    wipe_bytes(&mut finished_key);
    Ok(mac)
}

/// Verify a peer's `Finished.verify_data` in constant time.
pub(crate) fn verify_finished(
    base_key: &Secret,
    transcript_hash: &DigestBuf,
    peer_verify_data: &[u8],
) -> Result<(), TlsError> {
    let mut expected = finished_verify_data(base_key, transcript_hash)?;
    let ok = ct_eq(expected.as_bytes(), peer_verify_data);
    wipe_bytes(&mut expected.buf);
    if ok {
        Ok(())
    } else {
        Err(TlsError::Alert(
            super::record::ALERT_DECRYPT_ERROR,
            "Finished verify_data mismatch",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RFC8448_EARLY_SECRET: [u8; HASH_LEN] = [
        0x33, 0xad, 0x0a, 0x1c, 0x60, 0x7e, 0xc0, 0x3b, 0x09, 0xe6, 0xcd, 0x98, 0x93, 0x68, 0x0c,
        0xe2, 0x10, 0xad, 0xf3, 0x00, 0xaa, 0x1f, 0x26, 0x60, 0xe1, 0xb2, 0x2e, 0x10, 0xf1, 0x70,
        0xf9, 0x2a,
    ];

    const RFC8448_DERIVED_EARLY: [u8; HASH_LEN] = [
        0x6f, 0x26, 0x15, 0xa1, 0x08, 0xc7, 0x02, 0xc5, 0x67, 0x8f, 0x54, 0xfc, 0x9d, 0xba, 0xb6,
        0x97, 0x16, 0xc0, 0x76, 0x18, 0x9c, 0x48, 0x25, 0x0c, 0xeb, 0xea, 0xc3, 0x57, 0x6c, 0x36,
        0x11, 0xba,
    ];

    #[test]
    fn rfc8448_early_and_derived_secrets_match() -> Result<(), TlsError> {
        let zeros = [0_u8; HASH_LEN];
        let early = hkdf_extract(HashAlg::Sha256, &zeros, &zeros);
        assert_eq!(early.as_bytes(), RFC8448_EARLY_SECRET.as_slice());

        let schedule = KeySchedule::new(HashAlg::Sha256)?;
        assert_eq!(
            schedule.derived_early.as_bytes(),
            RFC8448_DERIVED_EARLY.as_slice()
        );
        Ok(())
    }

    #[test]
    fn hkdf_expand_label_matches_manual_rfc5869_encoding() -> Result<(), TlsError> {
        let secret = Secret::from_sha256([0x42_u8; HASH_LEN]);
        let context = [0xab_u8; 32];
        let mut got = [0_u8; 16];
        hkdf_expand_label(&secret, b"key", &context, &mut got)?;

        let mut info = Vec::new();
        info.extend_from_slice(&16_u16.to_be_bytes());
        info.push(9);
        info.extend_from_slice(b"tls13 key");
        info.push(32);
        info.extend_from_slice(&context);
        info.push(1);
        let full = hmac_sha256(secret.as_bytes(), &info);
        assert_eq!(got, full[..16]);
        Ok(())
    }

    #[test]
    fn traffic_keys_and_finished_mac_follow_suite_lengths() -> Result<(), TlsError> {
        let schedule = KeySchedule::new(HashAlg::Sha256)?;
        let shared = [0x11_u8; 32];
        let ch_sh = DigestBuf::from_sha256(sha256(b"ch||sh"));
        let hs = schedule.derive_handshake_secrets(&shared, &ch_sh)?;

        let aes_keys = traffic_keys(&hs.server_hs_traffic, CipherSuite::Aes128GcmSha256)?;
        assert_eq!(aes_keys.key.len(), 16);
        assert_eq!(aes_keys.iv.len(), 12);

        let chacha_keys = traffic_keys(&hs.client_hs_traffic, CipherSuite::Chacha20Poly1305Sha256)?;
        assert_eq!(chacha_keys.key.len(), 32);
        assert_eq!(chacha_keys.iv.len(), 12);

        let mac = finished_verify_data(&hs.server_hs_traffic, &ch_sh)?;
        verify_finished(&hs.server_hs_traffic, &ch_sh, mac.as_bytes())?;

        let mut tampered = mac.clone();
        tampered.buf[0] ^= 0x01;
        assert!(verify_finished(&hs.server_hs_traffic, &ch_sh, tampered.as_bytes()).is_err());
        assert!(verify_finished(&hs.server_hs_traffic, &ch_sh, &mac.as_bytes()[..31]).is_err());

        let ap = hs.derive_application_secrets(&DigestBuf::from_sha256(sha256(b"ch..sfin")))?;
        let updated = update_traffic_secret(&ap.client_ap_traffic)?;
        assert_ne!(updated.as_bytes(), ap.client_ap_traffic.as_bytes());

        // Verify SHA-384 / TLS_AES_256_GCM_SHA384 key schedule dimensions.
        let schedule384 = KeySchedule::new(HashAlg::Sha384)?;
        let ch_sh_384 = DigestBuf::from_sha384(sha384(b"ch||sh"));
        let hs384 = schedule384.derive_handshake_secrets(&shared, &ch_sh_384)?;
        assert_eq!(hs384.server_hs_traffic.as_bytes().len(), SHA384_LEN);
        let aes256_keys = traffic_keys(&hs384.server_hs_traffic, CipherSuite::Aes256GcmSha384)?;
        assert_eq!(aes256_keys.key.len(), 32);
        assert_eq!(aes256_keys.iv.len(), 12);
        let mac384 = finished_verify_data(&hs384.server_hs_traffic, &ch_sh_384)?;
        assert_eq!(mac384.alg(), HashAlg::Sha384);
        assert_eq!(mac384.as_bytes().len(), SHA384_LEN);
        verify_finished(&hs384.server_hs_traffic, &ch_sh_384, mac384.as_bytes())?;
        Ok(())
    }

    #[test]
    fn transcript_hashes_incrementally_without_consuming() {
        let mut transcript = Transcript::new();
        transcript.update(b"client-hello");
        assert_eq!(
            transcript.current_hash(HashAlg::Sha256).as_bytes(),
            sha256(b"client-hello").as_slice()
        );
        assert_eq!(
            transcript.current_hash(HashAlg::Sha384).as_bytes(),
            sha384(b"client-hello").as_slice()
        );
        transcript.update(b"server-hello");
        assert_eq!(
            transcript.current_hash(HashAlg::Sha256).as_bytes(),
            sha256(b"client-helloserver-hello").as_slice()
        );
        assert_eq!(
            transcript.current_hash(HashAlg::Sha384).as_bytes(),
            sha384(b"client-helloserver-hello").as_slice()
        );
    }
}
