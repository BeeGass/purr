//! RFC 8446 §5 TLS 1.3 record framing and AEAD record protection.

use std::fmt;
use std::io::{ErrorKind, Read, Write};

use super::crypto::{
    aes_128_gcm_open, aes_128_gcm_seal, chacha20_poly1305_open, chacha20_poly1305_seal, wipe_bytes,
};
use super::schedule::{CipherSuite, IV_LEN, TrafficKeys};
use super::sha384_aes256::{aes_256_gcm_open, aes_256_gcm_seal};
use super::{MAX_TLS_PREALLOC, TlsError};

/// Five-byte TLS record header length.
pub(crate) const RECORD_HEADER_LEN: usize = 5;

/// Maximum plaintext payload length inside a TLS 1.3 record (RFC 8446 §5.1).
pub(crate) const MAX_PLAINTEXT_LEN: usize = 16_384;

/// Maximum encrypted record payload length including inner type, padding, and AEAD tag
/// (RFC 8446 §5.2).
pub(crate) const MAX_CIPHERTEXT_LEN: usize = MAX_PLAINTEXT_LEN + 256;

/// AEAD authentication tag length for both AES-128-GCM and ChaCha20-Poly1305.
pub(crate) const AEAD_TAG_LEN: usize = 16;

/// Legacy record version field value for TLS 1.3 records (RFC 8446 §5.1).
pub(crate) const LEGACY_RECORD_VERSION: [u8; 2] = [0x03, 0x03];

/// Record content type: `change_cipher_spec` (middlebox compatibility only).
pub(crate) const CONTENT_CHANGE_CIPHER_SPEC: u8 = 20;
/// Record content type: `alert`.
pub(crate) const CONTENT_ALERT: u8 = 21;
/// Record content type: `handshake`.
pub(crate) const CONTENT_HANDSHAKE: u8 = 22;
/// Record content type: `application_data`.
pub(crate) const CONTENT_APPLICATION_DATA: u8 = 23;

/// Alert level: warning (used for `close_notify`).
pub(crate) const ALERT_LEVEL_WARNING: u8 = 1;
/// Alert level: fatal.
pub(crate) const ALERT_LEVEL_FATAL: u8 = 2;

/// Alert description: `close_notify`.
pub(crate) const ALERT_CLOSE_NOTIFY: u8 = 0;
/// Alert description: `unexpected_message`.
pub(crate) const ALERT_UNEXPECTED_MESSAGE: u8 = 10;
/// Alert description: `bad_record_mac`.
pub(crate) const ALERT_BAD_RECORD_MAC: u8 = 20;
/// Alert description: `record_overflow`.
pub(crate) const ALERT_RECORD_OVERFLOW: u8 = 22;
/// Alert description: `handshake_failure`.
pub(crate) const ALERT_HANDSHAKE_FAILURE: u8 = 40;
/// Alert description: `bad_certificate`.
pub(crate) const ALERT_BAD_CERTIFICATE: u8 = 42;
/// Alert description: `unsupported_certificate`.
pub(crate) const ALERT_UNSUPPORTED_CERTIFICATE: u8 = 43;
/// Alert description: `illegal_parameter`.
pub(crate) const ALERT_ILLEGAL_PARAMETER: u8 = 47;
/// Alert description: `unknown_ca`.
pub(crate) const ALERT_UNKNOWN_CA: u8 = 48;
/// Alert description: `decode_error`.
pub(crate) const ALERT_DECODE_ERROR: u8 = 50;
/// Alert description: `decrypt_error`.
pub(crate) const ALERT_DECRYPT_ERROR: u8 = 51;
/// Alert description: `protocol_version`.
pub(crate) const ALERT_PROTOCOL_VERSION: u8 = 70;
/// Alert description: `missing_extension`.
pub(crate) const ALERT_MISSING_EXTENSION: u8 = 109;
/// Alert description: `certificate_required`.
pub(crate) const ALERT_CERTIFICATE_REQUIRED: u8 = 116;
/// Alert description: `no_application_protocol`.
pub(crate) const ALERT_NO_APPLICATION_PROTOCOL: u8 = 120;

