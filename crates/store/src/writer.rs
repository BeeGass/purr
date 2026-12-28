//! The one thread that writes. It gathers the commits that are waiting into one frame,
//! writes it, syncs once and only then calls them durable.

use std::fs::File;
use std::io::{self, Write};
use std::ops::Range;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Receiver;
use std::thread::{self, JoinHandle};
use std::time::Instant;

use purr_core::ids::BlobId;

use crate::blobs::{Blobs, Source, locked};
use crate::bundles::Bundles;
use crate::format::{
    HEAD, HEADER, Kind, OpenFile, create, header, must, note, patiently, random, seal,
};
use crate::history::{Appender, Keys};
use crate::snapshot::{Cut, Task};

/// Room at the front of a batch for the frame head and the first and last ticket.
pub(crate) const PREFIX: usize = HEAD + 16;

/// Commits that are waiting are written together up to about this size.
const GROUP: usize = 64 << 20;

/// The log is filled with zeros this far ahead. To write over them changes nothing but the
/// data, so a file system that writes in place has less to sync: on ext4 and XFS a commit
/// takes less than half as long as when the file grows with each.
const AHEAD: u64 = 1 << 20;

/// What one commit holds.
#[derive(Debug)]
pub(crate) struct Batch {
    /// [`PREFIX`] free bytes, then the records.
    pub buf: Vec<u8>,
    /// Blobs among the records: name and position of the content in `buf`.
    pub blobs: Vec<(BlobId, usize)>,
    /// Jobs that ended: position of the record in `buf` and what the index needs.
    pub history: Vec<(Range<usize>, Keys)>,
    /// Blobs to keep with those records.
    pub bundles: Vec<BlobId>,
}

impl Default for Batch {
    fn default() -> Self {
        Self {
            buf: vec![0; PREFIX],
            blobs: Vec::new(),
            history: Vec::new(),
            bundles: Vec::new(),
        }
    }
}

impl Batch {
    pub(crate) fn is_empty(&self) -> bool {
        self.buf.len() == PREFIX
    }

    fn absorb(&mut self, next: Self) {
        let shift = self.buf.len() - PREFIX;
        self.buf.extend_from_slice(&next.buf[PREFIX..]);
        let blobs = next.blobs.into_iter();
        self.blobs.extend(blobs.map(|(id, at)| (id, at + shift)));
        let history = next.history.into_iter();
        self.history
            .extend(history.map(|(r, keys)| (r.start + shift..r.end + shift, keys)));
        self.bundles.extend(next.bundles);
    }
}

#[derive(Debug)]
pub(crate) enum Message {
    /// The commit with this ticket.
    Commit(u64, Batch),
    /// Take a snapshot of everything committed so far.
    Snapshot(Box<Cut>),
}

/// How far the writer is, for the controller to read.
#[derive(Debug, Default)]
pub(crate) struct Progress {
    pub durable: AtomicU64,
    pub batches: AtomicU64,
    pub bytes: AtomicU64,
    pub sync_us: AtomicU64,
    /// A snapshot has been ordered and is not finished.
    pub snapshotting: AtomicBool,
    /// Size of the newest snapshot.
    pub snapshot_len: AtomicU64,
}

/// The log segment being written.
#[derive(Debug)]
pub(crate) struct Segment {
    pub file: Arc<OpenFile>,
    /// First ticket it holds.
    pub first: u64,
    pub salt: u32,
    pub len: u64,
    /// There are zeros up to here.
    pub filled: u64,
}

impl Segment {
    /// Creates the segment whose first frame will hold ticket `first`.
    pub(crate) fn create(dir: &Path, first: u64, sync: bool) -> io::Result<Self> {
        let path = Kind::Log.path(dir, first);
        let salt = u32::from_le_bytes(random()?);
        create(&path, sync, |f| {
            f.write_all(&header(Kind::Log, first, salt))
        })?;
        Ok(Self {
            file: Arc::new(OpenFile::open(path)?),
            first,
            salt,
            len: HEADER as u64,
            filled: HEADER as u64,
        })
    }

    /// Writes a frame behind the last one. What a failed attempt leaves there is written over
    /// by the next.
    fn append(&mut self, frame: &[u8]) -> io::Result<()> {
        let file = &self.file.file;
        file.write_all_at(frame, self.len)?;
        let end = self.len + frame.len() as u64;
        if end > self.filled {
            // If there is no room for that, the file grows as it is written.
            self.filled = fill(file, end).unwrap_or(end);
        }
        Ok(())
    }
}

