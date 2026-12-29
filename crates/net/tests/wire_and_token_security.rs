#![forbid(unsafe_code)]
//! Non-canonical wire probes, caller-buffer zero-reallocation, layout locks, and
//! adversarial JWT/HMAC security checks for `purr-net`.

use core::mem::size_of;
use std::os::unix::net::UnixStream;

use purr_net::poll::Ready;
use purr_net::token::{self, Claims, LONGEST, Refusal};
use purr_net::tunnel::Key;
use purr_net::{Conn, Hello, MAX_FRAME, Role, WireError, encode, encode_within};
use sha2::{Digest, Sha256};

const fn assert_send_sync_unpin<T: Send + Sync + Unpin>() {}

const _: () = {
    assert_send_sync_unpin::<WireError>();
    assert_send_sync_unpin::<Refusal>();
    assert_send_sync_unpin::<Claims>();
    assert_send_sync_unpin::<Ready>();
    assert_send_sync_unpin::<Hello>();
    assert_send_sync_unpin::<Role>();
    assert_send_sync_unpin::<Key>();

    assert!(size_of::<WireError>() <= 16);
    assert!(size_of::<Refusal>() == 1);
    assert!(size_of::<Key>() == 32);
};

fn base64url_encode(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let mut bits = 0_u32;
        for (i, byte) in chunk.iter().enumerate() {
            bits |= u32::from(*byte) << (16 - 8 * i);
        }
        for i in 0..=chunk.len() {
            out.push(char::from(ALPHABET[(bits >> (18 - 6 * i) & 63) as usize]));
        }
    }
    out
}

fn base64url_decode(text: &str) -> Option<Vec<u8>> {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = Vec::new();
    for chunk in text.as_bytes().chunks(4) {
        let mut bits = 0_u32;
        for (i, c) in chunk.iter().enumerate() {
            let value = ALPHABET.iter().position(|a| a == c)?;
            bits |= ((value as u32) & 0x3f) << (18 - 6 * i);
        }
        let bytes = chunk.len() * 6 / 8;
        out.extend_from_slice(&bits.to_be_bytes()[1..=bytes]);
    }
    Some(out)
}

#[test]
fn encode_reuses_caller_buffer_without_reallocating_and_enforces_limit() {
    let msg = Hello {
        protocol: 5,
        role: Role::Client,
    };
    let mut buf = Vec::with_capacity(256);
    let ptr_before = buf.as_ptr();
    let cap_before = buf.capacity();

    for _ in 0..1_000 {
        buf.clear();
        encode(&msg, &mut buf);
        assert_eq!(buf.as_ptr(), ptr_before);
        assert_eq!(buf.capacity(), cap_before);
        assert!(buf.len() > 4);
    }

    let mut tiny = Vec::new();
    assert!(!encode_within(&msg, &mut tiny, 0));
    assert_eq!(tiny, [] as [u8; 0]);
    assert!(encode_within(&msg, &mut tiny, 64));
    assert!(tiny.len() > 4);
}

#[test]
fn non_canonical_wire_headers_and_truncated_frames_are_rejected() {
    use std::io::Write;

    let (client, mut server) = UnixStream::pair().expect("unix socket pair");
    let mut conn = Conn::new(client);

    // Declared length > MAX_FRAME must fail closed without allocating MAX_FRAME bytes.
    let hostile = u32::try_from(MAX_FRAME + 1).expect("MAX_FRAME + 1 fits u32");
    server
        .write_all(&hostile.to_le_bytes())
        .expect("write hostile header");
    let err = conn.recv::<Hello>().expect_err("hostile length must fail");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);

    // Trailing garbage byte after a valid Hello must be rejected.
    let (client2, mut server2) = UnixStream::pair().expect("unix socket pair");
    let mut conn2 = Conn::new(client2);
    let mut frame = Vec::new();
    encode(
        &Hello {
            protocol: 5,
            role: Role::Client,
        },
        &mut frame,
    );
    frame.push(0xAA);
    let new_len = u32::try_from(frame.len() - 4).expect("frame length fits u32");
    frame[..4].copy_from_slice(&new_len.to_le_bytes());
    server2.write_all(&frame).expect("write padded frame");
    let err2 = conn2
        .recv::<Hello>()
        .expect_err("trailing garbage must fail");
    assert_eq!(err2.kind(), std::io::ErrorKind::InvalidData);
}

