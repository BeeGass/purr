//! Pure-safe-Rust RFC 8446 TLS 1.3 transport with self-contained cryptography.
//!
//! Supports `TLS_AES_128_GCM_SHA256` (`0x1301`) and `TLS_CHACHA20_POLY1305_SHA256` (`0x1303`),
//! ephemeral `x25519` and `secp256r1` ECDHE key exchange, `ecdsa_secp256r1_sha256` and `ed25519`
//! server certificates, middlebox compatibility `ChangeCipherSpec` records, ALPN `http/1.1`
//! negotiation, and post-handshake `KeyUpdate` and `close_notify` handling.

mod crypto;
mod handshake;
mod record;
mod schedule;

use std::fmt;
use std::fs::File;
use std::io::{self, ErrorKind, Read, Write};
use std::net::IpAddr;
use std::path::Path;
use std::sync::Arc;

use crypto::wipe_bytes;

use handshake::{
    HS_KEY_UPDATE, HS_NEW_SESSION_TICKET, HandshakeOutcome, HandshakeReader,
    SIG_ECDSA_SECP256R1_SHA256, SIG_ED25519,
};
use record::{
    ALERT_BAD_CERTIFICATE, ALERT_CLOSE_NOTIFY, ALERT_DECODE_ERROR, ALERT_LEVEL_FATAL,
    ALERT_LEVEL_WARNING, ALERT_UNEXPECTED_MESSAGE, CONTENT_ALERT, CONTENT_APPLICATION_DATA,
    CONTENT_HANDSHAKE, MAX_PLAINTEXT_LEN, RecordLayer,
};
pub use schedule::CipherSuite;
use schedule::{Secret, traffic_keys, update_traffic_secret};

/// Maximum certificate PEM file size accepted by [`Tls13ServerConfig::from_pem_files`].
const MAX_CERT_PEM_BYTES: usize = 1 << 20;
/// Maximum private key PEM file size accepted by [`Tls13ServerConfig::from_pem_files`].
const MAX_KEY_PEM_BYTES: usize = 64 << 10;
/// Maximum number of PEM blocks decoded from a single file.
const MAX_PEM_BLOCKS: usize = 16;
/// Maximum intermediate chain depth checked by the TLS 1.3 client verifier.
const MAX_CHAIN_DEPTH: usize = 8;
/// Upper bound applied to dynamic TLS buffer preallocations.
pub(crate) const MAX_TLS_PREALLOC: usize = 1 << 20;

/// Standard base64 alphabet used by PEM encodings (RFC 7468).
const B64_ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// ASN.1 DER OID payload for `ecdsa-with-SHA256` (`1.2.840.10045.4.3.2`).
const OID_ECDSA_WITH_SHA256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02];
/// ASN.1 DER OID payload for `id-ecPublicKey` (`1.2.840.10045.2.1`).
const OID_ID_EC_PUBLIC_KEY: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
/// ASN.1 DER OID payload for `prime256v1` / `secp256r1` (`1.2.840.10045.3.1.7`).
const OID_PRIME256V1: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];
/// ASN.1 DER OID payload for `id-Ed25519` (`1.3.101.112`).
const OID_ED25519: &[u8] = &[0x2b, 0x65, 0x70];
/// ASN.1 DER OID payload for `commonName` (`2.5.4.3`).
const OID_COMMON_NAME: &[u8] = &[0x55, 0x04, 0x03];
/// ASN.1 DER OID payload for `keyUsage` (`2.5.29.15`).
const OID_KEY_USAGE: &[u8] = &[0x55, 0x1d, 0x0f];
/// ASN.1 DER OID payload for `subjectAltName` (`2.5.29.17`).
const OID_SUBJECT_ALT_NAME: &[u8] = &[0x55, 0x1d, 0x11];
/// ASN.1 DER OID payload for `basicConstraints` (`2.5.29.19`).
const OID_BASIC_CONSTRAINTS: &[u8] = &[0x55, 0x1d, 0x13];
/// ASN.1 DER OID payload for `extKeyUsage` (`2.5.29.37`).
const OID_EXT_KEY_USAGE: &[u8] = &[0x55, 0x1d, 0x25];
/// ASN.1 DER OID payload for `id-kp-serverAuth` (`1.3.6.1.5.5.7.3.1`).
const OID_SERVER_AUTH: &[u8] = &[0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01];

/// Errors returned by TLS 1.3 configuration loading, handshakes, and record I/O.
#[derive(Debug)]
#[non_exhaustive]
pub enum TlsError {
    /// Underlying transport I/O failed.
    Io(io::Error),
    /// Transport closed before a complete TLS record or `close_notify` alert arrived.
    UnexpectedEof,
    /// Per-direction 64-bit record sequence counter reached exhaustion.
    SequenceOverflow,
    /// Local endpoint rejected the connection with a TLS alert description code.
    Alert(u8, &'static str),
    /// Peer sent a TLS alert record.
    PeerAlert {
        /// Alert level (`1` = warning, `2` = fatal).
        level: u8,
        /// RFC 8446 alert description code.
        description: u8,
    },
    /// Cryptographic primitive or key-schedule error.
    Crypto(&'static str),
    /// X.509 certificate or private key validation error.
    Certificate(&'static str),
    /// PEM framing or base64 decoding error.
    Pem(&'static str),
}

impl From<io::Error> for TlsError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl fmt::Display for TlsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "TLS I/O error: {err}"),
            Self::UnexpectedEof => f.write_str("TLS connection closed unexpectedly"),
            Self::SequenceOverflow => f.write_str("TLS record sequence number exhausted"),
            Self::Alert(code, msg) => write!(f, "TLS alert ({code}): {msg}"),
            Self::PeerAlert { level, description } => {
                write!(
                    f,
                    "TLS peer alert (level {level}, description {description})"
                )
            }
            Self::Crypto(msg) => write!(f, "TLS crypto error: {msg}"),
            Self::Certificate(msg) => write!(f, "TLS certificate error: {msg}"),
            Self::Pem(msg) => write!(f, "TLS PEM error: {msg}"),
        }
    }
}

impl std::error::Error for TlsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::UnexpectedEof
            | Self::SequenceOverflow
            | Self::Alert(..)
            | Self::PeerAlert { .. }
            | Self::Crypto(_)
            | Self::Certificate(_)
            | Self::Pem(_) => None,
        }
    }
}

/// Supported server signing keys loaded from PKCS#8 DER.
pub(crate) enum ServerSigningKey {
    EcdsaP256([u8; 32]),
    Ed25519([u8; 32]),
}

impl Drop for ServerSigningKey {
    fn drop(&mut self) {
        match self {
            Self::EcdsaP256(private_scalar) => wipe_bytes(private_scalar),
            Self::Ed25519(seed) => wipe_bytes(seed),
        }
    }
}

impl fmt::Debug for ServerSigningKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EcdsaP256(_) => f.write_str("ServerSigningKey::EcdsaP256([REDACTED])"),
            Self::Ed25519(_) => f.write_str("ServerSigningKey::Ed25519([REDACTED])"),
        }
    }
}

impl ServerSigningKey {
    pub(crate) const fn scheme(&self) -> u16 {
        match self {
            Self::EcdsaP256(_) => SIG_ECDSA_SECP256R1_SHA256,
            Self::Ed25519(_) => SIG_ED25519,
        }
    }
}

fn ensure_bounded_non_empty<T>(items: &[T], max: usize, msg: &'static str) -> Result<(), TlsError> {
    if items.is_empty() || items.len() > max {
        Err(TlsError::Certificate(msg))
    } else {
        Ok(())
    }
}

/// Server configuration for pure-Rust RFC 8446 TLS 1.3 connections.
#[derive(Clone)]
#[non_exhaustive]
pub struct Tls13ServerConfig {
    pub(crate) cert_chain_der: Vec<Vec<u8>>,
    pub(crate) signing_key: Arc<ServerSigningKey>,
}

impl fmt::Debug for Tls13ServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Tls13ServerConfig")
            .field("cert_chain_len", &self.cert_chain_der.len())
            .field("signing_key", &"[REDACTED]")
            .finish_non_exhaustive()
    }
}