/// Writes zeros from `at` to the next multiple of [`AHEAD`], and says where that is.
fn fill(file: &File, mut at: u64) -> io::Result<u64> {
    let end = at.next_multiple_of(AHEAD);
    let zeros = vec![0; 64 << 10];
    while at < end {
        let some = zeros.len().min((end - at) as usize);
        file.write_all_at(&zeros[..some], at)?;
        at += some as u64;
    }
    Ok(end)
}

pub(crate) struct Writer {
    pub dir: PathBuf,
    pub sync: bool,
    pub log: Segment,
    /// Last ticket written.
    pub last: u64,
    pub history: Appender,
    pub blobs: Arc<Blobs>,
    pub progress: Arc<Progress>,
    pub notify: Box<dyn Fn() + Send>,
    pub bundles: Bundles,
}

impl Writer {
    pub(crate) fn run(mut self, queue: &Receiver<Message>) {
        let mut held = None;
        let mut snapshot = None;
        while let Some(message) = held.take().or_else(|| queue.recv().ok()) {
            match message {
                Message::Commit(mut last, mut batch) => {
                    while batch.buf.len() < GROUP {
                        match queue.try_recv() {
                            Ok(Message::Commit(ticket, more)) => {
                                batch.absorb(more);
                                last = ticket;
                            }
                            Ok(other) => {
                                held = Some(other);
                                break;
                            }
                            Err(_) => break,
                        }
                    }
                    self.write(batch, last);
                }
                Message::Snapshot(cut) => self.start_snapshot(*cut, &mut snapshot),
            }
        }
        if let Some(thread) = snapshot {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=shutdown join of background snapshot thread; fatal I/O errors abort directly
            let _ = thread.join();
        }
    }

    /// Writes the commits up to ticket `last` as one frame.
    fn write(&mut self, mut batch: Batch, last: u64) {
        batch.buf[HEAD..HEAD + 8].copy_from_slice(&(self.last + 1).to_le_bytes());
        batch.buf[HEAD + 8..PREFIX].copy_from_slice(&last.to_le_bytes());
        seal(&mut batch.buf, self.log.salt);
        let log = &Arc::clone(&self.log.file);
        patiently("write", &log.path, || self.log.append(&batch.buf));
        if self.sync {
            let start = Instant::now();
            must(log.file.sync_data(), "sync", &log.path);
            let micros = start.elapsed().as_micros() as u64;
            self.progress.sync_us.fetch_add(micros, Ordering::Relaxed);
        }
        if !batch.blobs.is_empty() {
            let mut blobs = locked(&self.blobs);
            for &(id, at) in &batch.blobs {
                if let Some(place) = blobs.get_mut(&id) {
                    place.source = Source::Disk(Arc::clone(log), self.log.len + at as u64);
                }
            }
        }
        self.log.len += batch.buf.len() as u64;
        self.last = last;
        // Before a snapshot can drop them from the log.
        for &id in &batch.bundles {
            let place = locked(&self.blobs).get(&id).cloned();
            self.bundles.keep_place(id, place.as_ref(), self.sync);
        }
        let records = batch.history.iter();
        let records = records.map(|(range, keys)| (&batch.buf[range.clone()], *keys));
        self.history.append(records, last);
        let progress = &self.progress;
        progress.batches.fetch_add(1, Ordering::Relaxed);
        let bytes = batch.buf.len() as u64;
        progress.bytes.fetch_add(bytes, Ordering::Relaxed);
        progress.durable.store(last, Ordering::Release);
        (self.notify)();
    }

    fn start_snapshot(&mut self, cut: Cut, running: &mut Option<JoinHandle<()>>) {
        // The previous one is over, or this one would not have been ordered.
        if let Some(done) = running.take() {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=reaping already-finished snapshot handle before spawning the next snapshot
            let _ = done.join();
        }
        let history = self.history.sync();
        // What follows the snapshot goes into a new segment.
        if self.log.first <= self.last {
            self.log = patiently("create a log segment in", &self.dir, || {
                Segment::create(&self.dir, self.last + 1, self.sync)
            });
        }
        let task = Task {
            dir: self.dir.clone(),
            sync: self.sync,
            last: self.last,
            history,
            cut,
            blobs: Arc::clone(&self.blobs),
            progress: Arc::clone(&self.progress),
        };
        let thread = thread::Builder::new().name("store-snapshot".into());
        match thread.spawn(move || task.run()) {
            Ok(thread) => *running = Some(thread),
            Err(e) => {
                note(format_args!("no thread for a snapshot: {e}"));
                self.progress.snapshotting.store(false, Ordering::Release);
            }
        }
    }
}
