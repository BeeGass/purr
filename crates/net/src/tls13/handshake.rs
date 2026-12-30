//! RFC 8446 §4 TLS 1.3 handshake framing, extension codecs, and client/server state machines.

use std::io::{Read, Write};
use std::net::IpAddr;

use super::crypto::{
    ed25519_sign, ed25519_verify, fill_random, p256_ecdh, p256_ecdsa_sign_der,
    p256_ecdsa_verify_der, p256_generate_private_key, p256_public_key, sha256, wipe_bytes,
    x25519_basepoint, x25519_scalarmult,
};
use super::record::{
    ALERT_BAD_CERTIFICATE, ALERT_CERTIFICATE_REQUIRED, ALERT_DECODE_ERROR, ALERT_DECRYPT_ERROR,
    ALERT_HANDSHAKE_FAILURE, ALERT_ILLEGAL_PARAMETER, ALERT_MISSING_EXTENSION,
    ALERT_NO_APPLICATION_PROTOCOL, ALERT_PROTOCOL_VERSION, ALERT_UNEXPECTED_MESSAGE,
    ALERT_UNSUPPORTED_CERTIFICATE, CONTENT_ALERT, CONTENT_CHANGE_CIPHER_SPEC, CONTENT_HANDSHAKE,
    LEGACY_RECORD_VERSION, MAX_PLAINTEXT_LEN, RecordLayer,
};
use super::rsa_pss::{rsa_pss_sign_sha256, rsa_pss_verify_sha256};
use super::schedule::{
    CipherSuite, DigestBuf, KeySchedule, Secret, Transcript, finished_verify_data, traffic_keys,
    verify_finished,
};
use super::{
    LeafPublicKey, MAX_TLS_PREALLOC, ServerSigningKey, Tls13ClientConfig, Tls13ServerConfig,
    TlsError, cert_matches_server_name, parse_x509_cert, verify_certificate_chain,
    verify_client_certificate_chain,
};

/// Handshake message type: `client_hello`.
pub(crate) const HS_CLIENT_HELLO: u8 = 1;
/// Handshake message type: `server_hello`.
pub(crate) const HS_SERVER_HELLO: u8 = 2;
/// Handshake message type: `new_session_ticket`.
pub(crate) const HS_NEW_SESSION_TICKET: u8 = 4;
/// Handshake message type: `encrypted_extensions`.
pub(crate) const HS_ENCRYPTED_EXTENSIONS: u8 = 8;
/// Handshake message type: `certificate`.
pub(crate) const HS_CERTIFICATE: u8 = 11;
/// Handshake message type: `certificate_request`.
pub(crate) const HS_CERTIFICATE_REQUEST: u8 = 13;
/// Handshake message type: `certificate_verify`.
pub(crate) const HS_CERTIFICATE_VERIFY: u8 = 15;
/// Handshake message type: `finished`.
pub(crate) const HS_FINISHED: u8 = 20;
/// Handshake message type: `key_update`.
pub(crate) const HS_KEY_UPDATE: u8 = 24;

/// Extension: `server_name` (RFC 6066).
const EXT_SERVER_NAME: u16 = 0x0000;
/// Extension: `supported_groups` (RFC 8446 §4.2.7).
const EXT_SUPPORTED_GROUPS: u16 = 0x000a;
/// Extension: `signature_algorithms` (RFC 8446 §4.2.3).
const EXT_SIGNATURE_ALGORITHMS: u16 = 0x000d;
/// Extension: `application_layer_protocol_negotiation` (RFC 7301).
const EXT_ALPN: u16 = 0x0010;
/// Extension: `supported_versions` (RFC 8446 §4.2.1).
const EXT_SUPPORTED_VERSIONS: u16 = 0x002b;
/// Extension: `key_share` (RFC 8446 §4.2.8).
const EXT_KEY_SHARE: u16 = 0x0033;

/// Named group: `secp256r1` (`P-256`).
const GROUP_SECP256R1: u16 = 0x0017;
/// Named group: `x25519`.
const GROUP_X25519: u16 = 0x001d;

/// Signature scheme: `ecdsa_secp256r1_sha256`.
pub(crate) const SIG_ECDSA_SECP256R1_SHA256: u16 = 0x0403;
/// Signature scheme: `rsa_pss_rsae_sha256`.
pub(crate) const SIG_RSA_PSS_RSAE_SHA256: u16 = 0x0804;
/// Signature scheme: `ed25519`.
pub(crate) const SIG_ED25519: u16 = 0x0807;

/// TLS 1.3 protocol version identifier.
const TLS_1_3_VERSION: u16 = 0x0304;

/// ALPN protocol name advertised and negotiated for REST HTTP/1.1.
const HTTP_1_1_ALPN: &[u8] = b"http/1.1";

/// Maximum single handshake message size (64 KiB).
pub(crate) const MAX_HANDSHAKE_MSG_LEN: usize = 65_536;
/// Maximum buffered handshake bytes across fragmented records.
const MAX_HANDSHAKE_BUF_LEN: usize = 131_072;

/// Context string prefix for server `CertificateVerify` (RFC 8446 §4.4.3).
const SERVER_CERT_VERIFY_CONTEXT: &[u8] = b"TLS 1.3, server CertificateVerify\0";
/// Context string prefix for client `CertificateVerify` (RFC 8446 §4.4.3).
const CLIENT_CERT_VERIFY_CONTEXT: &[u8] = b"TLS 1.3, client CertificateVerify\0";

/// Result of a completed TLS 1.3 handshake.
pub(crate) struct HandshakeOutcome {
    pub(crate) suite: CipherSuite,
    pub(crate) alpn: Option<Vec<u8>>,
    pub(crate) server_name: Option<String>,
    pub(crate) read_secret: Secret,
    pub(crate) write_secret: Secret,
}

/// Bounded big-endian parser over a slice.
struct WireReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> WireReader<'a> {
    const fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    const fn is_empty(&self) -> bool {
        self.pos == self.data.len()
    }

    fn read_u8(&mut self) -> Result<u8, TlsError> {
        let &byte = self.data.get(self.pos).ok_or(TlsError::Alert(
            ALERT_DECODE_ERROR,
            "unexpected end of field",
        ))?;
        self.pos += 1;
        Ok(byte)
    }

    fn read_u16(&mut self) -> Result<u16, TlsError> {
        let bytes = self.read_bytes(2)?;
        Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
    }

    fn read_u24(&mut self) -> Result<usize, TlsError> {
        let bytes = self.read_bytes(3)?;
        Ok(usize::from(bytes[0]) << 16 | usize::from(bytes[1]) << 8 | usize::from(bytes[2]))
    }

    fn read_bytes(&mut self, len: usize) -> Result<&'a [u8], TlsError> {
        let end = self
            .pos
            .checked_add(len)
            .filter(|&end| end <= self.data.len())
            .ok_or(TlsError::Alert(ALERT_DECODE_ERROR, "truncated TLS message"))?;
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_vec_u8(&mut self) -> Result<&'a [u8], TlsError> {
        let len = usize::from(self.read_u8()?);
        self.read_bytes(len)
    }

    fn read_vec_u16(&mut self) -> Result<&'a [u8], TlsError> {
        let len = usize::from(self.read_u16()?);
        self.read_bytes(len)
    }

    fn read_vec_u24(&mut self) -> Result<&'a [u8], TlsError> {
        let len = self.read_u24()?;
        self.read_bytes(len)
    }
}

