//! Frames.

use std::fmt;
use std::io;

use serde::Serialize;
use serde::de::DeserializeOwned;

/// Longest frame that is accepted. Scripts, environments and job lists all stay far below.
pub const MAX_FRAME: usize = 256 << 20;

const HEADER: usize = 4;

/// The other side sent something that is not a frame of this protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireError {
    /// A length above [`MAX_FRAME`].
    TooLong(usize),
    /// Bytes that do not decode to the expected message.
    Malformed,
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLong(n) => write!(f, "frame of {n} bytes is too long"),
            Self::Malformed => f.write_str("malformed message"),
        }
    }
}

impl std::error::Error for WireError {}

impl From<WireError> for io::Error {
    fn from(e: WireError) -> Self {
        Self::new(io::ErrorKind::InvalidData, e)
    }
}

/// Appends a message to `out` as one frame.
pub fn encode<T: Serialize + ?Sized>(msg: &T, out: &mut Vec<u8>) {
    let start = out.len();
    out.extend_from_slice(&[0; HEADER]);
    // Writing to memory cannot fail, and none of our types refuse to be serialised.
    let done = postcard::to_extend(msg, std::mem::take(out));
    debug_assert!(done.is_ok(), "message cannot be encoded");
    *out = done.unwrap_or_default();
    let len = (out.len() - start - HEADER) as u32;
    out[start..start + HEADER].copy_from_slice(&len.to_le_bytes());
}

/// [`encode`], unless the message is longer than `most` bytes: then nothing is appended and
/// the result is false. An answer that nobody can take must not be built up in full first.
pub fn encode_within<T: Serialize + ?Sized>(msg: &T, out: &mut Vec<u8>, most: usize) -> bool {
    let start = out.len();
    out.extend_from_slice(&[0; HEADER]);
    let end = out.len().saturating_add(most);
    let bounded = Bounded {
        out: &mut *out,
        end,
    };
    if postcard::serialize_with_flavor(msg, bounded).is_err() {
        out.truncate(start);
        return false;
    }
    let len = (out.len() - start - HEADER) as u32;
    out[start..start + HEADER].copy_from_slice(&len.to_le_bytes());
    true
}

/// A vector that takes nothing that would make it longer than `end`.
struct Bounded<'a> {
    out: &'a mut Vec<u8>,
    end: usize,
}

impl postcard::ser_flavors::Flavor for Bounded<'_> {
    type Output = ();

    fn try_push(&mut self, byte: u8) -> postcard::Result<()> {
        self.try_extend(&[byte])
    }

    fn try_extend(&mut self, bytes: &[u8]) -> postcard::Result<()> {
        if bytes.len() > self.end.saturating_sub(self.out.len()) {
            return Err(postcard::Error::SerializeBufferFull);
        }
        self.out.extend_from_slice(bytes);
        Ok(())
    }

    fn finalize(self) -> postcard::Result<()> {
        Ok(())
    }
}

/// Bytes received but not yet decoded.
#[derive(Debug, Default)]
pub(crate) struct Inbox {
    buf: Vec<u8>,
    from: usize,
}

impl Inbox {
    /// Room for at least `n` more bytes, to be shortened with [`Self::filled`].
    pub(crate) fn space(&mut self, n: usize) -> &mut [u8] {
        if self.from > 0 && (self.from == self.buf.len() || self.from > 1 << 16) {
            self.buf.drain(..self.from);
            self.from = 0;
        }
        let len = self.buf.len();
        self.buf.resize(len + n, 0);
        &mut self.buf[len..]
    }

    /// Says how many bytes of the last `space(n)` were used.
    pub(crate) fn filled(&mut self, n: usize, used: usize) {
        let len = self.buf.len();
        self.buf.truncate(len - n + used);
    }

    /// Bytes received and not yet decoded.
    pub(crate) fn buffered(&self) -> usize {
        self.buf.len() - self.from
    }

    /// The raw length field of the next frame.
    pub(crate) fn peek_len(&self) -> Option<u32> {
        self.buf[self.from..]
            .first_chunk()
            .map(|h| u32::from_le_bytes(*h))
    }

    /// Takes a frame whose length field carries an extra mark.
    pub(crate) fn take_masked<T: DeserializeOwned>(
        &mut self,
        mark: u32,
    ) -> Result<Option<T>, WireError> {
        let Some(len) = self.peek_len() else {
            return Ok(None);
        };
        let at = self.from;
        self.buf[at..at + HEADER].copy_from_slice(&(len & !mark).to_le_bytes());
        let taken = self.next();
        if matches!(taken, Ok(None)) {
            self.buf[at..at + HEADER].copy_from_slice(&len.to_le_bytes());
        }
        taken
    }

    /// How many bytes are missing until the next frame is complete.
    pub(crate) fn missing(&self) -> Result<usize, WireError> {
        let rest = &self.buf[self.from..];
        let Some(head) = rest.first_chunk::<HEADER>() else {
            return Ok(HEADER - rest.len());
        };
        let len = u32::from_le_bytes(*head) as usize;
        if len > MAX_FRAME {
            return Err(WireError::TooLong(len));
        }
        Ok((HEADER + len).saturating_sub(rest.len()))
    }

    /// Takes the next message if it has arrived completely.
    pub(crate) fn next<T: DeserializeOwned>(&mut self) -> Result<Option<T>, WireError> {
        if self.missing()? > 0 {
            return Ok(None);
        }
        let rest = &self.buf[self.from..];
        let len = rest.first_chunk().map_or(0, |h| u32::from_le_bytes(*h)) as usize;
        let body = &rest[HEADER..HEADER + len];
        let msg = postcard::take_from_bytes(body).map_err(|_| WireError::Malformed)?;
        if !msg.1.is_empty() {
            return Err(WireError::Malformed);
        }
        self.from += HEADER + len;
        Ok(Some(msg.0))
    }

    /// Takes the next message but decodes only the value it begins with. That still works if
    /// the rest belongs to another version.
    pub(crate) fn next_start<T: DeserializeOwned>(&mut self) -> Result<Option<T>, WireError> {
        if self.missing()? > 0 {
            return Ok(None);
        }
        let len = self.peek_len().unwrap_or(0) as usize;
        let body = &self.buf[self.from + HEADER..][..len];
        let (start, _) = postcard::take_from_bytes(body).map_err(|_| WireError::Malformed)?;
        self.from += HEADER + len;
        Ok(Some(start))
    }

    /// Bytes that arrived and were not decoded, for passing a connection on.
    pub(crate) fn take_rest(&mut self) -> Vec<u8> {
        let rest = self.buf.split_off(self.from);
        self.buf.clear();
        self.from = 0;
        rest
    }

    pub(crate) fn put_back(&mut self, bytes: &[u8]) {
        self.buf.splice(self.from..self.from, bytes.iter().copied());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_within_bounds_is_the_frame_and_a_longer_one_is_not_built() {
        let message = (7_u32, "words", vec![1_u8; 300]);
        let mut plain = b"before".to_vec();
        encode(&message, &mut plain);
        let body = plain.len() - b"before".len() - HEADER;
        let mut bounded = b"before".to_vec();
        assert!(encode_within(&message, &mut bounded, body));
        assert_eq!(bounded, plain);
        let mut short = b"before".to_vec();
        assert!(!encode_within(&message, &mut short, body - 1));
        assert_eq!(short, b"before");
    }
}