/// Per-direction AEAD key, static IV, and monotonic 64-bit sequence counter.
struct TrafficCipher {
    suite: CipherSuite,
    key: Vec<u8>,
    iv: [u8; IV_LEN],
    seq: u64,
}

impl fmt::Debug for TrafficCipher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TrafficCipher")
            .field("suite", &self.suite)
            .field("seq", &self.seq)
            .finish_non_exhaustive()
    }
}

impl Drop for TrafficCipher {
    fn drop(&mut self) {
        wipe_bytes(&mut self.key);
        wipe_bytes(&mut self.iv);
        self.seq = 0;
    }
}

impl TrafficCipher {
    fn new(keys: &TrafficKeys) -> Result<Self, TlsError> {
        if keys.key.len() != keys.suite.key_len() {
            return Err(TlsError::Crypto("invalid AEAD key length"));
        }
        Ok(Self {
            suite: keys.suite,
            key: keys.key.clone(),
            iv: keys.iv,
            seq: 0,
        })
    }

    /// Construct the RFC 8446 §5.3 per-record nonce `iv XOR pad_left_64(seq)`.
    fn next_nonce(&self) -> Result<[u8; IV_LEN], TlsError> {
        if self.seq == u64::MAX {
            return Err(TlsError::SequenceOverflow);
        }
        let mut nonce = self.iv;
        for (dst, byte) in nonce[4..12].iter_mut().zip(self.seq.to_be_bytes()) {
            *dst ^= byte;
        }
        Ok(nonce)
    }

    fn seal(
        &self,
        nonce: &[u8; IV_LEN],
        aad: &[u8],
        plaintext_and_type: &mut [u8],
    ) -> Result<[u8; AEAD_TAG_LEN], TlsError> {
        match self.suite {
            CipherSuite::Aes128GcmSha256 => {
                let key: &[u8; 16] = self
                    .key
                    .as_slice()
                    .try_into()
                    .map_err(|_| TlsError::Crypto("invalid AES-128-GCM key length"))?;
                Ok(aes_128_gcm_seal(key, nonce, aad, plaintext_and_type))
            }
            CipherSuite::Aes256GcmSha384 => {
                let key: &[u8; 32] = self
                    .key
                    .as_slice()
                    .try_into()
                    .map_err(|_| TlsError::Crypto("invalid AES-256-GCM key length"))?;
                Ok(aes_256_gcm_seal(key, nonce, aad, plaintext_and_type))
            }
            CipherSuite::Chacha20Poly1305Sha256 => {
                let key: &[u8; 32] = self
                    .key
                    .as_slice()
                    .try_into()
                    .map_err(|_| TlsError::Crypto("invalid ChaCha20-Poly1305 key length"))?;
                chacha20_poly1305_seal(key, nonce, aad, plaintext_and_type)
            }
        }
    }

    fn open(
        &self,
        nonce: &[u8; IV_LEN],
        aad: &[u8],
        ciphertext: &mut [u8],
        tag: &[u8; AEAD_TAG_LEN],
    ) -> Result<(), TlsError> {
        match self.suite {
            CipherSuite::Aes128GcmSha256 => {
                let key: &[u8; 16] = self
                    .key
                    .as_slice()
                    .try_into()
                    .map_err(|_| TlsError::Crypto("invalid AES-128-GCM key length"))?;
                aes_128_gcm_open(key, nonce, aad, ciphertext, tag)
            }
            CipherSuite::Aes256GcmSha384 => {
                let key: &[u8; 32] = self
                    .key
                    .as_slice()
                    .try_into()
                    .map_err(|_| TlsError::Crypto("invalid AES-256-GCM key length"))?;
                aes_256_gcm_open(key, nonce, aad, ciphertext, tag)
            }
            CipherSuite::Chacha20Poly1305Sha256 => {
                let key: &[u8; 32] = self
                    .key
                    .as_slice()
                    .try_into()
                    .map_err(|_| TlsError::Crypto("invalid ChaCha20-Poly1305 key length"))?;
                chacha20_poly1305_open(key, nonce, aad, ciphertext, tag)
            }
        }
    }
}