/// Reassembles fragmented or coalesced handshake messages within one encryption level.
#[derive(Debug, Default)]
pub(crate) struct HandshakeReader {
    buf: Vec<u8>,
}

impl HandshakeReader {
    pub(crate) const fn new() -> Self {
        Self { buf: Vec::new() }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Feed already-decrypted handshake payload bytes into the reassembly buffer.
    pub(crate) fn push_bytes(&mut self, bytes: &[u8]) -> Result<(), TlsError> {
        if self.buf.len().saturating_add(bytes.len()) > MAX_HANDSHAKE_BUF_LEN {
            return Err(TlsError::Alert(
                ALERT_DECODE_ERROR,
                "handshake reassembly buffer exceeded limit",
            ));
        }
        self.buf.extend_from_slice(bytes);
        Ok(())
    }

    /// Try to extract one complete handshake message from buffered bytes without reading I/O.
    pub(crate) fn try_pop(&mut self) -> Result<Option<(u8, Vec<u8>)>, TlsError> {
        if self.buf.len() < 4 {
            return Ok(None);
        }
        let msg_type = self.buf[0];
        let body_len = usize::from(self.buf[1]) << 16
            | usize::from(self.buf[2]) << 8
            | usize::from(self.buf[3]);
        if body_len > MAX_HANDSHAKE_MSG_LEN {
            return Err(TlsError::Alert(
                ALERT_DECODE_ERROR,
                "handshake message exceeds maximum size",
            ));
        }
        let total = 4 + body_len;
        if self.buf.len() < total {
            return Ok(None);
        }
        let raw: Vec<u8> = self.buf.drain(..total).collect();
        Ok(Some((msg_type, raw)))
    }

    /// Read records until a full handshake message is available.
    pub(crate) fn read_message<R: Read>(
        &mut self,
        io: &mut R,
        records: &mut RecordLayer,
        allow_ccs: bool,
        allow_legacy_ch: bool,
    ) -> Result<(u8, Vec<u8>), TlsError> {
        loop {
            if let Some(msg) = self.try_pop()? {
                return Ok(msg);
            }
            let (ty, payload) = records.read_record(io, allow_ccs, allow_legacy_ch)?;
            match ty {
                CONTENT_CHANGE_CIPHER_SPEC if allow_ccs => {}
                CONTENT_ALERT => {
                    return Err(parse_peer_alert(&payload));
                }
                CONTENT_HANDSHAKE => {
                    self.push_bytes(&payload)?;
                }
                _ => {
                    return Err(TlsError::Alert(
                        ALERT_UNEXPECTED_MESSAGE,
                        "expected handshake record",
                    ));
                }
            }
        }
    }
}

/// Convert a two-byte alert payload into a [`TlsError`].
pub(crate) fn parse_peer_alert(payload: &[u8]) -> TlsError {
    if let [level, description] = *payload {
        TlsError::PeerAlert { level, description }
    } else {
        TlsError::Alert(ALERT_DECODE_ERROR, "malformed TLS alert record")
    }
}

/// Encode and write one handshake message (fragmenting at `MAX_PLAINTEXT_LEN`) and update `transcript`.
fn write_handshake<W: Write>(
    io: &mut W,
    records: &mut RecordLayer,
    transcript: &mut Transcript,
    msg_type: u8,
    body: &[u8],
) -> Result<(), TlsError> {
    if body.len() > MAX_HANDSHAKE_MSG_LEN {
        return Err(TlsError::Alert(
            ALERT_DECODE_ERROR,
            "outgoing handshake message exceeds maximum size",
        ));
    }
    let len = body.len();
    let mut raw = Vec::with_capacity((4 + len).min(MAX_TLS_PREALLOC));
    raw.push(msg_type);
    raw.push(((len >> 16) & 0xff) as u8);
    raw.push(((len >> 8) & 0xff) as u8);
    raw.push((len & 0xff) as u8);
    raw.extend_from_slice(body);
    transcript.update(&raw);
    for chunk in raw.chunks(MAX_PLAINTEXT_LEN) {
        records.write_record(io, CONTENT_HANDSHAKE, chunk)?;
    }
    Ok(())
}

/// Append a `(u16 ext_type, u16 ext_len, ext_data)` extension entry.
fn push_ext(out: &mut Vec<u8>, ext_type: u16, data: &[u8]) -> Result<(), TlsError> {
    let ext_len = u16::try_from(data.len())
        .map_err(|_| TlsError::Alert(ALERT_DECODE_ERROR, "ext too big"))?;
    out.extend_from_slice(&ext_type.to_be_bytes());
    out.extend_from_slice(&ext_len.to_be_bytes());
    out.extend_from_slice(data);
    Ok(())
}

/// Whether a `ClientHello` offered the ALPN extension.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AlpnOffer {
    Absent,
    Present,
}

/// TLS version negotiation state extracted from `ClientHello.supported_versions`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VersionOffer {
    Missing,
    LegacyOnly,
    Tls13,
}

/// Zeroizing ephemeral X25519 private scalar.
struct EphemeralX25519([u8; 32]);

impl Drop for EphemeralX25519 {
    fn drop(&mut self) {
        wipe_bytes(&mut self.0);
    }
}

/// Parsed fields of a TLS 1.3 `ClientHello`.
struct ParsedClientHello {
    legacy_session_id: Vec<u8>,
    cipher_suites: Vec<u16>,
    key_shares: Vec<(u16, Vec<u8>)>,
    signature_algorithms: Vec<u16>,
    alpn_protocols: Vec<Vec<u8>>,
    alpn_offer: AlpnOffer,
    server_name: Option<String>,
    version_offer: VersionOffer,
}