impl Tls13ServerConfig {
    /// Load a PEM certificate chain and PKCS#8 private key from disk.
    ///
    /// # Errors
    /// Returns [`TlsError`] if either file cannot be read, exceeds size limits, contains invalid
    /// PEM/DER, holds an unsupported key algorithm, or does not match the leaf certificate.
    pub fn from_pem_files(cert_path: &Path, key_path: &Path) -> Result<Self, TlsError> {
        let cert_pem = read_bounded(cert_path, MAX_CERT_PEM_BYTES)?;
        let mut key_pem = read_bounded(key_path, MAX_KEY_PEM_BYTES)?;
        let result = Self::from_pem(&cert_pem, &key_pem);
        wipe_bytes(&mut key_pem);
        result
    }

    /// Parse a PEM certificate chain and PKCS#8 private key from in-memory bytes.
    ///
    /// # Errors
    /// Returns [`TlsError`] if PEM framing is invalid, the key algorithm is unsupported, or the
    /// private key does not match the leaf certificate public key.
    pub fn from_pem(cert_pem: &[u8], key_pem: &[u8]) -> Result<Self, TlsError> {
        let certs = pem_decode_blocks(cert_pem, "CERTIFICATE")?;
        let mut keys = pem_decode_blocks(key_pem, "PRIVATE KEY")?;
        if keys.len() != 1 {
            for key in &mut keys {
                wipe_bytes(key);
            }
            return Err(TlsError::Pem(
                "expected exactly one PKCS#8 PRIVATE KEY block",
            ));
        }
        let result = Self::from_der(certs, &keys[0]);
        for key in &mut keys {
            wipe_bytes(key);
        }
        result
    }

    /// Construct a server config from DER-encoded certificates and a PKCS#8 private key.
    ///
    /// # Errors
    /// Returns [`TlsError`] if the chain is empty or too long, the certificate DER is malformed,
    /// the key is not ECDSA-P256 or Ed25519 PKCS#8, or the key does not match the leaf certificate.
    pub fn from_der(
        cert_chain_der: Vec<Vec<u8>>,
        private_key_pkcs8: &[u8],
    ) -> Result<Self, TlsError> {
        ensure_bounded_non_empty(
            &cert_chain_der,
            MAX_PEM_BLOCKS,
            "invalid certificate chain length",
        )?;
        let leaf = parse_x509_cert(&cert_chain_der[0])?;
        let signing_key = match &leaf.public_key {
            LeafPublicKey::EcdsaP256(leaf_pub) => {
                let mut private_scalar = parse_p256_pkcs8(private_key_pkcs8)?;
                let pub_res = crypto::p256_public_key(&private_scalar);
                let Ok(public_key) = pub_res else {
                    wipe_bytes(&mut private_scalar);
                    return Err(TlsError::Certificate(
                        "invalid ECDSA-P256 PKCS#8 private key",
                    ));
                };
                if !crypto::ct_eq(&public_key, leaf_pub.as_slice()) {
                    wipe_bytes(&mut private_scalar);
                    return Err(TlsError::Certificate(
                        "ECDSA-P256 private key does not match leaf certificate",
                    ));
                }
                let key = ServerSigningKey::EcdsaP256(private_scalar);
                wipe_bytes(&mut private_scalar);
                key
            }
            LeafPublicKey::Ed25519(leaf_pub) => {
                let mut seed = parse_ed25519_pkcs8(private_key_pkcs8)?;
                let public_key = crypto::ed25519_public_key(&seed);
                if !crypto::ct_eq(&public_key, leaf_pub.as_slice()) {
                    wipe_bytes(&mut seed);
                    return Err(TlsError::Certificate(
                        "Ed25519 private key does not match leaf certificate",
                    ));
                }
                let key = ServerSigningKey::Ed25519(seed);
                wipe_bytes(&mut seed);
                key
            }
        };
        Ok(Self {
            cert_chain_der,
            signing_key: Arc::new(signing_key),
        })
    }

    /// Generate a fresh self-signed ECDSA-P256 X.509v3 certificate covering `sans` (DNS names
    /// and/or IP addresses) and return `(config, cert_pem, key_pem)`.
    ///
    /// # Errors
    /// Returns [`TlsError`] if CSPRNG generation, key creation, signing, or SAN validation fails.
    pub fn generate_self_signed(sans: &[&str]) -> Result<(Self, String, String), TlsError> {
        let mut priv_scalar = crypto::p256_generate_private_key()?;
        let pub_bytes = match crypto::p256_public_key(&priv_scalar) {
            Ok(bytes) => bytes,
            Err(err) => {
                wipe_bytes(&mut priv_scalar);
                return Err(err);
            }
        };

        let cn = sans.first().copied().unwrap_or("purr");
        let mut serial = [0_u8; 16];
        if let Err(err) = crypto::fill_random(&mut serial) {
            wipe_bytes(&mut priv_scalar);
            return Err(err);
        }
        serial[0] = (serial[0] & 0x7f) | 0x01;

        let tbs_der = match build_self_signed_tbs(&serial, cn, &pub_bytes, sans) {
            Ok(der) => der,
            Err(err) => {
                wipe_bytes(&mut priv_scalar);
                return Err(err);
            }
        };
        let tbs_digest = crypto::sha256(&tbs_der);
        let signature = match crypto::p256_ecdsa_sign_der(&priv_scalar, &tbs_digest) {
            Ok(sig) => sig,
            Err(err) => {
                wipe_bytes(&mut priv_scalar);
                return Err(err);
            }
        };

        let mut cert_inner =
            Vec::with_capacity((tbs_der.len() + 32 + signature.len()).min(MAX_TLS_PREALLOC));
        cert_inner.extend_from_slice(&tbs_der);
        write_ecdsa_sha256_alg_id(&mut cert_inner);
        der_bit_string(&mut cert_inner, 0, &signature);

        let mut cert_der = Vec::with_capacity((cert_inner.len() + 8).min(MAX_TLS_PREALLOC));
        der_tlv(&mut cert_der, 0x30, &cert_inner);

        let mut pkcs8_der = encode_p256_pkcs8(&priv_scalar, &pub_bytes);
        let cert_pem = pem_encode("CERTIFICATE", &cert_der);
        let key_pem = pem_encode("PRIVATE KEY", &pkcs8_der);
        wipe_bytes(&mut pkcs8_der);

        let signing_key = ServerSigningKey::EcdsaP256(priv_scalar);
        wipe_bytes(&mut priv_scalar);
        let config = Self {
            cert_chain_der: vec![cert_der],
            signing_key: Arc::new(signing_key),
        };
        Ok((config, cert_pem, key_pem))
    }
}

/// Client configuration for pure-Rust RFC 8446 TLS 1.3 connections.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Tls13ClientConfig {
    pub(crate) trust_anchors_der: Vec<Vec<u8>>,
    pub(crate) server_name: Option<String>,
}

impl Tls13ClientConfig {
    /// Trust PEM-encoded certificate(s) (such as a root CA or pinned self-signed cert).
    ///
    /// # Errors
    /// Returns [`TlsError`] if the PEM contains no valid `CERTIFICATE` blocks.
    pub fn from_ca_pem(ca_pem: &[u8]) -> Result<Self, TlsError> {
        let certs = pem_decode_blocks(ca_pem, "CERTIFICATE")?;
        Self::from_ca_der(certs)
    }

    /// Trust PEM-encoded certificate(s) loaded from `path`.
    ///
    /// # Errors
    /// Returns [`TlsError`] if the file cannot be read, exceeds size bounds, or contains invalid
    /// PEM certificate blocks.
    pub fn from_ca_pem_file(path: &Path) -> Result<Self, TlsError> {
        let bytes = read_bounded(path, MAX_CERT_PEM_BYTES)?;
        Self::from_ca_pem(&bytes)
    }

    /// Trust DER-encoded certificate(s).
    ///
    /// # Errors
    /// Returns [`TlsError`] if `certs_der` is empty or contains malformed DER certificates.
    pub fn from_ca_der(certs_der: Vec<Vec<u8>>) -> Result<Self, TlsError> {
        ensure_bounded_non_empty(
            &certs_der,
            MAX_PEM_BLOCKS,
            "invalid trust anchor list length",
        )?;
        for cert in &certs_der {
            parse_x509_cert(cert)?;
        }
        Ok(Self {
            trust_anchors_der: certs_der,
            server_name: None,
        })
    }

