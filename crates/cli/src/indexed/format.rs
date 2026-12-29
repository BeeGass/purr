//! An index and a payload file per step. The header binds the index to its allocation
//! and records the node names in that allocation's order. Each fixed-width entry can
//! be tested without touching the payload. A zero-length entry seals the file.

use std::io::{self, Read, Write};

use serde::{Deserialize, Serialize};

use super::{Identity, invalid};

const MAGIC: &[u8; 8] = b"PURRIDX1";
const MAX_HEADER: usize = 4 << 20;
pub(super) const MAX_LINE: usize = 1 << 20;
pub(super) const WIDTH: usize = 32;

#[derive(Serialize, Deserialize)]
pub(super) struct Header {
    pub(super) identity: Identity,
    pub(super) step: u32,
    pub(super) nodes: Vec<String>,
}

impl Header {
    pub(super) fn write(&self, file: &mut impl Write) -> io::Result<()> {
        let bytes = postcard::to_stdvec(self).map_err(io::Error::other)?;
        if bytes.len() > MAX_HEADER {
            return Err(invalid("the node list is too large to index"));
        }
        file.write_all(MAGIC)?;
        file.write_all(&(bytes.len() as u32).to_le_bytes())?;
        file.write_all(&crc32c::crc32c(&bytes).to_le_bytes())?;
        file.write_all(&bytes)
    }

    pub(super) fn read(file: &mut impl Read, job: &Identity, step: u32) -> io::Result<Self> {
        let mut word = [0; 8];
        file.read_exact(&mut word)?;
        if &word != MAGIC {
            return Err(invalid("unknown step log format"));
        }
        let mut number = [0; 4];
        file.read_exact(&mut number)?;
        let len = u32::from_le_bytes(number) as usize;
        if len > MAX_HEADER {
            return Err(invalid("invalid step log header length"));
        }
        file.read_exact(&mut number)?;
        let mut bytes = vec![0; len];
        file.read_exact(&mut bytes)?;
        if crc32c::crc32c(&bytes) != u32::from_le_bytes(number) {
            return Err(invalid("corrupt step log header"));
        }
        let (header, tail) = postcard::take_from_bytes::<Self>(&bytes)
            .map_err(|_| invalid("malformed step log header"))?;
        if !tail.is_empty() || header.identity != *job || header.step != step {
            return Err(invalid("the index belongs to another job or step"));
        }
        Ok(header)
    }
}

pub(super) const LEVELS: [&str; 7] = [
    "unknown", "trace", "debug", "info", "warn", "error", "fatal",
];

pub(super) fn level(text: &[u8]) -> Option<u8> {
    if text.eq_ignore_ascii_case(b"warning") {
        return Some(4);
    }
    if text.eq_ignore_ascii_case(b"critical") {
        return Some(6);
    }
    let index = LEVELS
        .iter()
        .position(|name| text.eq_ignore_ascii_case(name.as_bytes()))?;
    Some(index as u8)
}

pub(super) fn severity(line: &[u8]) -> u8 {
    let line = line.trim_ascii_start();
    let line = line.strip_prefix(b"[").unwrap_or(line);
    let end = line
        .iter()
        .position(|b| !b.is_ascii_alphabetic())
        .unwrap_or(line.len());
    if line
        .get(end)
        .is_some_and(|c| !c.is_ascii_whitespace() && !b":]".contains(c))
    {
        return 0;
    }
    level(&line[..end]).unwrap_or(0)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Entry {
    pub(super) offset: u64,
    pub(super) len: u32,
    pub(super) node: u32,
    pub(super) rank: u32,
    pub(super) err: bool,
    pub(super) severity: u8,
    pub(super) crc: u32,
}

impl Entry {
    pub(super) fn encode(self) -> [u8; WIDTH] {
        let mut buf = [0; WIDTH];
        buf[..8].copy_from_slice(&self.offset.to_le_bytes());
        buf[8..12].copy_from_slice(&self.len.to_le_bytes());
        buf[12..16].copy_from_slice(&self.node.to_le_bytes());
        buf[16..20].copy_from_slice(&self.rank.to_le_bytes());
        buf[20] = u8::from(self.err);
        buf[21] = self.severity;
        buf[24..28].copy_from_slice(&self.crc.to_le_bytes());
        let check = crc32c::crc32c(&buf[..28]);
        buf[28..].copy_from_slice(&check.to_le_bytes());
        buf
    }

    pub(super) fn decode(buf: &[u8; WIDTH], expected: u64) -> io::Result<Self> {
        let u32_at = |i| u32::from_le_bytes([buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]);
        let offset = u64::from(u32_at(0)) | u64::from(u32_at(4)) << 32;
        let len = u32_at(8);
        if crc32c::crc32c(&buf[..28]) != u32_at(28)
            || offset != expected
            || len as usize > MAX_LINE
            || buf[20] > 1
            || usize::from(buf[21]) >= LEVELS.len()
            || buf[22..24] != [0; 2]
            || len == 0 && buf[12..28] != [0; 16]
        {
            return Err(invalid("corrupt step log index"));
        }
        Ok(Self {
            offset,
            len,
            node: u32_at(12),
            rank: u32_at(16),
            err: buf[20] != 0,
            severity: buf[21],
            crc: u32_at(24),
        })
    }
}