fn parse_client_hello(body: &[u8]) -> Result<ParsedClientHello, TlsError> {
    let mut r = WireReader::new(body);
    let legacy_version = r.read_bytes(2)?;
    let _client_random = r.read_bytes(32)?;
    let legacy_session_id = r.read_vec_u8()?.to_vec();
    if legacy_session_id.len() > 32 {
        return Err(TlsError::Alert(
            ALERT_ILLEGAL_PARAMETER,
            "ClientHello legacy_session_id exceeds 32 bytes",
        ));
    }

    let cs_bytes = r.read_vec_u16()?;
    if cs_bytes.is_empty() || cs_bytes.len() % 2 != 0 {
        return Err(TlsError::Alert(
            ALERT_DECODE_ERROR,
            "invalid ClientHello cipher_suites length",
        ));
    }
    let mut cipher_suites = Vec::with_capacity((cs_bytes.len() / 2).min(256));
    let mut cs_reader = WireReader::new(cs_bytes);
    while !cs_reader.is_empty() {
        cipher_suites.push(cs_reader.read_u16()?);
    }

    let comp_methods = r.read_vec_u8()?;
    if comp_methods.is_empty() || !comp_methods.contains(&0x00) {
        return Err(TlsError::Alert(
            ALERT_ILLEGAL_PARAMETER,
            "ClientHello missing null compression method",
        ));
    }

    let mut out = ParsedClientHello {
        legacy_session_id,
        cipher_suites,
        key_shares: Vec::new(),
        signature_algorithms: Vec::new(),
        alpn_protocols: Vec::new(),
        alpn_offer: AlpnOffer::Absent,
        server_name: None,
        version_offer: VersionOffer::Missing,
    };

    // Legacy TLS 1.2 or earlier clients may omit extensions altogether.
    if r.is_empty() {
        return Err(TlsError::Alert(
            ALERT_PROTOCOL_VERSION,
            "TLS 1.3 supported_versions extension missing",
        ));
    }

    let exts_bytes = r.read_vec_u16()?;
    if !r.is_empty() {
        return Err(TlsError::Alert(
            ALERT_DECODE_ERROR,
            "trailing bytes after ClientHello extensions",
        ));
    }

    let mut er = WireReader::new(exts_bytes);
    let mut seen_exts = Vec::new();
    while !er.is_empty() {
        let ext_type = er.read_u16()?;
        let ext_data = er.read_vec_u16()?;
        if seen_exts.contains(&ext_type) {
            return Err(TlsError::Alert(
                ALERT_ILLEGAL_PARAMETER,
                "duplicate extension in ClientHello",
            ));
        }
        seen_exts.push(ext_type);

        match ext_type {
            EXT_SUPPORTED_VERSIONS => {
                out.version_offer = VersionOffer::LegacyOnly;
                let mut vr = WireReader::new(ext_data);
                let versions = vr.read_vec_u8()?;
                if !vr.is_empty() || versions.is_empty() || versions.len() % 2 != 0 {
                    return Err(TlsError::Alert(
                        ALERT_DECODE_ERROR,
                        "malformed supported_versions extension",
                    ));
                }
                let mut list = WireReader::new(versions);
                while !list.is_empty() {
                    if list.read_u16()? == TLS_1_3_VERSION {
                        out.version_offer = VersionOffer::Tls13;
                    }
                }
            }
            EXT_KEY_SHARE => {
                let mut kr = WireReader::new(ext_data);
                let shares = kr.read_vec_u16()?;
                if !kr.is_empty() {
                    return Err(TlsError::Alert(
                        ALERT_DECODE_ERROR,
                        "trailing bytes in key_share extension",
                    ));
                }
                let mut list = WireReader::new(shares);
                while !list.is_empty() {
                    let group = list.read_u16()?;
                    let key_exchange = list.read_vec_u16()?;
                    if key_exchange.is_empty() {
                        return Err(TlsError::Alert(ALERT_DECODE_ERROR, "empty key_share entry"));
                    }
                    if out.key_shares.len() < 32 {
                        out.key_shares.push((group, key_exchange.to_vec()));
                    }
                }
            }
            EXT_SIGNATURE_ALGORITHMS => {
                let mut sr = WireReader::new(ext_data);
                let algs = sr.read_vec_u16()?;
                if !sr.is_empty() || algs.is_empty() || algs.len() % 2 != 0 {
                    return Err(TlsError::Alert(
                        ALERT_DECODE_ERROR,
                        "malformed signature_algorithms extension",
                    ));
                }
                let mut list = WireReader::new(algs);
                while !list.is_empty() && out.signature_algorithms.len() < 64 {
                    out.signature_algorithms.push(list.read_u16()?);
                }
            }
            EXT_ALPN => {
                out.alpn_offer = AlpnOffer::Present;
                let mut ar = WireReader::new(ext_data);
                let list_bytes = ar.read_vec_u16()?;
                if !ar.is_empty() || list_bytes.is_empty() {
                    return Err(TlsError::Alert(
                        ALERT_DECODE_ERROR,
                        "malformed ALPN extension",
                    ));
                }
                let mut list = WireReader::new(list_bytes);
                while !list.is_empty() {
                    let proto = list.read_vec_u8()?;
                    if proto.is_empty() {
                        return Err(TlsError::Alert(
                            ALERT_DECODE_ERROR,
                            "empty ALPN protocol name",
                        ));
                    }
                    if out.alpn_protocols.len() < 16 {
                        out.alpn_protocols.push(proto.to_vec());
                    }
                }
            }
            EXT_SERVER_NAME => {
                let mut nr = WireReader::new(ext_data);
                let list_bytes = nr.read_vec_u16()?;
                if !nr.is_empty() || list_bytes.is_empty() {
                    return Err(TlsError::Alert(
                        ALERT_DECODE_ERROR,
                        "malformed server_name extension",
                    ));
                }
                let mut list = WireReader::new(list_bytes);
                while !list.is_empty() {
                    let name_type = list.read_u8()?;
                    let name_bytes = list.read_vec_u16()?;
                    if name_type == 0 {
                        if out.server_name.is_some() || name_bytes.is_empty() {
                            return Err(TlsError::Alert(
                                ALERT_ILLEGAL_PARAMETER,
                                "invalid or duplicate SNI host_name",
                            ));
                        }
                        let name = std::str::from_utf8(name_bytes).map_err(|_| {
                            TlsError::Alert(ALERT_DECODE_ERROR, "SNI host_name is not UTF-8")
                        })?;
                        out.server_name = Some(name.to_owned());
                    }
                }
            }
            _ => {} // exhaustive-ok: ignore unrecognized ClientHello extensions per RFC 8446 §4.2
        }
    }

    if out.version_offer != VersionOffer::Tls13 {
        return Err(TlsError::Alert(
            ALERT_PROTOCOL_VERSION,
            "client does not offer TLS 1.3",
        ));
    }
    if legacy_version != LEGACY_RECORD_VERSION {
        return Err(TlsError::Alert(
            ALERT_PROTOCOL_VERSION,
            "TLS 1.3 ClientHello legacy_version must be 0x0303",
        ));
    }
    Ok(out)
}

/// Build the signed input for `CertificateVerify` (RFC 8446 §4.4.3).
fn build_cert_verify_input(context: &[u8], transcript_hash: &DigestBuf) -> Vec<u8> {
    let hash_bytes = transcript_hash.as_bytes();
    let mut input =
        Vec::with_capacity((64 + context.len() + hash_bytes.len()).min(MAX_TLS_PREALLOC));
    input.resize(64, 0x20);
    input.extend_from_slice(context);
    input.extend_from_slice(hash_bytes);
    input
}

/// Encode and write a TLS 1.3 `Certificate` message with `context` and `chain`.
fn write_certificate_message<W: Write>(
    io: &mut W,
    records: &mut RecordLayer,
    transcript: &mut Transcript,
    context: &[u8],
    chain: &[Vec<u8>],
) -> Result<(), TlsError> {
    let ctx_len = u8::try_from(context.len())
        .map_err(|_| TlsError::Crypto("certificate_request_context exceeds u8"))?;
    let mut cert_list = Vec::new();
    for der in chain {
        let len = der.len();
        cert_list.push(((len >> 16) & 0xff) as u8);
        cert_list.push(((len >> 8) & 0xff) as u8);
        cert_list.push((len & 0xff) as u8);
        cert_list.extend_from_slice(der);
        cert_list.extend_from_slice(&[0x00, 0x00]); // per-certificate extensions
    }
    let mut cert_body =
        Vec::with_capacity((1 + context.len() + 3 + cert_list.len()).min(MAX_TLS_PREALLOC));
    cert_body.push(ctx_len);
    cert_body.extend_from_slice(context);
    let total = cert_list.len();
    cert_body.push(((total >> 16) & 0xff) as u8);
    cert_body.push(((total >> 8) & 0xff) as u8);
    cert_body.push((total & 0xff) as u8);
    cert_body.extend_from_slice(&cert_list);
    write_handshake(io, records, transcript, HS_CERTIFICATE, &cert_body)
}