    /// Require the server certificate SAN to match `server_name`, and send `server_name` in SNI
    /// when it is a DNS hostname rather than a literal IP address.
    #[must_use]
    pub fn with_server_name(mut self, server_name: impl Into<String>) -> Self {
        self.server_name = Some(server_name.into());
        self
    }
}

/// An established RFC 8446 TLS 1.3 stream implementing [`Read`] and [`Write`].
pub struct Tls13Stream<S> {
    io: S,
    records: RecordLayer,
    post_hs: HandshakeReader,
    read_secret: Secret,
    write_secret: Secret,
    suite: CipherSuite,
    alpn: Option<Vec<u8>>,
    server_name: Option<String>,
    pending_read: Vec<u8>,
    pending_pos: usize,
    is_client: bool,
    eof: bool,
}

/// Type alias highlighting client-side usage of [`Tls13Stream`].
pub type Tls13ClientStream<S> = Tls13Stream<S>;

impl<S> fmt::Debug for Tls13Stream<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Tls13Stream")
            .field("suite", &self.suite)
            .field("alpn", &self.alpn)
            .field("server_name", &self.server_name)
            .field("is_client", &self.is_client)
            .field("eof", &self.eof)
            .finish_non_exhaustive()
    }
}

impl<S> Drop for Tls13Stream<S> {
    fn drop(&mut self) {
        wipe_bytes(&mut self.pending_read);
    }
}

impl<S: Read + Write> Tls13Stream<S> {
    fn from_outcome(
        io: S,
        records: RecordLayer,
        outcome: HandshakeOutcome,
        is_client: bool,
    ) -> Self {
        Self {
            io,
            records,
            post_hs: HandshakeReader::new(),
            read_secret: outcome.read_secret,
            write_secret: outcome.write_secret,
            suite: outcome.suite,
            alpn: outcome.alpn,
            server_name: outcome.server_name,
            pending_read: Vec::new(),
            pending_pos: 0,
            is_client,
            eof: false,
        }
    }

    /// Perform a server-side RFC 8446 TLS 1.3 handshake over `io`.
    ///
    /// # Errors
    /// Returns [`TlsError`] if the client sends an invalid handshake, offers only TLS 1.2 or
    /// earlier, lacks a supported cipher suite/group/signature scheme/ALPN, or fails `Finished`.
    pub fn accept(mut io: S, config: &Tls13ServerConfig) -> Result<Self, TlsError> {
        let mut records = RecordLayer::new();
        match handshake::server_handshake(&mut io, &mut records, config) {
            Ok(outcome) => Ok(Self::from_outcome(io, records, outcome, false)),
            Err(err) => {
                if let TlsError::Alert(desc, _) = &err
                    && records
                        .send_alert(&mut io, ALERT_LEVEL_FATAL, *desc)
                        .is_err()
                {
                    return Err(err);
                }
                Err(err)
            }
        }
    }

    /// Perform a client-side RFC 8446 TLS 1.3 handshake over `io`.
    ///
    /// # Errors
    /// Returns [`TlsError`] if the server refuses TLS 1.3, fails certificate chain or SAN
    /// validation, sends an invalid `CertificateVerify` signature, or fails `Finished`.
    pub fn connect(mut io: S, config: &Tls13ClientConfig) -> Result<Self, TlsError> {
        let mut records = RecordLayer::new();
        match handshake::client_handshake(&mut io, &mut records, config) {
            Ok(outcome) => Ok(Self::from_outcome(io, records, outcome, true)),
            Err(err) => {
                if let TlsError::Alert(desc, _) = &err
                    && records
                        .send_alert(&mut io, ALERT_LEVEL_FATAL, *desc)
                        .is_err()
                {
                    return Err(err);
                }
                Err(err)
            }
        }
    }

    /// Negotiated TLS 1.3 cipher suite.
    #[must_use]
    pub const fn cipher_suite(&self) -> CipherSuite {
        self.suite
    }

    /// Negotiated ALPN protocol bytes, if any.
    #[must_use]
    pub fn alpn(&self) -> Option<&[u8]> {
        self.alpn.as_deref()
    }

    /// Server name from SNI (on the server) or configured host (on the client), if any.
    #[must_use]
    pub fn server_name(&self) -> Option<&str> {
        self.server_name.as_deref()
    }

    /// Borrow the underlying transport stream.
    #[must_use]
    pub const fn get_ref(&self) -> &S {
        &self.io
    }

    /// Mutably borrow the underlying transport stream.
    #[must_use]
    pub const fn get_mut(&mut self) -> &mut S {
        &mut self.io
    }

    /// Send an encrypted `close_notify` warning alert and flush the transport.
    ///
    /// # Errors
    /// Returns an [`io::Error`] if writing or flushing the alert fails.
    pub fn shutdown(&mut self) -> io::Result<()> {
        if self.eof {
            return Ok(());
        }
        self.eof = true;
        self.records
            .send_alert(&mut self.io, ALERT_LEVEL_WARNING, ALERT_CLOSE_NOTIFY)
            .map_err(tls_to_io_error)
    }

    fn handle_post_handshake(&mut self, payload: &[u8]) -> Result<(), TlsError> {
        self.post_hs.push_bytes(payload)?;
        while let Some((msg_type, raw)) = self.post_hs.try_pop()? {
            match msg_type {
                HS_NEW_SESSION_TICKET if self.is_client => {}
                HS_KEY_UPDATE => {
                    if raw.len() != 5 || (raw[4] != 0 && raw[4] != 1) {
                        return Err(TlsError::Alert(
                            ALERT_DECODE_ERROR,
                            "malformed KeyUpdate message",
                        ));
                    }
                    let next_read = update_traffic_secret(&self.read_secret)?;
                    let next_read_keys = traffic_keys(&next_read, self.suite)?;
                    self.records.set_read_keys(&next_read_keys)?;
                    self.read_secret = next_read;
                    if raw[4] == 1 {
                        self.records.write_record(
                            &mut self.io,
                            CONTENT_HANDSHAKE,
                            &[HS_KEY_UPDATE, 0, 0, 1, 0],
                        )?;
                        self.io.flush()?;
                        let next_write = update_traffic_secret(&self.write_secret)?;
                        let next_write_keys = traffic_keys(&next_write, self.suite)?;
                        self.records.set_write_keys(&next_write_keys)?;
                        self.write_secret = next_write;
                    }
                }
                _ => {
                    return Err(TlsError::Alert(
                        ALERT_UNEXPECTED_MESSAGE,
                        "unexpected post-handshake TLS message",
                    ));
                }
            }
        }
        Ok(())
    }
}

fn tls_to_io_error(err: TlsError) -> io::Error {
    match err {
        TlsError::Io(io_err) => io_err,
        TlsError::UnexpectedEof => io::Error::new(
            ErrorKind::UnexpectedEof,
            "TLS stream closed without close_notify",
        ),
        other => io::Error::new(ErrorKind::InvalidData, other),
    }
}

impl<S: Read + Write> Read for Tls13Stream<S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.pending_pos < self.pending_read.len() {
            let avail = &self.pending_read[self.pending_pos..];
            let take = avail.len().min(buf.len());
            buf[..take].copy_from_slice(&avail[..take]);
            self.pending_pos += take;
            if self.pending_pos == self.pending_read.len() {
                wipe_bytes(&mut self.pending_read);
                self.pending_read.clear();
                self.pending_pos = 0;
            }
            return Ok(take);
        }
        if self.eof {
            return Ok(0);
        }

        loop {
            match self.records.read_record(&mut self.io, false, false) {
                Ok((CONTENT_APPLICATION_DATA, data)) => {
                    if data.is_empty() {
                        continue;
                    }
                    let take = data.len().min(buf.len());
                    buf[..take].copy_from_slice(&data[..take]);
                    if take < data.len() {
                        self.pending_read = data;
                        self.pending_pos = take;
                    }
                    return Ok(take);
                }
                Ok((CONTENT_ALERT, data)) => {
                    if data.len() == 2 && data[1] == ALERT_CLOSE_NOTIFY {
                        self.eof = true;
                        return Ok(0);
                    }
                    return Err(tls_to_io_error(handshake::parse_peer_alert(&data)));
                }
                Ok((CONTENT_HANDSHAKE, data)) => {
                    if let Err(err) = self.handle_post_handshake(&data) {
                        if let TlsError::Alert(desc, _) = &err
                            && self
                                .records
                                .send_alert(&mut self.io, ALERT_LEVEL_FATAL, *desc)
                                .is_err()
                        {
                            return Err(tls_to_io_error(err));
                        }
                        return Err(tls_to_io_error(err));
                    }
                }
                Ok(_) => {
                    let err = TlsError::Alert(
                        ALERT_UNEXPECTED_MESSAGE,
                        "unexpected record content type in application data phase",
                    );
                    if let TlsError::Alert(desc, _) = &err
                        && self
                            .records
                            .send_alert(&mut self.io, ALERT_LEVEL_FATAL, *desc)
                            .is_err()
                    {
                        return Err(tls_to_io_error(err));
                    }
                    return Err(tls_to_io_error(err));
                }
                Err(err) => {
                    if let TlsError::Alert(desc, _) = &err
                        && self
                            .records
                            .send_alert(&mut self.io, ALERT_LEVEL_FATAL, *desc)
                            .is_err()
                    {
                        return Err(tls_to_io_error(err));
                    }
                    return Err(tls_to_io_error(err));
                }
            }
        }
    }
}

