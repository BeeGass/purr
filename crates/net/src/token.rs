//! JSON Web Tokens as Slurm's `auth/jwt` has them: signed with HS256, with `sun` for the user
//! and the times `iat` and `exp`. A token of purr that reaches only one scope says so in
//! `purr_scope`. See `docs/design/access.md`.
//!
//! What a token says is read only after its signature has been checked, with the algorithm that
//! we use and not one that the token names.

use std::fmt::{self, Write};
use std::hint::black_box;

use sha2::{Digest, Sha256};

use crate::json::{self, Value};

/// A longer text is no token: no name of a user or of a scope comes near it.
pub const LONGEST: usize = 8 << 10;

/// What a token says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Claims {
    /// The name of the user it speaks for.
    pub sun: String,
    /// When it was made, in seconds since 1970.
    pub iat: i64,
    /// From this second on it is worth nothing.
    pub exp: i64,
    /// The only scope that it reaches, if it is confined to one.
    pub scope: Option<String>,
}

/// Why a token is not believed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// It is not three parts of the right kind.
    Malformed,
    /// It is signed with something else than HS256.
    Algorithm,
    /// The signature is not ours.
    Signature,
    /// Its time is over.
    Expired,
    /// Its time has not begun.
    NotYet,
    /// It lacks `sun`, `iat` or `exp`, or one of them makes no sense.
    Claim,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Malformed => "the token cannot be read",
            Self::Algorithm => "the token is not signed with HS256",
            Self::Signature => "the signature of the token is wrong",
            Self::Expired => "the token has expired",
            Self::NotYet => "the token is not valid yet",
            Self::Claim => "the token lacks sun, iat or exp",
        })
    }
}

impl std::error::Error for Refusal {}

/// Writes a token that says `claims`, signed with `key`.
#[must_use]
pub fn sign(key: &[u8], claims: &Claims) -> String {
    let mut payload = format!(
        "{{\"exp\":{},\"iat\":{},\"sun\":{}",
        claims.exp,
        claims.iat,
        quoted(&claims.sun)
    );
    if let Some(scope) = &claims.scope {
        let _ = write!(payload, ",\"purr_scope\":{}", quoted(scope));
    }
    payload.push('}');
    let mut token = encode(br#"{"alg":"HS256","typ":"JWT"}"#);
    token.push('.');
    token.push_str(&encode(payload.as_bytes()));
    let signature = hmac(key, token.as_bytes());
    token.push('.');
    token.push_str(&encode(&signature));
    token
}

/// What `token` says, if `key` signed it and `now` (seconds since 1970) is within its time.
///
/// # Errors
/// Why it is not believed.
pub fn verify(key: &[u8], token: &str, now: i64) -> Result<Claims, Refusal> {
    let [header, payload, signature] = parts(token).ok_or(Refusal::Malformed)?;
    let signature = decode(signature).ok_or(Refusal::Malformed)?;
    let signed = &token[..header.len() + 1 + payload.len()];
    if !same(&hmac(key, signed.as_bytes()), &signature) {
        return Err(Refusal::Signature);
    }
    let header = object(header).ok_or(Refusal::Malformed)?;
    // A token that needs something understood which we do not know is not for us.
    if header.get("alg").and_then(Value::as_str) != Some("HS256") || header.get("crit").is_some() {
        return Err(Refusal::Algorithm);
    }
    let body = object(payload).ok_or(Refusal::Malformed)?;
    let claims = claims(&body).ok_or(Refusal::Claim)?;
    if body
        .get("nbf")
        .is_some_and(|v| time(v).is_none_or(|t| t > now))
    {
        return Err(Refusal::NotYet);
    }
    if now >= claims.exp {
        return Err(Refusal::Expired);
    }
    Ok(claims)
}

/// What a token says, without any check: for showing whom a token names that has been checked
/// elsewhere. Never decide anything by it.
#[must_use]
pub fn peek(token: &str) -> Option<Claims> {
    let [_, payload, _] = parts(token)?;
    claims(&object(payload)?)
}

fn parts(token: &str) -> Option<[&str; 3]> {
    let token = Some(token).filter(|t| t.len() <= LONGEST)?;
    let mut parts = token.split('.');
    let three = [parts.next()?, parts.next()?, parts.next()?];
    parts.next().is_none().then_some(three)
}

fn object(part: &str) -> Option<Value> {
    let value = json::parse(&decode(part)?).ok()?;
    value.as_object().is_some().then_some(value)
}

/// A `NumericDate`, which may have a fraction.
fn time(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| match value {
        Value::Number(n) => {
            let parsed = n.parse::<f64>().ok()?;
            // Reject NaN, infinities, and out-of-range floats so `as i64` cannot saturate to `i64::MAX`.
            if !parsed.is_finite()
                || parsed < -9_223_372_036_854_775_808.0
                || parsed >= 9_223_372_036_854_775_808.0
            {
                return None;
            }
            Some(parsed.floor() as i64)
        }
        Value::Null | Value::Bool(_) | Value::String(_) | Value::Array(_) | Value::Object(_) => {
            None
        }
    })
}