/// Verify a `CertificateVerify` signature against a leaf certificate public key.
fn verify_cert_verify_signature(
    public_key: &LeafPublicKey,
    scheme: u16,
    cv_input: &[u8],
    sig: &[u8],
    scheme_mismatch_alert: u8,
) -> Result<(), TlsError> {
    match (public_key, scheme) {
        (LeafPublicKey::EcdsaP256(pub_bytes), SIG_ECDSA_SECP256R1_SHA256) => {
            let digest = sha256(cv_input);
            p256_ecdsa_verify_der(pub_bytes, &digest, sig)
        }
        (LeafPublicKey::Ed25519(pub_bytes), SIG_ED25519) => {
            ed25519_verify(pub_bytes, cv_input, sig)
        }
        (LeafPublicKey::Rsa(pub_key), SIG_RSA_PSS_RSAE_SHA256) => {
            rsa_pss_verify_sha256(pub_key, cv_input, sig)
        }
        _ => Err(TlsError::Alert(
            scheme_mismatch_alert,
            "CertificateVerify scheme does not match leaf public key",
        )),
    }
}

/// Select the preferred shared ECDHE key share and compute the shared secret.
fn negotiate_key_share(shares: &[(u16, Vec<u8>)]) -> Result<(u16, Vec<u8>, Secret), TlsError> {
    let chosen = [GROUP_X25519, GROUP_SECP256R1]
        .into_iter()
        .find_map(|group| {
            shares
                .iter()
                .find(|(g, _)| *g == group)
                .map(|(_, bytes)| (group, bytes.as_slice()))
        })
        .ok_or(TlsError::Alert(
            ALERT_HANDSHAKE_FAILURE,
            "no mutually supported TLS 1.3 key_share group",
        ))?;

    let (group, peer_bytes) = chosen;
    match group {
        GROUP_X25519 => {
            let peer_key: &[u8; 32] = peer_bytes.try_into().map_err(|_| {
                TlsError::Alert(
                    ALERT_ILLEGAL_PARAMETER,
                    "invalid peer X25519 public key length",
                )
            })?;
            let mut priv_bytes = [0_u8; 32];
            fill_random(&mut priv_bytes)?;
            let server_pub = x25519_basepoint(&priv_bytes).to_vec();
            let shared_res = x25519_scalarmult(&priv_bytes, peer_key);
            wipe_bytes(&mut priv_bytes);
            let shared = shared_res?;
            Ok((group, server_pub, Secret::from_sha256(shared)))
        }
        GROUP_SECP256R1 => {
            if peer_bytes.len() != 65 || peer_bytes[0] != 0x04 {
                return Err(TlsError::Alert(
                    ALERT_ILLEGAL_PARAMETER,
                    "invalid peer P-256 public key encoding",
                ));
            }
            let mut priv_bytes = p256_generate_private_key()?;
            let pub_res = p256_public_key(&priv_bytes);
            let shared_res = p256_ecdh(&priv_bytes, peer_bytes);
            wipe_bytes(&mut priv_bytes);
            let server_pub = pub_res?.to_vec();
            let shared = shared_res?;
            Ok((group, server_pub, Secret::from_sha256(shared)))
        }
        _ => Err(TlsError::Alert(
            ALERT_HANDSHAKE_FAILURE,
            "unsupported key_share group",
        )),
    }
}