impl<S: Read + Write> Write for Tls13Stream<S> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let chunk_len = buf.len().min(MAX_PLAINTEXT_LEN);
        self.records
            .write_record(&mut self.io, CONTENT_APPLICATION_DATA, &buf[..chunk_len])
            .map_err(tls_to_io_error)?;
        Ok(chunk_len)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.io.flush()
    }
}

fn read_bounded(path: &Path, max_bytes: usize) -> Result<Vec<u8>, TlsError> {
    let file = File::open(path)?;
    let mut out = Vec::new();
    let limit = max_bytes as u64 + 1;
    file.take(limit).read_to_end(&mut out)?;
    if out.len() > max_bytes {
        wipe_bytes(&mut out);
        return Err(TlsError::Pem("PEM file exceeds maximum allowed size"));
    }
    Ok(out)
}

/// Wipe a UTF-8 `String`'s backing buffer safely before clearing it.
fn wipe_string(secret: &mut String) {
    let mut owned = std::mem::take(secret).into_bytes();
    wipe_bytes(&mut owned);
}

/// Encode DER bytes as a line-wrapped PEM block.
fn pem_encode(label: &str, der: &[u8]) -> String {
    let mut b64 = String::with_capacity((der.len().div_ceil(3) * 4).min(MAX_TLS_PREALLOC));
    for chunk in der.chunks(3) {
        let mut bits = 0_u32;
        for (idx, &byte) in chunk.iter().enumerate() {
            bits |= u32::from(byte) << (16 - 8 * idx);
        }
        for idx in 0..4 {
            if idx <= chunk.len() {
                b64.push(char::from(
                    B64_ALPHABET[((bits >> (18 - 6 * idx)) & 0x3f) as usize],
                ));
            } else {
                b64.push('=');
            }
        }
    }
    let mut out = String::with_capacity((b64.len() + label.len() * 2 + 48).min(MAX_TLS_PREALLOC));
    out.push_str("-----BEGIN ");
    out.push_str(label);
    out.push_str("-----\n");
    for line in b64.as_bytes().chunks(64) {
        if let Ok(s) = std::str::from_utf8(line) {
            out.push_str(s);
            out.push('\n');
        }
    }
    out.push_str("-----END ");
    out.push_str(label);
    out.push_str("-----\n");
    out
}

/// Decode all PEM blocks matching `expected_label` using standard base64 with `=` padding.
fn pem_decode_blocks(pem: &[u8], expected_label: &str) -> Result<Vec<Vec<u8>>, TlsError> {
    let text = std::str::from_utf8(pem).map_err(|_| TlsError::Pem("PEM input is not UTF-8"))?;
    let begin = format!("-----BEGIN {expected_label}-----");
    let end = format!("-----END {expected_label}-----");

    let mut blocks = Vec::new();
    let mut current: Option<String> = None;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if let Some(buf) = current.as_mut() {
            if line == end {
                let decoded = b64_decode_standard(buf);
                wipe_string(buf);
                current = None;
                let der = decoded?;
                if blocks.len() >= MAX_PEM_BLOCKS {
                    return Err(TlsError::Pem("too many PEM blocks"));
                }
                blocks.push(der);
            } else {
                buf.push_str(line);
            }
        } else if line == begin {
            current = Some(String::new());
        }
    }
    if let Some(mut buf) = current {
        wipe_string(&mut buf);
        return Err(TlsError::Pem("unterminated PEM block"));
    }
    if blocks.is_empty() {
        return Err(TlsError::Pem("no matching PEM block found"));
    }
    Ok(blocks)
}

fn b64_value(byte: u8) -> Option<u32> {
    B64_ALPHABET
        .iter()
        .position(|&c| c == byte)
        .map(|pos| pos as u32)
}

fn b64_decode_standard(input: &str) -> Result<Vec<u8>, TlsError> {
    let bytes = input.as_bytes();
    if bytes.is_empty() || bytes.len() % 4 != 0 {
        return Err(TlsError::Pem("invalid PEM base64 length"));
    }
    let mut out = Vec::with_capacity((bytes.len() / 4 * 3).min(MAX_CERT_PEM_BYTES));
    let chunks = bytes.as_chunks::<4>().0;
    let chunk_count = chunks.len();
    for (idx, chunk) in chunks.iter().enumerate() {
        let is_last = idx + 1 == chunk_count;
        let pad = match (chunk[2] == b'=', chunk[3] == b'=') {
            (false, false) => 0,
            (false, true) if is_last => 1,
            (true, true) if is_last => 2,
            _ => return Err(TlsError::Pem("invalid PEM base64 padding")), // exhaustive-ok: reject mid-stream or malformed padding
        };
        let a = b64_value(chunk[0]).ok_or(TlsError::Pem("invalid PEM base64 character"))?;
        let b = b64_value(chunk[1]).ok_or(TlsError::Pem("invalid PEM base64 character"))?;
        let c = if pad == 2 {
            0
        } else {
            b64_value(chunk[2]).ok_or(TlsError::Pem("invalid PEM base64 character"))?
        };
        let d = if pad >= 1 {
            0
        } else {
            b64_value(chunk[3]).ok_or(TlsError::Pem("invalid PEM base64 character"))?
        };
        let bits = (a << 18) | (b << 12) | (c << 6) | d;
        if pad == 1 && (bits & 0x00ff) != 0 {
            return Err(TlsError::Pem("non-zero PEM base64 padding bits"));
        }
        if pad == 2 && (bits & 0xffff) != 0 {
            return Err(TlsError::Pem("non-zero PEM base64 padding bits"));
        }
        let raw = bits.to_be_bytes();
        out.extend_from_slice(&raw[1..(4 - pad)]);
    }
    Ok(out)
}

fn der_len(out: &mut Vec<u8>, len: usize) {
    if len < 0x80 {
        out.push(len as u8);
    } else if len <= 0xff {
        out.push(0x81);
        out.push(len as u8);
    } else if len <= 0xffff {
        out.push(0x82);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(0x83);
        out.push(((len >> 16) & 0xff) as u8);
        out.push(((len >> 8) & 0xff) as u8);
        out.push((len & 0xff) as u8);
    }
}

fn der_tlv(out: &mut Vec<u8>, tag: u8, content: &[u8]) {
    out.push(tag);
    der_len(out, content.len());
    out.extend_from_slice(content);
}

fn der_oid(out: &mut Vec<u8>, oid_body: &[u8]) {
    der_tlv(out, 0x06, oid_body);
}

fn der_bit_string(out: &mut Vec<u8>, unused_bits: u8, bytes: &[u8]) {
    let mut content = Vec::with_capacity((1 + bytes.len()).min(MAX_TLS_PREALLOC));
    content.push(unused_bits);
    content.extend_from_slice(bytes);
    der_tlv(out, 0x03, &content);
}

fn write_ecdsa_sha256_alg_id(out: &mut Vec<u8>) {
    let mut inner = Vec::with_capacity((2 + OID_ECDSA_WITH_SHA256.len()).min(MAX_TLS_PREALLOC));
    der_oid(&mut inner, OID_ECDSA_WITH_SHA256);
    der_tlv(out, 0x30, &inner);
}