/// TLS 1.3 record framing and optional per-direction AEAD encryption.
#[derive(Debug, Default)]
pub(crate) struct RecordLayer {
    read_cipher: Option<TrafficCipher>,
    write_cipher: Option<TrafficCipher>,
}

impl RecordLayer {
    /// Create an unprotected record layer for initial handshake messages.
    pub(crate) const fn new() -> Self {
        Self {
            read_cipher: None,
            write_cipher: None,
        }
    }

    /// Install or replace the decryption traffic keys (resets sequence number to 0).
    pub(crate) fn set_read_keys(&mut self, keys: &TrafficKeys) -> Result<(), TlsError> {
        self.read_cipher = Some(TrafficCipher::new(keys)?);
        Ok(())
    }

    /// Install or replace the encryption traffic keys (resets sequence number to 0).
    pub(crate) fn set_write_keys(&mut self, keys: &TrafficKeys) -> Result<(), TlsError> {
        self.write_cipher = Some(TrafficCipher::new(keys)?);
        Ok(())
    }

    /// Write a middlebox compatibility `ChangeCipherSpec` record (RFC 8446 Appendix D.4).
    pub(crate) fn write_ccs<W: Write>(io: &mut W) -> Result<(), TlsError> {
        let record = [
            CONTENT_CHANGE_CIPHER_SPEC,
            LEGACY_RECORD_VERSION[0],
            LEGACY_RECORD_VERSION[1],
            0x00,
            0x01,
            0x01,
        ];
        io.write_all(&record)?;
        Ok(())
    }

    /// Write a single TLS record carrying up to `MAX_PLAINTEXT_LEN` bytes.
    pub(crate) fn write_record<W: Write>(
        &mut self,
        io: &mut W,
        content_type: u8,
        payload: &[u8],
    ) -> Result<(), TlsError> {
        if payload.len() > MAX_PLAINTEXT_LEN {
            return Err(TlsError::Alert(
                ALERT_RECORD_OVERFLOW,
                "outgoing TLS record exceeds 2^14 bytes",
            ));
        }

        if let Some(cipher) = self.write_cipher.as_mut() {
            let outer_len = payload.len() + 1 + AEAD_TAG_LEN;
            let outer_len_u16 = u16::try_from(outer_len).map_err(|_| {
                TlsError::Alert(ALERT_RECORD_OVERFLOW, "encrypted TLS record too large")
            })?;
            if outer_len > MAX_CIPHERTEXT_LEN {
                return Err(TlsError::Alert(
                    ALERT_RECORD_OVERFLOW,
                    "encrypted TLS record exceeds limit",
                ));
            }
            let len_bytes = outer_len_u16.to_be_bytes();
            let header = [
                CONTENT_APPLICATION_DATA,
                LEGACY_RECORD_VERSION[0],
                LEGACY_RECORD_VERSION[1],
                len_bytes[0],
                len_bytes[1],
            ];
            let nonce = cipher.next_nonce()?;

            let mut inner = Vec::with_capacity(outer_len.min(MAX_CIPHERTEXT_LEN));
            inner.extend_from_slice(payload);
            inner.push(content_type);
            let tag = match cipher.seal(&nonce, &header, &mut inner) {
                Ok(tag) => tag,
                Err(err) => {
                    wipe_bytes(&mut inner);
                    return Err(err);
                }
            };
            inner.extend_from_slice(&tag);
            cipher.seq += 1;

            let mut wire =
                Vec::with_capacity((RECORD_HEADER_LEN + inner.len()).min(MAX_TLS_PREALLOC));
            wire.extend_from_slice(&header);
            wire.extend_from_slice(&inner);
            wipe_bytes(&mut inner);
            let write_result = io.write_all(&wire);
            wipe_bytes(&mut wire);
            write_result?;
            return Ok(());
        }

        let len_u16 = u16::try_from(payload.len()).map_err(|_| {
            TlsError::Alert(ALERT_RECORD_OVERFLOW, "plaintext TLS record too large")
        })?;
        let len_bytes = len_u16.to_be_bytes();
        let header = [
            content_type,
            LEGACY_RECORD_VERSION[0],
            LEGACY_RECORD_VERSION[1],
            len_bytes[0],
            len_bytes[1],
        ];
        let mut wire =
            Vec::with_capacity((RECORD_HEADER_LEN + payload.len()).min(MAX_TLS_PREALLOC));
        wire.extend_from_slice(&header);
        wire.extend_from_slice(payload);
        io.write_all(&wire)?;
        Ok(())
    }