/// Run the server side of the RFC 8446 TLS 1.3 handshake.
pub(crate) fn server_handshake<S: Read + Write>(
    io: &mut S,
    records: &mut RecordLayer,
    config: &Tls13ServerConfig,
) -> Result<HandshakeOutcome, TlsError> {
    let mut hs_reader = HandshakeReader::new();
    let mut transcript = Transcript::new();

    let (msg_type, ch_raw) = hs_reader.read_message(io, records, false, true)?;
    if msg_type != HS_CLIENT_HELLO || !hs_reader.is_empty() {
        return Err(TlsError::Alert(
            ALERT_UNEXPECTED_MESSAGE,
            "expected standalone ClientHello",
        ));
    }
    let ch = parse_client_hello(&ch_raw[4..])?;

    let suite = CipherSuite::PREFERRED
        .into_iter()
        .find(|s| ch.cipher_suites.contains(&s.wire_id()))
        .ok_or(TlsError::Alert(
            ALERT_HANDSHAKE_FAILURE,
            "no mutually supported TLS 1.3 cipher suite",
        ))?;
    let hash_alg = suite.hash_alg();
    let hash_len = hash_alg.len();
    let schedule = KeySchedule::new(hash_alg)?;

    let sig_scheme = config.signing_key.scheme();
    if !ch.signature_algorithms.contains(&sig_scheme) {
        return Err(TlsError::Alert(
            ALERT_HANDSHAKE_FAILURE,
            "client does not support server certificate signature scheme",
        ));
    }

    let selected_alpn = match ch.alpn_offer {
        AlpnOffer::Present => {
            if ch.alpn_protocols.iter().any(|p| p == HTTP_1_1_ALPN) {
                Some(HTTP_1_1_ALPN.to_vec())
            } else {
                return Err(TlsError::Alert(
                    ALERT_NO_APPLICATION_PROTOCOL,
                    "client ALPN does not offer http/1.1",
                ));
            }
        }
        AlpnOffer::Absent => None,
    };

    let (group, server_pub, shared_secret) = negotiate_key_share(&ch.key_shares)?;
    transcript.update(&ch_raw);

    // ServerHello (plaintext).
    let mut server_random = [0_u8; 32];
    fill_random(&mut server_random)?;
    let mut sh_exts = Vec::with_capacity((16 + server_pub.len()).min(MAX_TLS_PREALLOC));
    push_ext(
        &mut sh_exts,
        EXT_SUPPORTED_VERSIONS,
        &TLS_1_3_VERSION.to_be_bytes(),
    )?;
    let mut ks_data = Vec::with_capacity((4 + server_pub.len()).min(MAX_TLS_PREALLOC));
    ks_data.extend_from_slice(&group.to_be_bytes());
    let pub_len = u16::try_from(server_pub.len())
        .map_err(|_| TlsError::Crypto("server key_share length exceeds u16"))?;
    ks_data.extend_from_slice(&pub_len.to_be_bytes());
    ks_data.extend_from_slice(&server_pub);
    push_ext(&mut sh_exts, EXT_KEY_SHARE, &ks_data)?;

    let mut sh_body =
        Vec::with_capacity((40 + ch.legacy_session_id.len() + sh_exts.len()).min(MAX_TLS_PREALLOC));
    sh_body.extend_from_slice(&LEGACY_RECORD_VERSION);
    sh_body.extend_from_slice(&server_random);
    sh_body.push(ch.legacy_session_id.len() as u8);
    sh_body.extend_from_slice(&ch.legacy_session_id);
    sh_body.extend_from_slice(&suite.wire_id().to_be_bytes());
    sh_body.push(0x00); // legacy_compression_method
    let sh_exts_len = u16::try_from(sh_exts.len())
        .map_err(|_| TlsError::Crypto("ServerHello extensions exceed u16"))?;
    sh_body.extend_from_slice(&sh_exts_len.to_be_bytes());
    sh_body.extend_from_slice(&sh_exts);

    write_handshake(io, records, &mut transcript, HS_SERVER_HELLO, &sh_body)?;
    RecordLayer::write_ccs(io)?;

    // Switch to handshake traffic keys.
    let ch_sh_hash = transcript.current_hash(hash_alg);
    let hs_secrets = schedule.derive_handshake_secrets(shared_secret.as_bytes(), &ch_sh_hash)?;
    drop(shared_secret);
    let client_hs_keys = traffic_keys(&hs_secrets.client_hs_traffic, suite)?;
    let server_hs_keys = traffic_keys(&hs_secrets.server_hs_traffic, suite)?;
    records.set_read_keys(&client_hs_keys)?;
    records.set_write_keys(&server_hs_keys)?;

    // EncryptedExtensions.
    let mut ee_exts = Vec::with_capacity(16_usize.min(MAX_TLS_PREALLOC));
    if let Some(proto) = &selected_alpn {
        let mut alpn_data = Vec::with_capacity((3 + proto.len()).min(MAX_TLS_PREALLOC));
        let list_len = u16::try_from(1 + proto.len())
            .map_err(|_| TlsError::Crypto("ALPN list length exceeds u16"))?;
        alpn_data.extend_from_slice(&list_len.to_be_bytes());
        alpn_data.push(proto.len() as u8);
        alpn_data.extend_from_slice(proto);
        push_ext(&mut ee_exts, EXT_ALPN, &alpn_data)?;
    }
    let mut ee_body = Vec::with_capacity((2 + ee_exts.len()).min(MAX_TLS_PREALLOC));
    let ee_len = u16::try_from(ee_exts.len())
        .map_err(|_| TlsError::Crypto("EncryptedExtensions length exceeds u16"))?;
    ee_body.extend_from_slice(&ee_len.to_be_bytes());
    ee_body.extend_from_slice(&ee_exts);
    write_handshake(
        io,
        records,
        &mut transcript,
        HS_ENCRYPTED_EXTENSIONS,
        &ee_body,
    )?;

    // Optional CertificateRequest for mutual TLS (RFC 8446 §4.3.2).
    if config.client_ca_der.is_some() {
        let mut cr_sig_algs = Vec::with_capacity(8);
        cr_sig_algs.extend_from_slice(&6_u16.to_be_bytes());
        cr_sig_algs.extend_from_slice(&SIG_ECDSA_SECP256R1_SHA256.to_be_bytes());
        cr_sig_algs.extend_from_slice(&SIG_ED25519.to_be_bytes());
        cr_sig_algs.extend_from_slice(&SIG_RSA_PSS_RSAE_SHA256.to_be_bytes());
        let mut cr_exts = Vec::with_capacity(12);
        push_ext(&mut cr_exts, EXT_SIGNATURE_ALGORITHMS, &cr_sig_algs)?;
        let mut cr_body = Vec::with_capacity((3 + cr_exts.len()).min(MAX_TLS_PREALLOC));
        cr_body.push(0x00); // empty certificate_request_context
        let cr_exts_len = u16::try_from(cr_exts.len())
            .map_err(|_| TlsError::Crypto("CertificateRequest extensions exceed u16"))?;
        cr_body.extend_from_slice(&cr_exts_len.to_be_bytes());
        cr_body.extend_from_slice(&cr_exts);
        write_handshake(
            io,
            records,
            &mut transcript,
            HS_CERTIFICATE_REQUEST,
            &cr_body,
        )?;
    }

    // Certificate.
    write_certificate_message(io, records, &mut transcript, &[], &config.cert_chain_der)?;

    // CertificateVerify.
    let cv_input = build_cert_verify_input(
        SERVER_CERT_VERIFY_CONTEXT,
        &transcript.current_hash(hash_alg),
    );
    let signature = sign_message(&config.signing_key, &cv_input)?;
    let sig_len = u16::try_from(signature.len())
        .map_err(|_| TlsError::Crypto("signature length exceeds u16"))?;
    let mut cv_body = Vec::with_capacity((4 + signature.len()).min(MAX_TLS_PREALLOC));
    cv_body.extend_from_slice(&sig_scheme.to_be_bytes());
    cv_body.extend_from_slice(&sig_len.to_be_bytes());
    cv_body.extend_from_slice(&signature);
    write_handshake(
        io,
        records,
        &mut transcript,
        HS_CERTIFICATE_VERIFY,
        &cv_body,
    )?;

    // Server Finished.
    let server_verify = finished_verify_data(
        &hs_secrets.server_hs_traffic,
        &transcript.current_hash(hash_alg),
    )?;
    write_handshake(
        io,
        records,
        &mut transcript,
        HS_FINISHED,
        server_verify.as_bytes(),
    )?;
    io.flush()?;

    // Application traffic secrets use the transcript hash through server Finished.
    let ap_secrets = hs_secrets.derive_application_secrets(&transcript.current_hash(hash_alg))?;

    // Optional mTLS client Certificate + CertificateVerify (RFC 8446 §4.4.2-4.4.3).
    if let Some(client_ca_der) = &config.client_ca_der {
        let (cc_type, cc_raw) = hs_reader.read_message(io, records, true, false)?;
        if cc_type != HS_CERTIFICATE {
            return Err(TlsError::Alert(
                ALERT_UNEXPECTED_MESSAGE,
                "expected client Certificate message",
            ));
        }
        let client_chain = parse_certificate_message(&cc_raw[4..], &[], true)?;
        if client_chain.is_empty() {
            return Err(TlsError::Alert(
                ALERT_CERTIFICATE_REQUIRED,
                "client certificate required",
            ));
        }
        verify_client_certificate_chain(&client_chain, client_ca_der)?;
        let client_leaf = parse_x509_cert(&client_chain[0])?;
        transcript.update(&cc_raw);

        let (ccv_type, ccv_raw) = hs_reader.read_message(io, records, true, false)?;
        if ccv_type != HS_CERTIFICATE_VERIFY {
            return Err(TlsError::Alert(
                ALERT_UNEXPECTED_MESSAGE,
                "expected client CertificateVerify message",
            ));
        }
        let mut ccv_reader = WireReader::new(&ccv_raw[4..]);
        let ccv_scheme = ccv_reader.read_u16()?;
        let ccv_sig = ccv_reader.read_vec_u16()?;
        if !ccv_reader.is_empty() {
            return Err(TlsError::Alert(
                ALERT_DECODE_ERROR,
                "trailing bytes in client CertificateVerify",
            ));
        }
        let client_cv_input = build_cert_verify_input(
            CLIENT_CERT_VERIFY_CONTEXT,
            &transcript.current_hash(hash_alg),
        );
        verify_cert_verify_signature(
            &client_leaf.public_key,
            ccv_scheme,
            &client_cv_input,
            ccv_sig,
            ALERT_DECRYPT_ERROR,
        )?;
        transcript.update(&ccv_raw);
    }

    // Client Finished (middlebox CCS allowed until client switches to application keys).
    let (fin_type, fin_raw) = hs_reader.read_message(io, records, true, false)?;
    if fin_type != HS_FINISHED || !hs_reader.is_empty() || fin_raw.len() != 4 + hash_len {
        return Err(TlsError::Alert(
            ALERT_UNEXPECTED_MESSAGE,
            "expected standalone client Finished",
        ));
    }
    verify_finished(
        &hs_secrets.client_hs_traffic,
        &transcript.current_hash(hash_alg),
        &fin_raw[4..],
    )?;

    // Transition both directions to application traffic keys.
    let client_ap_keys = traffic_keys(&ap_secrets.client_ap_traffic, suite)?;
    let server_ap_keys = traffic_keys(&ap_secrets.server_ap_traffic, suite)?;
    records.set_read_keys(&client_ap_keys)?;
    records.set_write_keys(&server_ap_keys)?;

    Ok(HandshakeOutcome {
        suite,
        alpn: selected_alpn,
        server_name: ch.server_name,
        read_secret: ap_secrets.client_ap_traffic,
        write_secret: ap_secrets.server_ap_traffic,
    })
}