fn encode_p256_pkcs8(private_scalar: &[u8; 32], public_key: &[u8; 65]) -> Vec<u8> {
    let mut ec_priv_inner = Vec::with_capacity(128_usize.min(MAX_TLS_PREALLOC));
    ec_priv_inner.extend_from_slice(&[0x02, 0x01, 0x01]); // version = 1
    der_tlv(&mut ec_priv_inner, 0x04, private_scalar);
    let mut pub_bits = Vec::with_capacity(68_usize.min(MAX_TLS_PREALLOC));
    der_bit_string(&mut pub_bits, 0, public_key);
    der_tlv(&mut ec_priv_inner, 0xa1, &pub_bits);

    let mut ec_priv_der = Vec::with_capacity((ec_priv_inner.len() + 4).min(MAX_TLS_PREALLOC));
    der_tlv(&mut ec_priv_der, 0x30, &ec_priv_inner);
    wipe_bytes(&mut ec_priv_inner);

    let mut alg_inner = Vec::with_capacity(24_usize.min(MAX_TLS_PREALLOC));
    der_oid(&mut alg_inner, OID_ID_EC_PUBLIC_KEY);
    der_oid(&mut alg_inner, OID_PRIME256V1);

    let mut pki_inner = Vec::with_capacity((ec_priv_der.len() + 32).min(MAX_TLS_PREALLOC));
    pki_inner.extend_from_slice(&[0x02, 0x01, 0x00]); // version = 0
    der_tlv(&mut pki_inner, 0x30, &alg_inner);
    der_tlv(&mut pki_inner, 0x04, &ec_priv_der);
    wipe_bytes(&mut ec_priv_der);

    let mut pkcs8_der = Vec::with_capacity((pki_inner.len() + 4).min(MAX_TLS_PREALLOC));
    der_tlv(&mut pkcs8_der, 0x30, &pki_inner);
    wipe_bytes(&mut pki_inner);
    pkcs8_der
}

fn parse_p256_pkcs8(pkcs8: &[u8]) -> Result<[u8; 32], TlsError> {
    let mut outer = DerReader::new(pkcs8);
    let (_, pki_body) = outer.expect_tag(0x30)?;
    if !outer.is_empty() {
        return Err(TlsError::Certificate("trailing bytes after PKCS#8 key"));
    }
    let mut pki = DerReader::new(pki_body);
    let (_, version) = pki.expect_tag(0x02)?;
    if version != [0x00] && version != [0x01] {
        return Err(TlsError::Certificate("unsupported PKCS#8 version"));
    }
    let (_, alg_body) = pki.expect_tag(0x30)?;
    let (key_oid, key_param) = parse_alg_id_oid(alg_body)?;
    if key_oid != OID_ID_EC_PUBLIC_KEY || key_param != Some(OID_PRIME256V1) {
        return Err(TlsError::Certificate(
            "expected ECDSA-P256 PKCS#8 private key",
        ));
    }
    let (_, ec_priv_der) = pki.expect_tag(0x04)?;
    while !pki.is_empty() {
        let (tag, _, _) = pki.read_tlv()?;
        if tag != 0xa0 && tag != 0xa1 {
            return Err(TlsError::Certificate("unexpected field in PKCS#8 key"));
        }
    }

    let mut ec_outer = DerReader::new(ec_priv_der);
    let (_, ec_body) = ec_outer.expect_tag(0x30)?;
    if !ec_outer.is_empty() {
        return Err(TlsError::Certificate("trailing bytes after ECPrivateKey"));
    }
    let mut ec = DerReader::new(ec_body);
    let (_, ec_version) = ec.expect_tag(0x02)?;
    if ec_version != [0x01] {
        return Err(TlsError::Certificate("unsupported ECPrivateKey version"));
    }
    let (_, priv_bytes) = ec.expect_tag(0x04)?;
    let mut scalar = [0_u8; 32];
    if priv_bytes.len() != 32 {
        return Err(TlsError::Certificate(
            "expected 32-byte P-256 private scalar",
        ));
    }
    scalar.copy_from_slice(priv_bytes);
    while !ec.is_empty() {
        let (tag, _, val) = ec.read_tlv()?;
        match tag {
            0xa0 => {
                let mut pr = DerReader::new(val);
                let (_, oid) = pr.expect_tag(0x06)?;
                if !pr.is_empty() || oid != OID_PRIME256V1 {
                    wipe_bytes(&mut scalar);
                    return Err(TlsError::Certificate("ECPrivateKey curve mismatch"));
                }
            }
            0xa1 => {
                let mut br = DerReader::new(val);
                let (_, bits) = br.expect_tag(0x03)?;
                if !br.is_empty() {
                    wipe_bytes(&mut scalar);
                    return Err(TlsError::Certificate("malformed ECPrivateKey publicKey"));
                }
                let raw_pub = parse_bit_string_zero_unused(bits)?;
                if raw_pub.len() != 65 || raw_pub[0] != 0x04 {
                    wipe_bytes(&mut scalar);
                    return Err(TlsError::Certificate("invalid ECPrivateKey publicKey"));
                }
            }
            _ => {
                wipe_bytes(&mut scalar);
                return Err(TlsError::Certificate("unexpected field in ECPrivateKey"));
            }
        }
    }
    Ok(scalar)
}

fn parse_ed25519_pkcs8(pkcs8: &[u8]) -> Result<[u8; 32], TlsError> {
    let mut outer = DerReader::new(pkcs8);
    let (_, pki_body) = outer.expect_tag(0x30)?;
    if !outer.is_empty() {
        return Err(TlsError::Certificate("trailing bytes after PKCS#8 key"));
    }
    let mut pki = DerReader::new(pki_body);
    let (_, version) = pki.expect_tag(0x02)?;
    if version != [0x00] && version != [0x01] {
        return Err(TlsError::Certificate("unsupported PKCS#8 version"));
    }
    let (_, alg_body) = pki.expect_tag(0x30)?;
    let (key_oid, key_param) = parse_alg_id_oid(alg_body)?;
    if key_oid != OID_ED25519 || key_param.is_some() {
        return Err(TlsError::Certificate("expected Ed25519 PKCS#8 private key"));
    }
    let (_, seed_der) = pki.expect_tag(0x04)?;
    while !pki.is_empty() {
        let (tag, _, _) = pki.read_tlv()?;
        if tag != 0xa0 && tag != 0xa1 {
            return Err(TlsError::Certificate("unexpected field in PKCS#8 key"));
        }
    }
    let mut seed_reader = DerReader::new(seed_der);
    let (_, seed_bytes) = seed_reader.expect_tag(0x04)?;
    if !seed_reader.is_empty() || seed_bytes.len() != 32 {
        return Err(TlsError::Certificate("invalid Ed25519 PKCS#8 seed length"));
    }
    let mut seed = [0_u8; 32];
    seed.copy_from_slice(seed_bytes);
    Ok(seed)
}

