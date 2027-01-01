//! Sends files to nodes of a job, for `sbcast` and `srun --bcast`, and finds the shared
//! libraries that go with a program.

#[cfg(test)]
mod tests;

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use purr_core::step::{FileSpec, FromStep, Knock, ToStep};
use purr_net::lz4;

use crate::ctl::Target;
use crate::reach;

/// How much goes in one message unless said otherwise.
pub(crate) const BLOCK: usize = 256 << 10;
/// The least and the most one message may carry.
pub(crate) const BLOCKS: (usize, usize) = (4 << 10, 1 << 20);
/// Libraries under these directories are not sent, as `BcastExclude` has it by default.
pub(crate) const EXCLUDE: &str = "/lib,/usr/lib,/lib64,/usr/lib64";

/// Byte and block accounting for one or more file broadcast transfers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TransferStats {
    pub(crate) raw_bytes: u64,
    pub(crate) wire_bytes: u64,
    pub(crate) lz4_blocks: u64,
    pub(crate) raw_blocks: u64,
}

impl TransferStats {
    pub(crate) const fn merge(&mut self, other: Self) {
        self.raw_bytes = self.raw_bytes.saturating_add(other.raw_bytes);
        self.wire_bytes = self.wire_bytes.saturating_add(other.wire_bytes);
        self.lz4_blocks = self.lz4_blocks.saturating_add(other.lz4_blocks);
        self.raw_blocks = self.raw_blocks.saturating_add(other.raw_blocks);
    }

    /// Scales per-node transfer statistics by the number of nodes receiving the payload.
    pub(crate) const fn scale(self, count: u64) -> Self {
        Self {
            raw_bytes: self.raw_bytes.saturating_mul(count),
            wire_bytes: self.wire_bytes.saturating_mul(count),
            lz4_blocks: self.lz4_blocks.saturating_mul(count),
            raw_blocks: self.raw_blocks.saturating_mul(count),
        }
    }

    pub(crate) fn ratio(self) -> f64 {
        if self.wire_bytes == 0 {
            1.0
        } else {
            self.raw_bytes as f64 / self.wire_bytes as f64
        }
    }
}

/// Encodes one file chunk as [`ToStep::StdinLz4`] when LZ4 shrinks it strictly below
/// `chunk.len()`, otherwise falls back to [`ToStep::Stdin`].
pub(crate) fn compress_chunk(chunk: &[u8]) -> (ToStep, bool) {
    if let Ok(raw_len) = u32::try_from(chunk.len()) {
        let compressed = lz4::compress_block(chunk);
        if compressed.len() < chunk.len() {
            return (
                ToStep::StdinLz4 {
                    raw_len,
                    data: compressed,
                },
                true,
            );
        }
    }
    (ToStep::Stdin(chunk.to_vec()), false)
}

/// An error as the C library words it.
pub(crate) fn words(error: &io::Error) -> String {
    let text = error.to_string();
    let end = text.find(" (os error ").unwrap_or(text.len());
    text[..end].to_owned()
}

/// Minimum file size that enables parallel per-chunk LZ4 compression.
const PARALLEL_COMPRESS_THRESHOLD: usize = 512 << 10;

/// Pre-read and optionally LZ4-compressed file payload shared across all target nodes.
#[derive(Clone, Debug)]
pub(crate) struct PreparedFile {
    /// Encoded frames ending with [`ToStep::StdinEnd`].
    pub(crate) frames: Arc<[ToStep]>,
    /// Per-node byte and block counts for one delivered copy.
    pub(crate) stats: TransferStats,
}