fn sign_message(key: &ServerSigningKey, message: &[u8]) -> Result<Vec<u8>, TlsError> {
    match key {
        ServerSigningKey::EcdsaP256(private_scalar) => {
            let digest = sha256(message);
            p256_ecdsa_sign_der(private_scalar, &digest)
        }
        ServerSigningKey::Ed25519(seed) => Ok(ed25519_sign(seed, message).to_vec()),
        ServerSigningKey::Rsa(rsa_key) => rsa_pss_sign_sha256(rsa_key, message),
    }
}

struct ParsedServerHello {
    legacy_session_id_echo: Vec<u8>,
    suite: CipherSuite,
    key_share_group: u16,
    key_share_bytes: Vec<u8>,
}

fn parse_server_hello(body: &[u8]) -> Result<ParsedServerHello, TlsError> {
    let mut r = WireReader::new(body);
    let legacy_version = r.read_bytes(2)?;
    if legacy_version != LEGACY_RECORD_VERSION {
        return Err(TlsError::Alert(
            ALERT_PROTOCOL_VERSION,
            "ServerHello legacy_version must be 0x0303",
        ));
    }
    let _server_random = r.read_bytes(32)?;
    let legacy_session_id_echo = r.read_vec_u8()?.to_vec();
    let suite_id = r.read_u16()?;
    let suite = CipherSuite::from_wire_id(suite_id).ok_or(TlsError::Alert(
        ALERT_ILLEGAL_PARAMETER,
        "server chose unsupported cipher suite",
    ))?;
    if r.read_u8()? != 0x00 {
        return Err(TlsError::Alert(
            ALERT_ILLEGAL_PARAMETER,
            "ServerHello legacy_compression_method must be 0",
        ));
    }
    let exts_bytes = r.read_vec_u16()?;
    if !r.is_empty() {
        return Err(TlsError::Alert(
            ALERT_DECODE_ERROR,
            "trailing bytes after ServerHello extensions",
        ));
    }

    let mut er = WireReader::new(exts_bytes);
    let mut seen_exts = Vec::new();
    let mut negotiated_version = None;
    let mut key_share = None;
    while !er.is_empty() {
        let ext_type = er.read_u16()?;
        let ext_data = er.read_vec_u16()?;
        if seen_exts.contains(&ext_type) {
            return Err(TlsError::Alert(
                ALERT_ILLEGAL_PARAMETER,
                "duplicate extension in ServerHello",
            ));
        }
        seen_exts.push(ext_type);
        match ext_type {
            EXT_SUPPORTED_VERSIONS => {
                let mut vr = WireReader::new(ext_data);
                let version = vr.read_u16()?;
                if !vr.is_empty() {
                    return Err(TlsError::Alert(
                        ALERT_DECODE_ERROR,
                        "malformed ServerHello supported_versions",
                    ));
                }
                negotiated_version = Some(version);
            }
            EXT_KEY_SHARE => {
                let mut kr = WireReader::new(ext_data);
                let group = kr.read_u16()?;
                let bytes = kr.read_vec_u16()?;
                if !kr.is_empty() || bytes.is_empty() {
                    return Err(TlsError::Alert(
                        ALERT_DECODE_ERROR,
                        "malformed ServerHello key_share",
                    ));
                }
                key_share = Some((group, bytes.to_vec()));
            }
            _ => {} // exhaustive-ok: ignore non-essential ServerHello extensions
        }
    }

    if negotiated_version != Some(TLS_1_3_VERSION) {
        return Err(TlsError::Alert(
            ALERT_PROTOCOL_VERSION,
            "server did not negotiate TLS 1.3",
        ));
    }
    let (key_share_group, key_share_bytes) = key_share.ok_or(TlsError::Alert(
        ALERT_MISSING_EXTENSION,
        "ServerHello missing key_share extension",
    ))?;
    Ok(ParsedServerHello {
        legacy_session_id_echo,
        suite,
        key_share_group,
        key_share_bytes,
    })
}

fn parse_encrypted_extensions(body: &[u8]) -> Result<Option<Vec<u8>>, TlsError> {
    let mut r = WireReader::new(body);
    let exts = r.read_vec_u16()?;
    if !r.is_empty() {
        return Err(TlsError::Alert(
            ALERT_DECODE_ERROR,
            "trailing bytes in EncryptedExtensions",
        ));
    }
    let mut er = WireReader::new(exts);
    let mut seen_exts = Vec::new();
    let mut alpn = None;
    while !er.is_empty() {
        let ext_type = er.read_u16()?;
        let ext_data = er.read_vec_u16()?;
        if seen_exts.contains(&ext_type) {
            return Err(TlsError::Alert(
                ALERT_ILLEGAL_PARAMETER,
                "duplicate extension in EncryptedExtensions",
            ));
        }
        seen_exts.push(ext_type);
        if ext_type == EXT_ALPN {
            let mut ar = WireReader::new(ext_data);
            let list = ar.read_vec_u16()?;
            if !ar.is_empty() {
                return Err(TlsError::Alert(
                    ALERT_DECODE_ERROR,
                    "malformed EncryptedExtensions ALPN",
                ));
            }
            let mut lr = WireReader::new(list);
            let proto = lr.read_vec_u8()?;
            if !lr.is_empty() || proto.is_empty() {
                return Err(TlsError::Alert(
                    ALERT_DECODE_ERROR,
                    "EncryptedExtensions ALPN must select one protocol",
                ));
            }
            alpn = Some(proto.to_vec());
        }
    }
    Ok(alpn)
}

fn parse_certificate_request(body: &[u8]) -> Result<(Vec<u8>, Vec<u16>), TlsError> {
    let mut r = WireReader::new(body);
    let context = r.read_vec_u8()?.to_vec();
    let exts_bytes = r.read_vec_u16()?;
    if !r.is_empty() {
        return Err(TlsError::Alert(
            ALERT_DECODE_ERROR,
            "trailing bytes in CertificateRequest",
        ));
    }
    let mut er = WireReader::new(exts_bytes);
    let mut seen_exts = Vec::new();
    let mut sig_algs = Vec::new();
    while !er.is_empty() {
        let ext_type = er.read_u16()?;
        let ext_data = er.read_vec_u16()?;
        if seen_exts.contains(&ext_type) {
            return Err(TlsError::Alert(
                ALERT_ILLEGAL_PARAMETER,
                "duplicate extension in CertificateRequest",
            ));
        }
        seen_exts.push(ext_type);
        if ext_type == EXT_SIGNATURE_ALGORITHMS {
            let mut sr = WireReader::new(ext_data);
            let algs = sr.read_vec_u16()?;
            if !sr.is_empty() || algs.is_empty() || algs.len() % 2 != 0 {
                return Err(TlsError::Alert(
                    ALERT_DECODE_ERROR,
                    "malformed signature_algorithms in CertificateRequest",
                ));
            }
            let mut list = WireReader::new(algs);
            while !list.is_empty() && sig_algs.len() < 64 {
                sig_algs.push(list.read_u16()?);
            }
        }
    }
    if sig_algs.is_empty() {
        return Err(TlsError::Alert(
            ALERT_MISSING_EXTENSION,
            "CertificateRequest missing signature_algorithms extension",
        ));
    }
    Ok((context, sig_algs))
}