fn build_self_signed_tbs(
    serial: &[u8; 16],
    cn: &str,
    pub_bytes_65: &[u8],
    sans: &[&str],
) -> Result<Vec<u8>, TlsError> {
    let mut tbs_inner = Vec::with_capacity(512_usize.min(MAX_TLS_PREALLOC));
    // version [0] EXPLICIT INTEGER v3 (2)
    tbs_inner.extend_from_slice(&[0xa0, 0x03, 0x02, 0x01, 0x02]);
    // serialNumber (positive non-zero integer with MSB clear)
    der_tlv(&mut tbs_inner, 0x02, serial);
    // signature AlgorithmIdentifier
    write_ecdsa_sha256_alg_id(&mut tbs_inner);

    // issuer / subject Name: SEQUENCE { SET { SEQUENCE { OID(CN), UTF8String(cn) } } }
    let mut atv = Vec::with_capacity((16 + cn.len()).min(MAX_TLS_PREALLOC));
    der_oid(&mut atv, OID_COMMON_NAME);
    der_tlv(&mut atv, 0x0c, cn.as_bytes());
    let mut atv_seq = Vec::with_capacity((atv.len() + 4).min(MAX_TLS_PREALLOC));
    der_tlv(&mut atv_seq, 0x30, &atv);
    let mut rdn_set = Vec::with_capacity((atv_seq.len() + 4).min(MAX_TLS_PREALLOC));
    der_tlv(&mut rdn_set, 0x31, &atv_seq);
    let mut name_der = Vec::with_capacity((rdn_set.len() + 4).min(MAX_TLS_PREALLOC));
    der_tlv(&mut name_der, 0x30, &rdn_set);
    // issuer
    tbs_inner.extend_from_slice(&name_der);

    // validity: 2025-01-01T00:00:00Z .. 2049-12-31T23:59:59Z (UTCTime per RFC 5280 §4.1.2.5)
    let mut validity = Vec::with_capacity(32_usize.min(MAX_TLS_PREALLOC));
    der_tlv(&mut validity, 0x17, b"250101000000Z");
    der_tlv(&mut validity, 0x17, b"491231235959Z");
    der_tlv(&mut tbs_inner, 0x30, &validity);

    // subject (same as issuer for self-signed)
    tbs_inner.extend_from_slice(&name_der);

    // subjectPublicKeyInfo
    let mut spki_alg = Vec::with_capacity(24_usize.min(MAX_TLS_PREALLOC));
    der_oid(&mut spki_alg, OID_ID_EC_PUBLIC_KEY);
    der_oid(&mut spki_alg, OID_PRIME256V1);
    let mut spki = Vec::with_capacity(96_usize.min(MAX_TLS_PREALLOC));
    der_tlv(&mut spki, 0x30, &spki_alg);
    der_bit_string(&mut spki, 0, pub_bytes_65);
    der_tlv(&mut tbs_inner, 0x30, &spki);

    // extensions [3] EXPLICIT SEQUENCE OF Extension
    let mut exts = Vec::with_capacity(192_usize.min(MAX_TLS_PREALLOC));
    // basicConstraints (critical, CA:TRUE for self-signed trust anchor compatibility)
    let mut bc_val = Vec::with_capacity(8_usize.min(MAX_TLS_PREALLOC));
    der_tlv(&mut bc_val, 0x30, &[0x01, 0x01, 0xff]);
    push_x509_ext(&mut exts, OID_BASIC_CONSTRAINTS, true, &bc_val);
    // keyUsage (critical, digitalSignature | keyCertSign | cRLSign = 0x86, 1 unused bit)
    let mut ku_val = Vec::with_capacity(4_usize.min(MAX_TLS_PREALLOC));
    der_bit_string(&mut ku_val, 1, &[0x86]);
    push_x509_ext(&mut exts, OID_KEY_USAGE, true, &ku_val);
    // extKeyUsage (id-kp-serverAuth)
    let mut eku_inner = Vec::with_capacity(12_usize.min(MAX_TLS_PREALLOC));
    der_oid(&mut eku_inner, OID_SERVER_AUTH);
    let mut eku_val = Vec::with_capacity(16_usize.min(MAX_TLS_PREALLOC));
    der_tlv(&mut eku_val, 0x30, &eku_inner);
    push_x509_ext(&mut exts, OID_EXT_KEY_USAGE, false, &eku_val);

    // subjectAltName
    if !sans.is_empty() {
        let mut names = Vec::with_capacity((sans.len() * 20).min(MAX_TLS_PREALLOC));
        for &entry in sans {
            if let Ok(ip) = entry.parse::<IpAddr>() {
                match ip {
                    IpAddr::V4(v4) => der_tlv(&mut names, 0x87, &v4.octets()),
                    IpAddr::V6(v6) => der_tlv(&mut names, 0x87, &v6.octets()),
                }
            } else {
                if entry.is_empty() || entry.len() > 253 || !entry.is_ascii() {
                    return Err(TlsError::Certificate("invalid DNS SAN entry"));
                }
                der_tlv(&mut names, 0x82, entry.as_bytes());
            }
        }
        let mut san_val = Vec::with_capacity((names.len() + 4).min(MAX_TLS_PREALLOC));
        der_tlv(&mut san_val, 0x30, &names);
        push_x509_ext(&mut exts, OID_SUBJECT_ALT_NAME, false, &san_val);
    }

    let mut exts_seq = Vec::with_capacity((exts.len() + 4).min(MAX_TLS_PREALLOC));
    der_tlv(&mut exts_seq, 0x30, &exts);
    der_tlv(&mut tbs_inner, 0xa3, &exts_seq);

    let mut tbs_der = Vec::with_capacity((tbs_inner.len() + 8).min(MAX_TLS_PREALLOC));
    der_tlv(&mut tbs_der, 0x30, &tbs_inner);
    Ok(tbs_der)
}

fn push_x509_ext(out: &mut Vec<u8>, oid: &[u8], critical: bool, value: &[u8]) {
    let mut ext = Vec::with_capacity((oid.len() + value.len() + 12).min(MAX_TLS_PREALLOC));
    der_oid(&mut ext, oid);
    if critical {
        ext.extend_from_slice(&[0x01, 0x01, 0xff]);
    }
    der_tlv(&mut ext, 0x04, value);
    der_tlv(out, 0x30, &ext);
}

/// Strict ASN.1 DER TLV cursor.
struct DerReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> DerReader<'a> {
    const fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    const fn is_empty(&self) -> bool {
        self.pos == self.data.len()
    }

    fn read_tlv(&mut self) -> Result<(u8, &'a [u8], &'a [u8]), TlsError> {
        let start = self.pos;
        let &tag = self
            .data
            .get(self.pos)
            .ok_or(TlsError::Certificate("truncated DER element"))?;
        self.pos += 1;
        let &first_len = self
            .data
            .get(self.pos)
            .ok_or(TlsError::Certificate("truncated DER length"))?;
        self.pos += 1;

        let len = if first_len < 0x80 {
            usize::from(first_len)
        } else {
            let count = usize::from(first_len & 0x7f);
            if count == 0 || count > 4 {
                return Err(TlsError::Certificate("unsupported DER length encoding"));
            }
            let len_end = self
                .pos
                .checked_add(count)
                .filter(|&e| e <= self.data.len())
                .ok_or(TlsError::Certificate("truncated DER long length"))?;
            let len_bytes = &self.data[self.pos..len_end];
            if len_bytes[0] == 0 {
                return Err(TlsError::Certificate("non-minimal DER length encoding"));
            }
            let mut val = 0_usize;
            for &byte in len_bytes {
                val = (val << 8) | usize::from(byte);
            }
            if val < 0x80 {
                return Err(TlsError::Certificate("non-canonical DER long length"));
            }
            self.pos = len_end;
            val
        };

        let val_end = self
            .pos
            .checked_add(len)
            .filter(|&e| e <= self.data.len())
            .ok_or(TlsError::Certificate("truncated DER value"))?;
        let value = &self.data[self.pos..val_end];
        let full = &self.data[start..val_end];
        self.pos = val_end;
        Ok((tag, full, value))
    }

    fn expect_tag(&mut self, expected_tag: u8) -> Result<(&'a [u8], &'a [u8]), TlsError> {
        let (tag, full, value) = self.read_tlv()?;
        if tag != expected_tag {
            return Err(TlsError::Certificate("unexpected DER tag"));
        }
        Ok((full, value))
    }
}

/// Supported public key types extracted from an X.509 `SubjectPublicKeyInfo`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LeafPublicKey {
    EcdsaP256(Vec<u8>),
    Ed25519(Vec<u8>),
}

/// Parsed subset of an X.509 certificate needed for chain and SAN verification.
#[derive(Clone, Debug)]
pub(crate) struct ParsedCert<'a> {
    pub(crate) tbs_raw: &'a [u8],
    pub(crate) sig_alg_oid: &'a [u8],
    pub(crate) signature: &'a [u8],
    pub(crate) public_key: LeafPublicKey,
    pub(crate) dns_sans: Vec<String>,
    pub(crate) ip_sans: Vec<IpAddr>,
}

fn parse_alg_id_oid(der: &[u8]) -> Result<(&[u8], Option<&[u8]>), TlsError> {
    let mut r = DerReader::new(der);
    let (_, oid) = r.expect_tag(0x06)?;
    let param_oid = if r.is_empty() {
        None
    } else {
        let (tag, _, val) = r.read_tlv()?;
        if !r.is_empty() {
            return Err(TlsError::Certificate("trailing AlgorithmIdentifier bytes"));
        }
        (tag == 0x06).then_some(val)
    };
    Ok((oid, param_oid))
}