impl PreparedFile {
    /// Reads `source` once into `block`-sized frames and compresses each chunk once when
    /// `compress` is enabled.
    pub(crate) fn read(
        source: &Path,
        size: u64,
        block: usize,
        compress: bool,
    ) -> Result<Self, String> {
        let failed = |e: io::Error| words(&e);
        let mut file = File::open(source).map_err(failed)?;
        let chunk_cap = block.clamp(BLOCKS.0, BLOCKS.1);
        let mut raw_chunks = Vec::new();
        let mut left = size;
        while left > 0 {
            let most = chunk_cap.min(usize::try_from(left).unwrap_or(usize::MAX));
            let mut buf = vec![0_u8; most];
            let mut filled = 0_usize;
            while filled < most {
                let n = file.read(&mut buf[filled..most]).map_err(failed)?;
                if n == 0 {
                    break;
                }
                filled += n;
            }
            if filled == 0 {
                break;
            }
            buf.truncate(filled);
            raw_chunks.push(buf);
            left -= filled as u64;
        }

        let mut stats = TransferStats::default();
        let mut frames = Vec::with_capacity(raw_chunks.len() + 1);
        if compress {
            let compressed: Vec<(ToStep, bool, usize)> =
                if size >= PARALLEL_COMPRESS_THRESHOLD as u64 && raw_chunks.len() >= 2 {
                    std::thread::scope(|scope| {
                        let handles: Vec<_> = raw_chunks
                            .into_iter()
                            .map(|chunk| {
                                scope.spawn(move || {
                                    let raw_len = chunk.len();
                                    let (msg, used_lz4) = compress_chunk(&chunk);
                                    (msg, used_lz4, raw_len)
                                })
                            })
                            .collect();
                        handles
                            .into_iter()
                            .map(|handle| {
                                handle
                                    .join()
                                    .map_err(|_| "compression worker failed".to_owned())
                            })
                            .collect::<Result<Vec<_>, _>>()
                    })?
                } else {
                    raw_chunks
                        .into_iter()
                        .map(|chunk| {
                            let raw_len = chunk.len();
                            let (msg, used_lz4) = compress_chunk(&chunk);
                            (msg, used_lz4, raw_len)
                        })
                        .collect()
                };
            for (msg, used_lz4, raw_len) in compressed {
                let wire_len = match &msg {
                    ToStep::StdinLz4 { data, .. } | ToStep::Stdin(data) => data.len(),
                    _ => raw_len,
                };
                stats.raw_bytes = stats.raw_bytes.saturating_add(raw_len as u64);
                stats.wire_bytes = stats.wire_bytes.saturating_add(wire_len as u64);
                if used_lz4 {
                    stats.lz4_blocks = stats.lz4_blocks.saturating_add(1);
                } else {
                    stats.raw_blocks = stats.raw_blocks.saturating_add(1);
                }
                frames.push(msg);
            }
        } else {
            for chunk in raw_chunks {
                let raw_len = chunk.len() as u64;
                stats.raw_bytes = stats.raw_bytes.saturating_add(raw_len);
                stats.wire_bytes = stats.wire_bytes.saturating_add(raw_len);
                stats.raw_blocks = stats.raw_blocks.saturating_add(1);
                frames.push(ToStep::Stdin(chunk));
            }
        }
        frames.push(ToStep::StdinEnd);
        Ok(Self {
            frames: Arc::from(frames),
            stats,
        })
    }
}

/// How files are sent.
#[derive(Clone, Copy)]
pub(crate) struct Sender<'a> {
    pub(crate) home: &'a Target,
    pub(crate) block: usize,
    /// How long a node may take to take more, or to answer.
    pub(crate) patience: Duration,
    /// Compress blocks with LZ4 when doing so reduces wire size.
    pub(crate) compress: bool,
}

impl Sender<'_> {
    /// Sends the content of `source` to a node, to be written as `spec` says.
    pub(crate) fn send(&self, node: &str, spec: &FileSpec, source: &Path) -> Result<(), String> {
        self.send_with_stats(node, spec, source).map(|_| ())
    }

    /// Sends the content of `source` to a node and returns wire-transfer statistics.
    pub(crate) fn send_with_stats(
        &self,
        node: &str,
        spec: &FileSpec,
        source: &Path,
    ) -> Result<TransferStats, String> {
        self.transfer_with_stats(
            node,
            spec.size,
            source,
            &Knock::File(Box::new(spec.clone())),
        )
    }

    pub(crate) fn transfer(
        &self,
        node: &str,
        size: u64,
        source: &Path,
        knock: &Knock,
    ) -> Result<(), String> {
        self.transfer_with_stats(node, size, source, knock)
            .map(|_| ())
    }

    /// Sends a pre-read, pre-compressed [`PreparedFile`] to `node` with `knock`.
    pub(crate) fn send_prepared(
        &self,
        node: &str,
        knock: &Knock,
        prepared: &PreparedFile,
    ) -> Result<TransferStats, String> {
        let failed = |e: io::Error| words(&e);
        let mut conn = reach::connect_queued(self.home, node).map_err(failed)?;
        let stream = conn.stream();
        stream
            .set_read_timeout(Some(self.patience))
            .and_then(|()| stream.set_write_timeout(Some(self.patience)))
            .map_err(failed)?;
        conn.send(knock).map_err(failed)?;
        // A node that refuses says why, and may close before all frames have been sent.
        let sent = (|| {
            let frames = &prepared.frames;
            if frames.len() >= 2 {
                let last_two = frames.len() - 2;
                for frame in &frames[..last_two] {
                    conn.send(frame)?;
                }
                conn.queue(&frames[last_two]);
                conn.send(&frames[last_two + 1])
            } else if let Some(only) = frames.first() {
                conn.send(only)
            } else {
                conn.send(&ToStep::StdinEnd)
            }
        })();
        match conn.recv::<FromStep>() {
            Ok(Some(FromStep::Ended { .. })) => Ok(prepared.stats),
            Ok(Some(FromStep::Refused(why))) => Err(why),
            Ok(_) => Err(sent
                .err()
                .map_or_else(|| "the node hung up".to_owned(), |e| words(&e))),
            Err(e) => Err(words(&e)),
        }
    }

    pub(crate) fn transfer_with_stats(
        &self,
        node: &str,
        size: u64,
        source: &Path,
        knock: &Knock,
    ) -> Result<TransferStats, String> {
        let failed = |e: io::Error| words(&e);
        let mut file = File::open(source).map_err(failed)?;
        let mut conn = reach::connect(self.home, node).map_err(failed)?;
        let stream = conn.stream();
        stream
            .set_read_timeout(Some(self.patience))
            .and_then(|()| stream.set_write_timeout(Some(self.patience)))
            .map_err(failed)?;
        conn.send(knock).map_err(failed)?;
        // A node that refuses says why, and may close before all has been sent.
        let mut stats = TransferStats::default();
        let sent = (|| {
            let mut block = vec![0; self.block.clamp(BLOCKS.0, BLOCKS.1)];
            let mut left = size;
            while left > 0 {
                let most = block.len().min(usize::try_from(left).unwrap_or(usize::MAX));
                let n = file.read(&mut block[..most])?;
                if n == 0 {
                    break;
                }
                let chunk = &block[..n];
                if self.compress {
                    let (msg, used_lz4) = compress_chunk(chunk);
                    let wire_len = match &msg {
                        ToStep::StdinLz4 { data, .. } | ToStep::Stdin(data) => data.len(),
                        _ => chunk.len(),
                    };
                    conn.send(&msg)?;
                    stats.raw_bytes = stats.raw_bytes.saturating_add(n as u64);
                    stats.wire_bytes = stats.wire_bytes.saturating_add(wire_len as u64);
                    if used_lz4 {
                        stats.lz4_blocks = stats.lz4_blocks.saturating_add(1);
                    } else {
                        stats.raw_blocks = stats.raw_blocks.saturating_add(1);
                    }
                } else {
                    conn.send(&ToStep::Stdin(chunk.to_vec()))?;
                    stats.raw_bytes = stats.raw_bytes.saturating_add(n as u64);
                    stats.wire_bytes = stats.wire_bytes.saturating_add(n as u64);
                    stats.raw_blocks = stats.raw_blocks.saturating_add(1);
                }
                left -= n as u64;
            }
            conn.send(&ToStep::StdinEnd)
        })();
        match conn.recv::<FromStep>() {
            Ok(Some(FromStep::Ended { .. })) => Ok(stats),
            Ok(Some(FromStep::Refused(why))) => Err(why),
            // It closed without an answer: what we could not send says why.
            Ok(_) => Err(sent
                .err()
                .map_or_else(|| "the node hung up".to_owned(), |e| words(&e))),
            Err(e) => Err(words(&e)),
        }
    }
}