fn parse_certificate_message(
    body: &[u8],
    expected_context: &[u8],
    allow_empty: bool,
) -> Result<Vec<Vec<u8>>, TlsError> {
    let mut r = WireReader::new(body);
    let context = r.read_vec_u8()?;
    if context != expected_context {
        return Err(TlsError::Alert(
            ALERT_ILLEGAL_PARAMETER,
            "unexpected certificate_request_context",
        ));
    }
    let list_bytes = r.read_vec_u24()?;
    if !r.is_empty() {
        return Err(TlsError::Alert(
            ALERT_DECODE_ERROR,
            "trailing bytes in Certificate message",
        ));
    }
    let mut lr = WireReader::new(list_bytes);
    let mut certs = Vec::new();
    while !lr.is_empty() {
        let cert_der = lr.read_vec_u24()?;
        let _exts = lr.read_vec_u16()?;
        if cert_der.is_empty() {
            return Err(TlsError::Alert(
                ALERT_BAD_CERTIFICATE,
                "empty certificate entry",
            ));
        }
        certs.push(cert_der.to_vec());
    }
    if certs.is_empty() && !allow_empty {
        return Err(TlsError::Alert(
            ALERT_BAD_CERTIFICATE,
            "server sent empty certificate chain",
        ));
    }
    Ok(certs)
}