    /// Write an alert record and flush the underlying transport.
    pub(crate) fn send_alert<W: Write>(
        &mut self,
        io: &mut W,
        level: u8,
        description: u8,
    ) -> Result<(), TlsError> {
        self.write_record(io, CONTENT_ALERT, &[level, description])?;
        io.flush()?;
        Ok(())
    }

    /// Read and (when keys are installed) authenticate and decrypt one TLS record.
    pub(crate) fn read_record<R: Read>(
        &mut self,
        io: &mut R,
        allow_ccs: bool,
        allow_legacy_client_hello: bool,
    ) -> Result<(u8, Vec<u8>), TlsError> {
        let mut header = [0_u8; RECORD_HEADER_LEN];
        match io.read_exact(&mut header) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::UnexpectedEof => {
                return Err(TlsError::UnexpectedEof);
            }
            Err(err) => return Err(TlsError::Io(err)),
        }

        let content_type = header[0];
        let legacy_version = [header[1], header[2]];
        let length = usize::from(u16::from_be_bytes([header[3], header[4]]));

        if let Some(cipher) = self.read_cipher.as_mut() {
            if allow_ccs && content_type == CONTENT_CHANGE_CIPHER_SPEC {
                if legacy_version != LEGACY_RECORD_VERSION || length != 1 {
                    return Err(TlsError::Alert(
                        ALERT_UNEXPECTED_MESSAGE,
                        "malformed middlebox ChangeCipherSpec",
                    ));
                }
                let mut byte = [0_u8; 1];
                io.read_exact(&mut byte)?;
                if byte[0] != 0x01 {
                    return Err(TlsError::Alert(
                        ALERT_UNEXPECTED_MESSAGE,
                        "unexpected ChangeCipherSpec payload",
                    ));
                }
                return Ok((CONTENT_CHANGE_CIPHER_SPEC, vec![1]));
            }
            if allow_ccs && content_type == CONTENT_ALERT && length == 2 {
                let mut alert = vec![0_u8; 2];
                io.read_exact(&mut alert)?;
                return Ok((CONTENT_ALERT, alert));
            }
            if content_type != CONTENT_APPLICATION_DATA {
                return Err(TlsError::Alert(
                    ALERT_UNEXPECTED_MESSAGE,
                    "expected application_data wrapper record",
                ));
            }
            if length > MAX_CIPHERTEXT_LEN {
                return Err(TlsError::Alert(
                    ALERT_RECORD_OVERFLOW,
                    "encrypted TLS record exceeds limit",
                ));
            }
            if length < AEAD_TAG_LEN + 1 {
                return Err(TlsError::Alert(
                    ALERT_DECODE_ERROR,
                    "encrypted TLS record shorter than tag and content type",
                ));
            }

            let mut buf = vec![0_u8; length];
            io.read_exact(&mut buf)?;
            let nonce = cipher.next_nonce()?;
            let ct_len = length - AEAD_TAG_LEN;
            let mut tag = [0_u8; AEAD_TAG_LEN];
            tag.copy_from_slice(&buf[ct_len..]);
            if cipher
                .open(&nonce, &header, &mut buf[..ct_len], &tag)
                .is_err()
            {
                wipe_bytes(&mut buf);
                return Err(TlsError::Alert(
                    ALERT_BAD_RECORD_MAC,
                    "record authentication failed",
                ));
            }
            cipher.seq += 1;

            let plaintext = &buf[..ct_len];
            let Some(type_pos) = plaintext.iter().rposition(|&b| b != 0) else {
                wipe_bytes(&mut buf);
                return Err(TlsError::Alert(
                    ALERT_UNEXPECTED_MESSAGE,
                    "decrypted record missing inner content type",
                ));
            };
            let inner_type = plaintext[type_pos];
            if type_pos > MAX_PLAINTEXT_LEN {
                wipe_bytes(&mut buf);
                return Err(TlsError::Alert(
                    ALERT_RECORD_OVERFLOW,
                    "decrypted TLS record exceeds 2^14 bytes",
                ));
            }
            if inner_type == CONTENT_CHANGE_CIPHER_SPEC {
                wipe_bytes(&mut buf);
                return Err(TlsError::Alert(
                    ALERT_UNEXPECTED_MESSAGE,
                    "encrypted ChangeCipherSpec is forbidden",
                ));
            }
            wipe_bytes(&mut buf[type_pos..]);
            buf.truncate(type_pos);
            return Ok((inner_type, buf));
        }

