//! Canonical content identifiers and streaming verification. A receiver
//! accepts the object only after reading a successful EOF.

use sha2::{Digest, Sha256};

/// Canonical digest for an in-memory output or input.
#[must_use]
pub fn digest(data: &[u8]) -> String {
    hex(&Sha256::digest(data).into())
}
use std::io::{self, Read};

/// Hexadecimal file name of one blob.
#[must_use]
pub fn hex(digest: &[u8; 32]) -> String {
    use std::fmt::Write;
    let mut text = String::with_capacity(64);
    for b in digest {
        let _ = write!(text, "{b:02x}");
    }
    text
}

/// Only canonical lowercase SHA-256 identifiers.
#[must_use]
pub fn parse(s: &str) -> Option<[u8; 32]> {
    let text = s.strip_prefix("sha256:").unwrap_or(s);
    if text.len() != 64
        || !text
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return None;
    }
    let mut result = [0; 32];
    for (i, b) in result.iter_mut().enumerate() {
        *b = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(result)
}

/// A mismatch is an error on the final read. Length is checked separately.
pub struct Checking<R> {
    inner: R,
    digest: [u8; 32],
    hash: Sha256,
}

impl<R> Checking<R> {
    /// Wrap a stream without buffering the layer.
    #[must_use]
    pub fn new(inner: R, digest: [u8; 32]) -> Self {
        Self {
            inner,
            digest,
            hash: Sha256::new(),
        }
    }
}

impl<R: Read> Read for Checking<R> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(bytes)?;
        if n == 0 && !bytes.is_empty() {
            if <[u8; 32]>::from(self.hash.clone().finalize()) != self.digest {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "layer SHA-256 mismatch",
                ));
            }
        } else {
            self.hash.update(&bytes[..n]);
        }
        Ok(n)
    }
}