fn parse_bit_string_zero_unused(val: &[u8]) -> Result<&[u8], TlsError> {
    let (&unused, rest) = val
        .split_first()
        .ok_or(TlsError::Certificate("empty BIT STRING"))?;
    if unused != 0 {
        return Err(TlsError::Certificate(
            "unexpected unused bits in BIT STRING",
        ));
    }
    Ok(rest)
}

/// Parse an X.509 DER certificate into its TBS bytes, signature, SPKI, and SANs.
pub(crate) fn parse_x509_cert(der: &[u8]) -> Result<ParsedCert<'_>, TlsError> {
    let mut outer = DerReader::new(der);
    let (_, cert_body) = outer.expect_tag(0x30)?;
    if !outer.is_empty() {
        return Err(TlsError::Certificate(
            "trailing bytes after X.509 certificate",
        ));
    }

    let mut cert = DerReader::new(cert_body);
    let (tbs_raw, tbs_body) = cert.expect_tag(0x30)?;
    let (_, sig_alg_body) = cert.expect_tag(0x30)?;
    let (_, sig_val_body) = cert.expect_tag(0x03)?;
    if !cert.is_empty() {
        return Err(TlsError::Certificate(
            "trailing fields in X.509 certificate",
        ));
    }

    let (sig_alg_oid, _) = parse_alg_id_oid(sig_alg_body)?;
    let signature = parse_bit_string_zero_unused(sig_val_body)?;

    let mut tbs = DerReader::new(tbs_body);
    let (first_tag, _, _) = tbs.read_tlv()?;
    if first_tag == 0xa0 {
        // Explicit version [0] present; next field is serialNumber INTEGER.
        tbs.expect_tag(0x02)?;
    } else if first_tag != 0x02 {
        return Err(TlsError::Certificate("unexpected TBSCertificate start tag"));
    }

    let (_, tbs_sig_alg_body) = tbs.expect_tag(0x30)?;
    let (tbs_sig_oid, _) = parse_alg_id_oid(tbs_sig_alg_body)?;
    if tbs_sig_oid != sig_alg_oid {
        return Err(TlsError::Certificate(
            "certificate signature algorithm mismatch",
        ));
    }

    let _issuer = tbs.expect_tag(0x30)?;
    let _validity = tbs.expect_tag(0x30)?;
    let _subject = tbs.expect_tag(0x30)?;
    let (_, spki_body) = tbs.expect_tag(0x30)?;

    let mut spki = DerReader::new(spki_body);
    let (_, spki_alg_body) = spki.expect_tag(0x30)?;
    let (_, spki_bits) = spki.expect_tag(0x03)?;
    if !spki.is_empty() {
        return Err(TlsError::Certificate("trailing bytes in SPKI"));
    }
    let (key_oid, key_param) = parse_alg_id_oid(spki_alg_body)?;
    let key_bytes = parse_bit_string_zero_unused(spki_bits)?;

    let public_key = if key_oid == OID_ID_EC_PUBLIC_KEY && key_param == Some(OID_PRIME256V1) {
        if key_bytes.len() != 65 || key_bytes[0] != 0x04 {
            return Err(TlsError::Certificate("invalid P-256 public key bytes"));
        }
        LeafPublicKey::EcdsaP256(key_bytes.to_vec())
    } else if key_oid == OID_ED25519 && key_param.is_none() {
        if key_bytes.len() != 32 {
            return Err(TlsError::Certificate("invalid Ed25519 public key bytes"));
        }
        LeafPublicKey::Ed25519(key_bytes.to_vec())
    } else {
        return Err(TlsError::Certificate(
            "unsupported certificate public key algorithm",
        ));
    };

    let mut dns_sans = Vec::new();
    let mut ip_sans = Vec::new();
    while !tbs.is_empty() {
        let (tag, _, val) = tbs.read_tlv()?;
        if tag == 0xa3 {
            parse_extensions_sans(val, &mut dns_sans, &mut ip_sans)?;
        }
    }

    Ok(ParsedCert {
        tbs_raw,
        sig_alg_oid,
        signature,
        public_key,
        dns_sans,
        ip_sans,
    })
}

fn parse_extensions_sans(
    exts_explicit: &[u8],
    dns_sans: &mut Vec<String>,
    ip_sans: &mut Vec<IpAddr>,
) -> Result<(), TlsError> {
    let mut outer = DerReader::new(exts_explicit);
    let (_, exts_seq) = outer.expect_tag(0x30)?;
    if !outer.is_empty() {
        return Err(TlsError::Certificate(
            "trailing bytes in extensions wrapper",
        ));
    }
    let mut list = DerReader::new(exts_seq);
    while !list.is_empty() {
        let (_, ext_body) = list.expect_tag(0x30)?;
        let mut ext = DerReader::new(ext_body);
        let (_, oid) = ext.expect_tag(0x06)?;
        let (next_tag, _, next_val) = ext.read_tlv()?;
        let ext_val = if next_tag == 0x01 {
            let (_, val) = ext.expect_tag(0x04)?;
            val
        } else if next_tag == 0x04 {
            next_val
        } else {
            return Err(TlsError::Certificate("unexpected X.509 extension field"));
        };
        if !ext.is_empty() {
            return Err(TlsError::Certificate("trailing bytes in X.509 extension"));
        }
        if oid == OID_SUBJECT_ALT_NAME {
            let mut san_outer = DerReader::new(ext_val);
            let (_, san_seq) = san_outer.expect_tag(0x30)?;
            if !san_outer.is_empty() {
                return Err(TlsError::Certificate("trailing bytes in SAN extension"));
            }
            let mut names = DerReader::new(san_seq);
            while !names.is_empty() {
                let (tag, _, val) = names.read_tlv()?;
                match tag {
                    0x82 => {
                        let dns = std::str::from_utf8(val)
                            .map_err(|_| TlsError::Certificate("non-UTF-8 DNS SAN"))?;
                        dns_sans.push(dns.to_ascii_lowercase());
                    }
                    0x87 => {
                        if let Ok(octets) = <[u8; 4]>::try_from(val) {
                            ip_sans.push(IpAddr::from(octets));
                        } else if let Ok(octets) = <[u8; 16]>::try_from(val) {
                            ip_sans.push(IpAddr::from(octets));
                        } else {
                            return Err(TlsError::Certificate("invalid IP SAN length"));
                        }
                    }
                    _ => {} // exhaustive-ok: ignore unused GeneralName variants
                }
            }
        }
    }
    Ok(())
}

fn verify_cert_signature(
    subject: &ParsedCert<'_>,
    issuer: &ParsedCert<'_>,
) -> Result<(), TlsError> {
    match (&issuer.public_key, subject.sig_alg_oid) {
        (LeafPublicKey::EcdsaP256(pub_bytes), oid) if oid == OID_ECDSA_WITH_SHA256 => {
            let digest = crypto::sha256(subject.tbs_raw);
            crypto::p256_ecdsa_verify_der(pub_bytes, &digest, subject.signature).map_err(|_| {
                TlsError::Alert(ALERT_BAD_CERTIFICATE, "X.509 ECDSA signature invalid")
            })
        }
        (LeafPublicKey::Ed25519(pub_bytes), oid) if oid == OID_ED25519 => {
            crypto::ed25519_verify(pub_bytes, subject.tbs_raw, subject.signature).map_err(|_| {
                TlsError::Alert(ALERT_BAD_CERTIFICATE, "X.509 Ed25519 signature invalid")
            })
        }
        _ => Err(TlsError::Alert(
            ALERT_BAD_CERTIFICATE,
            "certificate signature algorithm unsupported for issuer key",
        )),
    }
}