fn claims(body: &Value) -> Option<Claims> {
    let text = |name| body.get(name).and_then(Value::as_str);
    let sun = text("sun").or_else(|| text("username"))?;
    let scope = match body.get("purr_scope") {
        None => None,
        // A scope that cannot be read must not be taken for none.
        Some(scope) => Some(scope.as_str()?.to_owned()),
    };
    Some(Claims {
        sun: Some(sun).filter(|s| !s.is_empty())?.to_owned(),
        iat: time(body.get("iat")?)?,
        exp: time(body.get("exp")?)?,
        scope,
    })
}

/// A string as JSON writes it.
fn quoted(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// HMAC-SHA256 (RFC 2104).
pub(crate) fn hmac(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut block = [0_u8; 64];
    if key.len() > block.len() {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner_pad = block.map(|b| b ^ 0x36);
    let mut outer_pad = block.map(|b| b ^ 0x5c);
    let inner = Sha256::new()
        .chain_update(inner_pad)
        .chain_update(message)
        .finalize();
    let outer = Sha256::new().chain_update(outer_pad).chain_update(inner);
    let mac = outer.finalize().into();
    block.fill(0);
    inner_pad.fill(0);
    outer_pad.fill(0);
    let _ = black_box((&mut block, &mut inner_pad, &mut outer_pad));
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    mac
}

/// Compares in the same time whatever differs: how much of a guessed signature was right must
/// not show.
pub(crate) fn same(ours: &[u8; 32], theirs: &[u8]) -> bool {
    let differ = ours
        .iter()
        .zip(theirs)
        .fold(0_u8, |d, (a, b)| d | black_box(*a ^ *b));
    black_box(differ) == 0 && theirs.len() == ours.len()
}

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// Base64 with the alphabet of URLs and without padding (RFC 7515).
fn encode(data: &[u8]) -> String {
    // GUARDRAIL-ALLOW(DA-RS-UNTRUSTED-PREALLOC): owner=ALLOC-AUDIT reason=exact base64url output size (data.len().div_ceil(3) * 4) for already-resident slice data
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

/// The reverse, refusing what [`encode`] cannot have written.
fn decode(text: &str) -> Option<Vec<u8>> {
    if text.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(text.len() / 4 * 3 + 2);
    for chunk in text.as_bytes().chunks(4) {
        let mut bits = 0_u32;
        for (i, c) in chunk.iter().enumerate() {
            let value = ALPHABET.iter().position(|a| a == c)?;
            bits |= ((value as u32) & 0x3f) << (18 - 6 * i);
        }
        let bytes = chunk.len() * 6 / 8;
        // Bits that belong to no byte are zero in what was encoded.
        if bits & (0x00ff_ffff >> (8 * bytes)) != 0 {
            return None;
        }
        out.extend_from_slice(&bits.to_be_bytes()[1..=bytes]);
    }
    Some(out)
}

#[cfg(test)]
mod tests;