        let valid_version = if allow_legacy_client_hello {
            legacy_version[0] == 0x03 && (1..=3).contains(&legacy_version[1])
        } else {
            legacy_version == LEGACY_RECORD_VERSION
        };
        if !valid_version {
            return Err(TlsError::Alert(
                ALERT_PROTOCOL_VERSION,
                "unsupported legacy TLS record version",
            ));
        }
        if length == 0 {
            return Err(TlsError::Alert(
                ALERT_UNEXPECTED_MESSAGE,
                "empty plaintext TLS record",
            ));
        }
        if length > MAX_PLAINTEXT_LEN {
            return Err(TlsError::Alert(
                ALERT_RECORD_OVERFLOW,
                "plaintext TLS record exceeds 2^14 bytes",
            ));
        }
        let mut buf = vec![0_u8; length];
        io.read_exact(&mut buf)?;
        Ok((content_type, buf))
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;
    use crate::tls13::schedule::{DigestBuf, HashAlg, KeySchedule, sha256, traffic_keys};

    #[test]
    fn aead_round_trip_and_tamper_rejection() -> Result<(), TlsError> {
        for suite in CipherSuite::PREFERRED {
            let alg = suite.hash_alg();
            let schedule = KeySchedule::new(alg)?;
            let hs_hash = match alg {
                HashAlg::Sha256 => DigestBuf::from_sha256(sha256(b"hs")),
                HashAlg::Sha384 => {
                    DigestBuf::from_sha384(crate::tls13::sha384_aes256::sha384(b"hs"))
                }
            };
            let hs = schedule.derive_handshake_secrets(&[0x55_u8; 32], &hs_hash)?;
            let keys = traffic_keys(&hs.server_hs_traffic, suite)?;

            let mut writer = RecordLayer::new();
            writer.set_write_keys(&keys)?;
            let mut wire = Vec::new();
            writer.write_record(&mut wire, CONTENT_APPLICATION_DATA, b"hello tls 1.3")?;

            let mut reader = RecordLayer::new();
            reader.set_read_keys(&keys)?;
            let (ty, plain) = reader.read_record(&mut Cursor::new(&wire), false, false)?;
            assert_eq!(ty, CONTENT_APPLICATION_DATA);
            assert_eq!(plain, b"hello tls 1.3");

            // Tampering with AAD header byte fails authentication.
            let mut bad_header = wire.clone();
            bad_header[2] ^= 0x01;
            let mut reader2 = RecordLayer::new();
            reader2.set_read_keys(&keys)?;
            let err = reader2.read_record(&mut Cursor::new(&bad_header), false, false);
            assert!(matches!(err, Err(TlsError::Alert(ALERT_BAD_RECORD_MAC, _))));

            // Tampering with ciphertext fails authentication.
            let mut bad_body = wire.clone();
            bad_body[RECORD_HEADER_LEN] ^= 0x80;
            let mut reader3 = RecordLayer::new();
            reader3.set_read_keys(&keys)?;
            let err = reader3.read_record(&mut Cursor::new(&bad_body), false, false);
            assert!(matches!(err, Err(TlsError::Alert(ALERT_BAD_RECORD_MAC, _))));
        }
        Ok(())
    }