#[test]
fn jwt_signature_rejects_all_256_single_bit_flips_and_bad_numeric_dates() {
    let key = b"0123456789abcdef0123456789abcdef";
    let claims = Claims {
        sun: "alice".to_owned(),
        iat: 1_000,
        exp: 2_000,
        scope: Some("agent/alpha".to_owned()),
    };
    let tok = token::sign(key, &claims);
    assert_eq!(token::verify(key, &tok, 1_999), Ok(claims.clone()));
    assert_eq!(token::verify(key, &tok, 2_000), Err(Refusal::Expired));
    assert_eq!(token::peek(&tok), Some(claims));

    let parts: Vec<&str> = tok.split('.').collect();
    assert_eq!(parts.len(), 3);
    let sig_bytes = base64url_decode(parts[2]).expect("valid base64url signature");
    assert_eq!(sig_bytes.len(), 32);

    for bit in 0..256usize {
        let mut flipped = sig_bytes.clone();
        flipped[bit / 8] ^= 1_u8 << (bit % 8);
        let forged = format!("{}.{}.{}", parts[0], parts[1], base64url_encode(&flipped));
        assert_eq!(
            token::verify(key, &forged, 1_500),
            Err(Refusal::Signature),
            "bit flip {bit} was not rejected"
        );
    }

    // Wrong signature length must fail.
    let short_sig = format!(
        "{}.{}.{}",
        parts[0],
        parts[1],
        base64url_encode(&sig_bytes[..31])
    );
    assert_eq!(
        token::verify(key, &short_sig, 1_500),
        Err(Refusal::Signature)
    );

    // Overlong token above LONGEST must fail.
    let huge = "a".repeat(LONGEST + 1);
    assert_eq!(token::verify(key, &huge, 1_500), Err(Refusal::Malformed));

    // Algorithm confusion and critical headers must fail.
    let hdr_none = base64url_encode(br#"{"alg":"none","typ":"JWT"}"#);
    let body = parts[1];
    let bad_alg_tok = sign_raw(key, &hdr_none, body);
    assert_eq!(
        token::verify(key, &bad_alg_tok, 1_500),
        Err(Refusal::Algorithm)
    );

    let hdr_crit = base64url_encode(br#"{"alg":"HS256","crit":["exp"]}"#);
    let bad_crit_tok = sign_raw(key, &hdr_crit, body);
    assert_eq!(
        token::verify(key, &bad_crit_tok, 1_500),
        Err(Refusal::Algorithm)
    );

    // Out-of-range float NumericDate must NOT saturate to i64::MAX and bypass expiry!
    let hdr_hs = base64url_encode(br#"{"alg":"HS256","typ":"JWT"}"#);
    let body_huge_exp = base64url_encode(br#"{"sun":"alice","iat":1000,"exp":1e300}"#);
    let bad_exp_tok = sign_raw(key, &hdr_hs, &body_huge_exp);
    assert_eq!(token::verify(key, &bad_exp_tok, 1_500), Err(Refusal::Claim));
}

fn sign_raw(key: &[u8], header_b64: &str, payload_b64: &str) -> String {
    let message = format!("{header_b64}.{payload_b64}");
    let mut block = [0_u8; 64];
    if key.len() > block.len() {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let inner = Sha256::new()
        .chain_update(block.map(|b| b ^ 0x36))
        .chain_update(message.as_bytes())
        .finalize();
    let mac: [u8; 32] = Sha256::new()
        .chain_update(block.map(|b| b ^ 0x5c))
        .chain_update(inner)
        .finalize()
        .into();
    format!("{message}.{}", base64url_encode(&mac))
}

#[test]
fn tunnel_key_debug_is_redacted() {
    let key = Key::generate().expect("generate random key");
    let rendered = format!("{key:?}");
    assert_eq!(rendered, "Key(..)");
}
