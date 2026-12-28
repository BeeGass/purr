//! The output already meets in srun. Commit complete lines in the order received,
//! including a final unterminated line from each stream when the step ends.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;

use purr_core::msg::RunInfo;

use super::format::{Entry, Header, MAX_LINE, severity};
use super::{Identity, invalid, open, state_home};

/// The last fragment of each stream may have to wait for the next message. Bound the
/// aggregate too, so a large job cannot make its client buffer a megabyte for every rank.
const PENDING: usize = 8 << 20;
type Stream = (u32, u32, bool);

pub(crate) struct Capture {
    index: File,
    entries: Vec<u8>,
    data: BufWriter<File>,
    nodes: HashMap<String, u32>,
    offset: u64,
    partial: BTreeMap<Stream, Vec<u8>>,
    waiting: usize,
    labelled: bool,
}

impl Capture {
    pub(crate) fn start(info: &RunInfo, step: u32, labelled: bool) -> io::Result<Box<Self>> {
        let header = Header {
            identity: Identity {
                cluster: info.cluster.clone(),
                run: info.run,
                started: info.started,
            },
            step,
            nodes: info.peers.iter().map(|peer| peer.name.clone()).collect(),
        };
        Self::create(&state_home()?, &header, labelled).map(Box::new)
    }

    pub(super) fn create(base: &Path, header: &Header, labelled: bool) -> io::Result<Self> {
        let dir = header.identity.directory(base, true)?;
        // Exclusive creation prevents a second writer from replacing any earlier output.
        let data = BufWriter::new(open(&dir, header.step, "data", true)?);
        let mut index = open(&dir, header.step, "idx", true)?;
        header.write(&mut index)?;
        index.flush()?;
        File::open(dir)?.sync_all()?;
        let nodes = header.nodes.iter().cloned().zip(0..).collect();
        Ok(Self {
            index,
            entries: Vec::new(),
            data,
            nodes,
            offset: 0,
            partial: BTreeMap::new(),
            waiting: 0,
            labelled,
        })
    }

    /// Write the payload before making its offset visible to readers.
    fn line(&mut self, stream: Stream, bytes: &[u8]) -> io::Result<()> {
        let (node, rank, err) = stream;
        let text = if self.labelled {
            bytes.splitn(2, |b| *b == b':').nth(1).unwrap_or(bytes)
        } else {
            bytes
        };
        let entry = Entry {
            offset: self.offset,
            len: bytes.len() as u32,
            node,
            rank,
            err,
            severity: severity(text),
            crc: crc32c::crc32c(bytes),
        };
        self.data.write_all(bytes)?;
        self.entries.extend_from_slice(&entry.encode());
        self.offset += bytes.len() as u64;
        if self.entries.len() >= 64 << 10 {
            self.publish()?;
        }
        Ok(())
    }

    fn publish(&mut self) -> io::Result<()> {
        self.data.flush()?;
        self.index.write_all(&self.entries)?;
        self.entries.clear();
        Ok(())
    }

    pub(crate) fn record(
        &mut self,
        node: &str,
        rank: u32,
        err: bool,
        bytes: &[u8],
    ) -> io::Result<()> {
        let node = self
            .nodes
            .get(node)
            .copied()
            .ok_or_else(|| invalid("unknown node in step output"))?;
        let key = (node, rank, err);
        let mut held = self.partial.remove(&key).unwrap_or_default();
        self.waiting -= held.len();
        for mut part in bytes.split_inclusive(|b| *b == b'\n') {
            if held.is_empty() && part.len() <= MAX_LINE && part.ends_with(b"\n") {
                self.line(key, part)?;
                continue;
            }
            while !part.is_empty() {
                let room = MAX_LINE.min(PENDING - self.waiting) - held.len();
                let (head, tail) = part.split_at(part.len().min(room));
                held.extend_from_slice(head);
                if held.len() == MAX_LINE
                    || self.waiting + held.len() >= PENDING
                    || held.ends_with(b"\n")
                {
                    self.line(key, &held)?;
                    held.clear();
                }
                part = tail;
            }
        }
        if !held.is_empty() {
            self.waiting += held.len();
            if held.capacity() > held.len() * 2 {
                held.shrink_to_fit();
            }
            self.partial.insert(key, held);
        }
        self.publish()
    }

    /// The seal distinguishes normal completion from a truncated or interrupted capture.
    pub(crate) fn finish(mut self) -> io::Result<()> {
        for (key, held) in std::mem::take(&mut self.partial) {
            self.line(key, &held)?;
        }
        self.publish()?;
        self.data.get_ref().sync_all()?;
        let seal = Entry {
            offset: self.offset,
            ..Entry::default()
        };
        self.index.write_all(&seal.encode())?;
        self.index.sync_all()
    }
}