    #[test]
    fn max_plaintext_boundary_and_sequence_exhaustion() -> Result<(), TlsError> {
        let schedule = KeySchedule::new(HashAlg::Sha256)?;
        let hs = schedule
            .derive_handshake_secrets(&[0x33_u8; 32], &DigestBuf::from_sha256(sha256(b"bound")))?;
        let keys = traffic_keys(&hs.client_hs_traffic, CipherSuite::Aes128GcmSha256)?;

        let mut writer = RecordLayer::new();
        writer.set_write_keys(&keys)?;
        let exact = vec![0x61_u8; MAX_PLAINTEXT_LEN];
        let mut wire = Vec::new();
        writer.write_record(&mut wire, CONTENT_APPLICATION_DATA, &exact)?;

        let mut reader = RecordLayer::new();
        reader.set_read_keys(&keys)?;
        let (ty, plain) = reader.read_record(&mut Cursor::new(&wire), false, false)?;
        assert_eq!(ty, CONTENT_APPLICATION_DATA);
        assert_eq!(plain.len(), MAX_PLAINTEXT_LEN);

        let too_big = vec![0_u8; MAX_PLAINTEXT_LEN + 1];
        assert!(matches!(
            writer.write_record(&mut wire, CONTENT_APPLICATION_DATA, &too_big),
            Err(TlsError::Alert(ALERT_RECORD_OVERFLOW, _))
        ));

        if let Some(cipher) = writer.write_cipher.as_mut() {
            cipher.seq = u64::MAX;
        }
        assert!(matches!(
            writer.write_record(&mut wire, CONTENT_APPLICATION_DATA, b"x"),
            Err(TlsError::SequenceOverflow)
        ));
        Ok(())
    }

    #[test]
    fn middlebox_ccs_only_accepted_when_allowed() -> Result<(), TlsError> {
        let schedule = KeySchedule::new(HashAlg::Sha256)?;
        let hs = schedule
            .derive_handshake_secrets(&[0x22_u8; 32], &DigestBuf::from_sha256(sha256(b"ccs")))?;
        let keys = traffic_keys(&hs.client_hs_traffic, CipherSuite::Chacha20Poly1305Sha256)?;
        let mut wire = Vec::new();
        let mut reader = RecordLayer::new();
        RecordLayer::write_ccs(&mut wire)?;
        reader.set_read_keys(&keys)?;

        let (ty, payload) = reader.read_record(&mut Cursor::new(&wire), true, false)?;
        assert_eq!(ty, CONTENT_CHANGE_CIPHER_SPEC);
        assert_eq!(payload, [1]);

        assert!(matches!(
            reader.read_record(&mut Cursor::new(&wire), false, false),
            Err(TlsError::Alert(ALERT_UNEXPECTED_MESSAGE, _))
        ));
        Ok(())
    }
}