/// The shared libraries that a program loads, those under the excluded directories left out.
/// A program that is not linked to any, or not a program, has none.
pub(crate) fn libraries(program: &Path, exclude: &str) -> Result<Vec<PathBuf>, String> {
    let said = Command::new("ldd")
        .arg(program)
        .output()
        .map_err(|e| format!("cannot run ldd: {}", words(&e)))?;
    let excluded: Vec<&str> = match exclude {
        e if e.eq_ignore_ascii_case("none") => Vec::new(),
        e => e.split(',').filter(|d| !d.is_empty()).collect(),
    };
    Ok(listed(&String::from_utf8_lossy(&said.stdout), &excluded))
}

/// The files that the output of `ldd` names.
fn listed(said: &str, excluded: &[&str]) -> Vec<PathBuf> {
    let found = said.lines().filter_map(|line| {
        let line = line.trim();
        let path = match line.split_once("=> ") {
            Some((_, found)) => found,
            None => line,
        };
        let path = path.rsplit_once(" (").map_or(path, |p| p.0);
        path.starts_with('/').then(|| PathBuf::from(path))
    });
    found
        .filter(|path| !excluded.iter().any(|dir| path.starts_with(dir)))
        .collect()
}

#[cfg(test)]
mod prepared_tests {
    use super::*;

    #[test]
    fn prepared_file_reads_and_compresses_once_with_accurate_stats() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("payload.bin");
        let payload = vec![0xAB_u8; 1 << 20];
        std::fs::write(&path, &payload).unwrap();

        let compressed = PreparedFile::read(&path, payload.len() as u64, BLOCK, true).unwrap();
        assert_eq!(compressed.stats.raw_bytes, 1 << 20);
        assert_eq!(compressed.stats.lz4_blocks, 4);
        assert!(compressed.stats.wire_bytes < compressed.stats.raw_bytes);
        assert!(matches!(compressed.frames.last(), Some(ToStep::StdinEnd)));
        assert_eq!(compressed.frames.len(), 5);

        let scaled = compressed.stats.scale(64);
        assert_eq!(scaled.raw_bytes, 64 * (1 << 20));
        assert_eq!(scaled.lz4_blocks, 256);

        let raw = PreparedFile::read(&path, payload.len() as u64, BLOCK, false).unwrap();
        assert_eq!(raw.stats.raw_bytes, 1 << 20);
        assert_eq!(raw.stats.wire_bytes, 1 << 20);
        assert_eq!(raw.stats.raw_blocks, 4);
        assert_eq!(raw.stats.lz4_blocks, 0);

        let empty_path = dir.path().join("empty.bin");
        std::fs::write(&empty_path, b"").unwrap();
        let empty = PreparedFile::read(&empty_path, 0, BLOCK, true).unwrap();
        assert_eq!(empty.frames.len(), 1);
        assert!(matches!(empty.frames[0], ToStep::StdinEnd));
        assert_eq!(empty.stats, TransferStats::default());
    }
}