/// Run the client side of the RFC 8446 TLS 1.3 handshake.
pub(crate) fn client_handshake<S: Read + Write>(
    io: &mut S,
    records: &mut RecordLayer,
    config: &Tls13ClientConfig,
) -> Result<HandshakeOutcome, TlsError> {
    if config.trust_anchors_der.is_empty() {
        return Err(TlsError::Certificate(
            "no trust anchors configured for TLS 1.3 client",
        ));
    }
    let mut hs_reader = HandshakeReader::new();
    let mut transcript = Transcript::new();

    let mut client_random = [0_u8; 32];
    let mut session_id = [0_u8; 32];
    let mut priv_bytes = [0_u8; 32];
    fill_random(&mut client_random)?;
    fill_random(&mut session_id)?;
    fill_random(&mut priv_bytes)?;
    let priv_key = EphemeralX25519(priv_bytes);
    let client_pub = x25519_basepoint(&priv_key.0);

    // ClientHello extensions.
    let mut exts = Vec::with_capacity(128_usize.min(MAX_TLS_PREALLOC));
    if let Some(name) = &config.server_name
        && name.parse::<IpAddr>().is_err()
    {
        let name_bytes = name.as_bytes();
        let name_len = u16::try_from(name_bytes.len())
            .map_err(|_| TlsError::Certificate("server_name too long for SNI"))?;
        let list_len = u16::try_from(name_bytes.len() + 3)
            .map_err(|_| TlsError::Certificate("SNI list length overflow"))?;
        let mut sni = Vec::with_capacity((name_bytes.len() + 5).min(MAX_TLS_PREALLOC));
        sni.extend_from_slice(&list_len.to_be_bytes());
        sni.push(0x00); // host_name
        sni.extend_from_slice(&name_len.to_be_bytes());
        sni.extend_from_slice(name_bytes);
        push_ext(&mut exts, EXT_SERVER_NAME, &sni)?;
    }

    let mut groups = Vec::with_capacity(6_usize.min(MAX_TLS_PREALLOC));
    groups.extend_from_slice(&4_u16.to_be_bytes());
    groups.extend_from_slice(&GROUP_X25519.to_be_bytes());
    groups.extend_from_slice(&GROUP_SECP256R1.to_be_bytes());
    push_ext(&mut exts, EXT_SUPPORTED_GROUPS, &groups)?;

    let mut sig_algs = Vec::with_capacity(8_usize.min(MAX_TLS_PREALLOC));
    sig_algs.extend_from_slice(&6_u16.to_be_bytes());
    sig_algs.extend_from_slice(&SIG_ECDSA_SECP256R1_SHA256.to_be_bytes());
    sig_algs.extend_from_slice(&SIG_ED25519.to_be_bytes());
    sig_algs.extend_from_slice(&SIG_RSA_PSS_RSAE_SHA256.to_be_bytes());
    push_ext(&mut exts, EXT_SIGNATURE_ALGORITHMS, &sig_algs)?;

    let mut alpn_ext = Vec::with_capacity((3 + HTTP_1_1_ALPN.len()).min(MAX_TLS_PREALLOC));
    alpn_ext.extend_from_slice(&((1 + HTTP_1_1_ALPN.len()) as u16).to_be_bytes());
    alpn_ext.push(HTTP_1_1_ALPN.len() as u8);
    alpn_ext.extend_from_slice(HTTP_1_1_ALPN);
    push_ext(&mut exts, EXT_ALPN, &alpn_ext)?;

    push_ext(&mut exts, EXT_SUPPORTED_VERSIONS, &[0x02, 0x03, 0x04])?;

    let mut ks = Vec::with_capacity((6 + client_pub.len()).min(MAX_TLS_PREALLOC));
    ks.extend_from_slice(&((4 + client_pub.len()) as u16).to_be_bytes());
    ks.extend_from_slice(&GROUP_X25519.to_be_bytes());
    ks.extend_from_slice(&(client_pub.len() as u16).to_be_bytes());
    ks.extend_from_slice(&client_pub);
    push_ext(&mut exts, EXT_KEY_SHARE, &ks)?;

    // ClientHello body.
    let mut ch_body = Vec::with_capacity((80 + exts.len()).min(MAX_TLS_PREALLOC));
    ch_body.extend_from_slice(&LEGACY_RECORD_VERSION);
    ch_body.extend_from_slice(&client_random);
    ch_body.push(session_id.len() as u8);
    ch_body.extend_from_slice(&session_id);
    ch_body.extend_from_slice(&6_u16.to_be_bytes());
    ch_body.extend_from_slice(&CipherSuite::Aes256GcmSha384.wire_id().to_be_bytes());
    ch_body.extend_from_slice(&CipherSuite::Aes128GcmSha256.wire_id().to_be_bytes());
    ch_body.extend_from_slice(&CipherSuite::Chacha20Poly1305Sha256.wire_id().to_be_bytes());
    ch_body.extend_from_slice(&[0x01, 0x00]); // legacy_compression_methods = [null]
    let exts_len = u16::try_from(exts.len())
        .map_err(|_| TlsError::Crypto("ClientHello extensions exceed u16"))?;
    ch_body.extend_from_slice(&exts_len.to_be_bytes());
    ch_body.extend_from_slice(&exts);

    write_handshake(io, records, &mut transcript, HS_CLIENT_HELLO, &ch_body)?;
    io.flush()?;

    // Read ServerHello.
    let (sh_type, sh_raw) = hs_reader.read_message(io, records, false, false)?;
    if sh_type != HS_SERVER_HELLO || !hs_reader.is_empty() {
        return Err(TlsError::Alert(
            ALERT_UNEXPECTED_MESSAGE,
            "expected standalone ServerHello",
        ));
    }
    let sh = parse_server_hello(&sh_raw[4..])?;
    if sh.legacy_session_id_echo != session_id {
        return Err(TlsError::Alert(
            ALERT_ILLEGAL_PARAMETER,
            "ServerHello legacy_session_id echo mismatch",
        ));
    }
    if sh.key_share_group != GROUP_X25519 || sh.key_share_bytes.len() != 32 {
        return Err(TlsError::Alert(
            ALERT_ILLEGAL_PARAMETER,
            "ServerHello key_share did not match offered X25519",
        ));
    }
    transcript.update(&sh_raw);

    let peer_pub: &[u8; 32] = sh.key_share_bytes.as_slice().try_into().map_err(|_| {
        TlsError::Alert(
            ALERT_ILLEGAL_PARAMETER,
            "ServerHello X25519 key_share length mismatch",
        )
    })?;
    let shared = x25519_scalarmult(&priv_key.0, peer_pub)?;
    drop(priv_key);
    let shared_secret = Secret::from_sha256(shared);

    let hash_alg = sh.suite.hash_alg();
    let hash_len = hash_alg.len();
    let schedule = KeySchedule::new(hash_alg)?;
    let hs_secrets = schedule
        .derive_handshake_secrets(shared_secret.as_bytes(), &transcript.current_hash(hash_alg))?;
    drop(shared_secret);
    let server_hs_keys = traffic_keys(&hs_secrets.server_hs_traffic, sh.suite)?;
    let client_hs_keys = traffic_keys(&hs_secrets.client_hs_traffic, sh.suite)?;
    records.set_read_keys(&server_hs_keys)?;
    records.set_write_keys(&client_hs_keys)?;

    // EncryptedExtensions.
    let (ee_type, ee_raw) = hs_reader.read_message(io, records, true, false)?;
    if ee_type != HS_ENCRYPTED_EXTENSIONS {
        return Err(TlsError::Alert(
            ALERT_UNEXPECTED_MESSAGE,
            "expected EncryptedExtensions",
        ));
    }
    let alpn = parse_encrypted_extensions(&ee_raw[4..])?;
    transcript.update(&ee_raw);

    // Optional CertificateRequest followed by server Certificate.
    let (next_type, next_raw) = hs_reader.read_message(io, records, true, false)?;
    let (cert_request, cert_raw) = if next_type == HS_CERTIFICATE_REQUEST {
        let req = parse_certificate_request(&next_raw[4..])?;
        transcript.update(&next_raw);
        let (cert_type, cert_msg) = hs_reader.read_message(io, records, true, false)?;
        if cert_type != HS_CERTIFICATE {
            return Err(TlsError::Alert(
                ALERT_UNEXPECTED_MESSAGE,
                "expected Certificate message after CertificateRequest",
            ));
        }
        (Some(req), cert_msg)
    } else if next_type == HS_CERTIFICATE {
        (None, next_raw)
    } else {
        return Err(TlsError::Alert(
            ALERT_UNEXPECTED_MESSAGE,
            "expected Certificate or CertificateRequest message",
        ));
    };

    let chain = parse_certificate_message(&cert_raw[4..], &[], false)?;
    verify_certificate_chain(&chain, &config.trust_anchors_der)?;
    let leaf = parse_x509_cert(&chain[0])?;
    if let Some(name) = &config.server_name
        && !cert_matches_server_name(&leaf, name)
    {
        return Err(TlsError::Certificate(
            "server certificate SAN does not match requested host",
        ));
    }
    transcript.update(&cert_raw);

    // CertificateVerify.
    let (cv_type, cv_raw) = hs_reader.read_message(io, records, true, false)?;
    if cv_type != HS_CERTIFICATE_VERIFY {
        return Err(TlsError::Alert(
            ALERT_UNEXPECTED_MESSAGE,
            "expected CertificateVerify message",
        ));
    }
    let mut cv_reader = WireReader::new(&cv_raw[4..]);
    let scheme = cv_reader.read_u16()?;
    let sig = cv_reader.read_vec_u16()?;
    if !cv_reader.is_empty() {
        return Err(TlsError::Alert(
            ALERT_DECODE_ERROR,
            "trailing bytes in CertificateVerify",
        ));
    }
    let cv_input = build_cert_verify_input(
        SERVER_CERT_VERIFY_CONTEXT,
        &transcript.current_hash(hash_alg),
    );
    verify_cert_verify_signature(
        &leaf.public_key,
        scheme,
        &cv_input,
        sig,
        ALERT_UNSUPPORTED_CERTIFICATE,
    )?;
    transcript.update(&cv_raw);

    // Server Finished.
    let (sf_type, sf_raw) = hs_reader.read_message(io, records, true, false)?;
    if sf_type != HS_FINISHED || !hs_reader.is_empty() || sf_raw.len() != 4 + hash_len {
        return Err(TlsError::Alert(
            ALERT_UNEXPECTED_MESSAGE,
            "expected standalone server Finished",
        ));
    }
    verify_finished(
        &hs_secrets.server_hs_traffic,
        &transcript.current_hash(hash_alg),
        &sf_raw[4..],
    )?;
    transcript.update(&sf_raw);

    let ap_secrets = hs_secrets.derive_application_secrets(&transcript.current_hash(hash_alg))?;

    // Send middlebox CCS, optional client Certificate + CertificateVerify, and client Finished.
    RecordLayer::write_ccs(io)?;
    if let Some((ctx, req_sig_algs)) = cert_request {
        if let Some((client_chain, client_key)) = &config.client_identity
            && req_sig_algs.contains(&client_key.scheme())
        {
            write_certificate_message(io, records, &mut transcript, &ctx, client_chain)?;
            let client_cv_input = build_cert_verify_input(
                CLIENT_CERT_VERIFY_CONTEXT,
                &transcript.current_hash(hash_alg),
            );
            let client_sig = sign_message(client_key, &client_cv_input)?;
            let client_sig_len = u16::try_from(client_sig.len())
                .map_err(|_| TlsError::Crypto("client signature length exceeds u16"))?;
            let mut client_cv_body =
                Vec::with_capacity((4 + client_sig.len()).min(MAX_TLS_PREALLOC));
            client_cv_body.extend_from_slice(&client_key.scheme().to_be_bytes());
            client_cv_body.extend_from_slice(&client_sig_len.to_be_bytes());
            client_cv_body.extend_from_slice(&client_sig);
            write_handshake(
                io,
                records,
                &mut transcript,
                HS_CERTIFICATE_VERIFY,
                &client_cv_body,
            )?;
        } else {
            write_certificate_message(io, records, &mut transcript, &ctx, &[])?;
        }
    }
    let client_verify = finished_verify_data(
        &hs_secrets.client_hs_traffic,
        &transcript.current_hash(hash_alg),
    )?;
    write_handshake(
        io,
        records,
        &mut transcript,
        HS_FINISHED,
        client_verify.as_bytes(),
    )?;
    io.flush()?;

    // Switch both directions to application traffic keys.
    let server_ap_keys = traffic_keys(&ap_secrets.server_ap_traffic, sh.suite)?;
    let client_ap_keys = traffic_keys(&ap_secrets.client_ap_traffic, sh.suite)?;
    records.set_read_keys(&server_ap_keys)?;
    records.set_write_keys(&client_ap_keys)?;

    Ok(HandshakeOutcome {
        suite: sh.suite,
        alpn,
        server_name: config.server_name.clone(),
        read_secret: ap_secrets.server_ap_traffic,
        write_secret: ap_secrets.client_ap_traffic,
    })
}