/// Verify a server certificate chain against `trust_anchors_der`.
pub(crate) fn verify_certificate_chain(
    chain: &[Vec<u8>],
    trust_anchors_der: &[Vec<u8>],
) -> Result<(), TlsError> {
    if chain.is_empty() || chain.len() > MAX_CHAIN_DEPTH {
        return Err(TlsError::Alert(
            ALERT_BAD_CERTIFICATE,
            "invalid server certificate chain depth",
        ));
    }
    // Accept direct pinned certificate match (e.g. self-signed certificate passed as CA).
    if trust_anchors_der.iter().any(|anchor| anchor == &chain[0]) {
        parse_x509_cert(&chain[0])?;
        return Ok(());
    }

    let mut parsed_chain = Vec::with_capacity(chain.len().min(MAX_TLS_PREALLOC));
    for der in chain {
        parsed_chain.push(parse_x509_cert(der)?);
    }
    for pair in parsed_chain.windows(2) {
        verify_cert_signature(&pair[0], &pair[1])?;
    }
    let Some(last) = parsed_chain.last() else {
        return Err(TlsError::Alert(
            ALERT_BAD_CERTIFICATE,
            "empty certificate chain",
        ));
    };
    for anchor_der in trust_anchors_der {
        if anchor_der == &chain[chain.len() - 1] {
            return Ok(());
        }
        if let Ok(anchor) = parse_x509_cert(anchor_der)
            && verify_cert_signature(last, &anchor).is_ok()
        {
            return Ok(());
        }
    }
    Err(TlsError::Alert(
        ALERT_BAD_CERTIFICATE,
        "server certificate chain is not trusted",
    ))
}

/// Match a requested hostname or IP address against the certificate's SAN extension.
pub(crate) fn cert_matches_server_name(cert: &ParsedCert<'_>, server_name: &str) -> bool {
    if let Ok(ip) = server_name.parse::<IpAddr>() {
        return cert.ip_sans.contains(&ip);
    }
    let target = server_name.to_ascii_lowercase();
    cert.dns_sans.iter().any(|pattern| {
        if pattern == &target {
            return true;
        }
        if let Some(suffix) = pattern.strip_prefix("*.")
            && let Some((_, rest)) = target.split_once('.')
        {
            return !suffix.is_empty() && suffix.contains('.') && rest == suffix;
        }
        false
    })
}

#[cfg(test)]
mod tests {
    use std::io::{self, Read, Write};
    use std::sync::mpsc;

    use super::*;

    /// Bidirectional in-memory pipe for testing TLS 1.3 streams without network sockets.
    struct Pipe {
        rx: mpsc::Receiver<Vec<u8>>,
        tx: mpsc::Sender<Vec<u8>>,
        buf: Vec<u8>,
        pos: usize,
    }

    impl Pipe {
        fn pair() -> (Self, Self) {
            let (tx_a, rx_b) = mpsc::channel();
            let (tx_b, rx_a) = mpsc::channel();
            (
                Self {
                    rx: rx_a,
                    tx: tx_a,
                    buf: Vec::new(),
                    pos: 0,
                },
                Self {
                    rx: rx_b,
                    tx: tx_b,
                    buf: Vec::new(),
                    pos: 0,
                },
            )
        }
    }

    impl Read for Pipe {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            while self.pos >= self.buf.len() {
                match self.rx.recv() {
                    Ok(chunk) => {
                        self.buf = chunk;
                        self.pos = 0;
                    }
                    Err(_) => return Ok(0),
                }
            }
            let take = (self.buf.len() - self.pos).min(out.len());
            out[..take].copy_from_slice(&self.buf[self.pos..self.pos + take]);
            self.pos += take;
            Ok(take)
        }
    }

    impl Write for Pipe {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.tx
                .send(data.to_vec())
                .map_err(|_| io::Error::new(ErrorKind::BrokenPipe, "pipe closed"))?;
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn self_signed_cert_pem_round_trip_and_san_matching() -> Result<(), TlsError> {
        let (cfg, cert_pem, key_pem) =
            Tls13ServerConfig::generate_self_signed(&["localhost", "127.0.0.1"])?;
        let reloaded = Tls13ServerConfig::from_pem(cert_pem.as_bytes(), key_pem.as_bytes())?;
        assert_eq!(reloaded.cert_chain_der, cfg.cert_chain_der);

        let parsed = parse_x509_cert(&reloaded.cert_chain_der[0])?;
        verify_cert_signature(&parsed, &parsed)?;
        assert!(cert_matches_server_name(&parsed, "localhost"));
        assert!(cert_matches_server_name(&parsed, "LOCALHOST"));
        assert!(cert_matches_server_name(&parsed, "127.0.0.1"));
        assert!(!cert_matches_server_name(&parsed, "evil.example"));
        assert!(!cert_matches_server_name(&parsed, "10.0.0.1"));
        Ok(())
    }

    #[test]
    fn full_tls13_handshake_large_payload_and_close_notify() -> Result<(), TlsError> {
        let (server_cfg, cert_pem, _key_pem) =
            Tls13ServerConfig::generate_self_signed(&["localhost", "127.0.0.1"])?;
        let client_cfg =
            Tls13ClientConfig::from_ca_pem(cert_pem.as_bytes())?.with_server_name("localhost");
        let (client_io, server_io) = Pipe::pair();

        let payload = vec![0x5a_u8; 40_000];
        let payload_server = payload.clone();

        let handle = std::thread::spawn(move || -> Result<(), TlsError> {
            let mut server = Tls13Stream::accept(server_io, &server_cfg)?;
            assert_eq!(server.alpn(), Some(&b"http/1.1"[..]));
            assert_eq!(server.server_name(), Some("localhost"));
            let mut req = [0_u8; 4];
            server.read_exact(&mut req)?;
            assert_eq!(&req, b"PING");
            server.write_all(&payload_server)?;
            server.flush()?;
            server.shutdown()?;
            Ok(())
        });

        let mut client = Tls13ClientStream::connect(client_io, &client_cfg)?;
        assert_eq!(client.alpn(), Some(&b"http/1.1"[..]));
        client.write_all(b"PING")?;
        client.flush()?;
        let mut received = Vec::new();
        client.read_to_end(&mut received)?;
        assert_eq!(received, payload);

        match handle.join() {
            Ok(res) => res?,
            Err(_) => return Err(TlsError::Crypto("server test thread panicked")),
        }
        Ok(())
    }

    #[test]
    fn tls12_only_client_hello_is_rejected_with_protocol_version_alert() -> Result<(), TlsError> {
        let (server_cfg, _cert_pem, _key_pem) =
            Tls13ServerConfig::generate_self_signed(&["localhost"])?;
        let (mut client_io, server_io) = Pipe::pair();

        // Construct a minimal TLS 1.2 ClientHello without supported_versions.
        let mut body = Vec::new();
        body.extend_from_slice(&[0x03, 0x03]); // legacy_version TLS 1.2
        body.extend_from_slice(&[0x11_u8; 32]); // random
        body.push(0x00); // session_id len
        body.extend_from_slice(&[0x00, 0x02, 0xc0, 0x2f]); // TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256
        body.extend_from_slice(&[0x01, 0x00]); // null compression
        let mut raw = vec![handshake::HS_CLIENT_HELLO, 0, 0, body.len() as u8];
        raw.extend_from_slice(&body);
        let mut record = vec![CONTENT_HANDSHAKE, 0x03, 0x01, 0x00, raw.len() as u8];
        record.extend_from_slice(&raw);
        client_io.write_all(&record)?;

        let result = Tls13Stream::accept(server_io, &server_cfg);
        assert!(matches!(
            result,
            Err(TlsError::Alert(record::ALERT_PROTOCOL_VERSION, _))
        ));

        let mut alert_wire = [0_u8; 7];
        client_io.read_exact(&mut alert_wire)?;
        assert_eq!(
            alert_wire,
            [
                CONTENT_ALERT,
                0x03,
                0x03,
                0x00,
                0x02,
                ALERT_LEVEL_FATAL,
                record::ALERT_PROTOCOL_VERSION
            ]
        );
        Ok(())
    }

    #[test]
    fn wrong_trust_anchor_is_rejected_by_client() -> Result<(), TlsError> {
        let (server_cfg, _cert_pem, _key_pem) =
            Tls13ServerConfig::generate_self_signed(&["localhost"])?;
        let (_other_cfg, other_pem, _other_key) =
            Tls13ServerConfig::generate_self_signed(&["localhost"])?;
        let client_cfg =
            Tls13ClientConfig::from_ca_pem(other_pem.as_bytes())?.with_server_name("localhost");
        let (client_io, server_io) = Pipe::pair();

        let handle = std::thread::spawn(move || Tls13Stream::accept(server_io, &server_cfg));
        let client_res = Tls13ClientStream::connect(client_io, &client_cfg);
        assert!(matches!(
            client_res,
            Err(TlsError::Alert(ALERT_BAD_CERTIFICATE, _))
        ));
        assert!(handle.join().is_ok());
        Ok(())
    }
}
