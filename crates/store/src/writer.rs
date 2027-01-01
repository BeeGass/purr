//! The one thread that writes. It gathers the commits that are waiting into one frame,
//! writes it, syncs once and only then calls them durable.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Write};
use std::ops::Range;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use purr_core::ids::BlobId;

use crate::blobs::{Blobs, Source, locked};
use crate::bundles::Bundles;
use crate::format::{
    GROWTH, HEAD, HEADER, Kind, OpenFile, PREALLOC, create, header, is_full, must, note, patiently,
    random, seal,
};
use crate::history::{Appender, Keys};
use crate::node_history::{NodeAppender, NodeKeys};
use crate::snapshot::{Cut, Task};

/// Optional callback performing a positional durable write (e.g., Linux
/// `pwritev2(..., RWF_DSYNC)`). Returning `Ok(true)` indicates the bytes are already
/// durably synced on stable storage; returning `Ok(false)` requests fallback to
/// `write_all_at` + `sync_data`.
pub type DsyncWriteFn = fn(&File, &[u8], u64) -> io::Result<bool>;

/// Optional quorum-replication fence executed after local WAL persistence and before
/// advancing [`crate::Store::durable`]. Returning `false` fences publication so callers
/// do not acknowledge unreplicated commits.
pub type QuorumGateFn = Arc<dyn Fn() -> bool + Send + Sync>;

/// Room at the front of a batch for the frame head and the first and last ticket.
pub(crate) const PREFIX: usize = HEAD + 16;

/// Commits that are waiting are written together up to about this size.
const GROUP: usize = 64 << 20;

/// Maximum number of reusable batch byte buffers retained in [`BatchPool`].
const BATCH_POOL_MAX: usize = 8;

/// Maximum capacity of a single recycled buffer kept in [`BatchPool`].
const BATCH_POOL_MAX_CAP: usize = 256 << 10;

/// Maximum bounded micro-drain duration (`150 µs`, matching `maxCoalesceSpinUs` in
/// `DAsyncWalAndEventHaOpt.lean`) used only when concurrent burst contention was observed
/// (`absorbed > 0 || prev_batch_coalesced`). Sequential `QD=1` commits never trigger this
/// window (`0 µs` added delay).
const MAX_COALESCE_SPIN: Duration = Duration::from_micros(150);

/// The log is filled with zeros this far ahead. To write over them changes nothing but the
/// data, so a file system that writes in place has less to sync: on ext4 and XFS a commit
/// takes less than half as long as when the file grows with each.
const AHEAD: u64 = GROWTH;

/// Bounded pool of reusable [`Batch`] byte buffers shared between [`crate::Store`] and
/// [`Writer`] to eliminate heap allocation churn on steady-state and burst commits.
#[derive(Debug, Default)]
pub(crate) struct BatchPool {
    free: Mutex<Vec<Vec<u8>>>,
}

impl BatchPool {
    pub(crate) fn take(&self) -> Vec<u8> {
        let reused = locked(&self.free).pop();
        match reused {
            Some(mut buf) => {
                buf.clear();
                buf.resize(PREFIX, 0);
                buf
            }
            None => vec![0; PREFIX],
        }
    }

    pub(crate) fn recycle(&self, mut buf: Vec<u8>) {
        if buf.capacity() > BATCH_POOL_MAX_CAP || buf.capacity() < PREFIX {
            return;
        }
        let mut pool = locked(&self.free);
        if pool.len() >= BATCH_POOL_MAX {
            return;
        }
        buf.clear();
        buf.resize(PREFIX, 0);
        pool.push(buf);
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        locked(&self.free).len()
    }
}

/// What one commit holds.
#[derive(Debug)]
pub(crate) struct Batch {
    /// [`PREFIX`] free bytes, then the records.
    pub buf: Vec<u8>,
    /// Blobs among the records: name and position of the content in `buf`.
    pub blobs: Vec<(BlobId, usize)>,
    /// Jobs that ended: position of the record in `buf` and what the index needs.
    pub history: Vec<(Range<usize>, Keys)>,
    /// Closed node/reservation spans: position of the record in `buf` and time bounds.
    pub node_history: Vec<(Range<usize>, NodeKeys)>,
    /// Blobs to keep with those records.
    pub bundles: Vec<BlobId>,
}

impl Default for Batch {
    fn default() -> Self {
        Self {
            buf: vec![0; PREFIX],
            blobs: Vec::new(),
            history: Vec::new(),
            node_history: Vec::new(),
            bundles: Vec::new(),
        }
    }
}

impl Batch {
    pub(crate) fn with_buf(buf: Vec<u8>) -> Self {
        Self {
            buf,
            blobs: Vec::new(),
            history: Vec::new(),
            node_history: Vec::new(),
            bundles: Vec::new(),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.buf.len() == PREFIX
    }

    fn absorb(&mut self, next: Self) -> Vec<u8> {
        let shift = self.buf.len() - PREFIX;
        self.buf.extend_from_slice(&next.buf[PREFIX..]);
        let blobs = next.blobs.into_iter();
        self.blobs.extend(blobs.map(|(id, at)| (id, at + shift)));
        let history = next.history.into_iter();
        self.history
            .extend(history.map(|(r, keys)| (r.start + shift..r.end + shift, keys)));
        let node_history = next.node_history.into_iter();
        self.node_history
            .extend(node_history.map(|(r, keys)| (r.start + shift..r.end + shift, keys)));
        self.bundles.extend(next.bundles);
        next.buf
    }
}

#[derive(Debug)]
pub(crate) enum Message {
    /// The commit with this ticket, and whether it should flush promptly without
    /// absorbing further queued non-urgent commits.
    Commit {
        ticket: u64,
        batch: Box<Batch>,
        urgent: bool,
    },
    /// Take a snapshot of everything committed so far.
    Snapshot(Box<Cut>),
}

/// Latency and queue-depth telemetry for the store writer thread.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WriterTelemetry {
    /// Maximum microseconds spent in a single `sync_data` call.
    pub sync_max_us: u64,
    /// Cumulative microseconds spent pre-filling the log with zeros.
    pub fill_us: u64,
    /// Maximum microseconds spent in a single zero pre-fill.
    pub fill_max_us: u64,
    /// Commits submitted to the writer queue and not yet durable.
    pub pending_commits: u64,
    /// Cumulative urgent commits durably written to the log.
    pub urgent_commits: u64,
    /// Age in microseconds of the oldest commit currently waiting to become durable.
    pub oldest_pending_age_us: u64,
    /// Reserved compatibility field (always `0`); `FS_NOCOW_FL` is applied on the store
    /// directory by `purr-ctld` before opening the store.
    pub nocow_segments: u64,
}

/// How far the writer is, for the controller to read.
#[derive(Debug, Default)]
pub(crate) struct Progress {
    pub durable: AtomicU64,
    pub batches: AtomicU64,
    pub bytes: AtomicU64,
    pub sync_us: AtomicU64,
    pub sync_max_us: AtomicU64,
    pub fill_us: AtomicU64,
    pub fill_max_us: AtomicU64,
    pub urgent_commits: AtomicU64,
    /// Submitted tickets not yet durable, paired with submission time in strictly increasing order.
    pending: Mutex<VecDeque<(u64, Instant)>>,
    /// A snapshot has been ordered and is not finished.
    pub snapshotting: AtomicBool,
    /// Size of the newest snapshot.
    pub snapshot_len: AtomicU64,
}

impl Progress {
    pub(crate) fn record_submitted(&self, ticket: u64, at: Instant) {
        locked(&self.pending).push_back((ticket, at));
    }

    pub(crate) fn record_flushed(&self, last: u64, urgent: bool) {
        if urgent {
            self.urgent_commits.fetch_add(1, Ordering::Relaxed);
        }
        let mut pending = locked(&self.pending);
        while pending.front().is_some_and(|&(ticket, _)| ticket <= last) {
            if pending.pop_front().is_none() {
                break;
            }
        }
    }

    pub(crate) fn record_sync(&self, elapsed: Duration) {
        let micros = micros_u64(elapsed);
        self.sync_us.fetch_add(micros, Ordering::Relaxed);
        self.sync_max_us.fetch_max(micros, Ordering::Relaxed);
    }

    pub(crate) fn telemetry(&self) -> WriterTelemetry {
        let (pending_commits, oldest_pending_age_us) = {
            let pending = locked(&self.pending);
            let age = pending
                .front()
                .map_or(0, |&(_, at)| micros_u64(at.elapsed()));
            (pending.len() as u64, age)
        };
        WriterTelemetry {
            sync_max_us: self.sync_max_us.load(Ordering::Relaxed),
            fill_us: self.fill_us.load(Ordering::Relaxed),
            fill_max_us: self.fill_max_us.load(Ordering::Relaxed),
            pending_commits,
            urgent_commits: self.urgent_commits.load(Ordering::Relaxed),
            oldest_pending_age_us,
            nocow_segments: 0,
        }
    }
}

fn micros_u64(elapsed: Duration) -> u64 {
    u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX)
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

// The writer uses an open descriptor, while the replication scanner opens the
// segment by name. A replacement file at that path cannot vouch for this write.
fn still_named(log: &OpenFile, end: u64) -> bool {
    let (Ok(open), Ok(named)) = (log.file.metadata(), std::fs::symlink_metadata(&log.path)) else {
        return false;
    };
    named.is_file() && named.len() >= end && (open.dev(), open.ino()) == (named.dev(), named.ino())
}

impl Segment {
    /// Creates the segment whose first frame will hold ticket `first`, pre-zeroing up to
    /// [`PREALLOC`] bytes up front so early commits overwrite allocated blocks below `i_size`.
    ///
    /// Note: `purr-store` does not depend on `purr-sys` (and forbids `unsafe` code), so
    /// `FS_NOCOW_FL` is inherited from the store directory configured via
    /// `purr_sys::nocow::set_nocow_dir` before opening the store.
    pub(crate) fn create(dir: &Path, first: u64, sync: bool) -> io::Result<Self> {
        Self::create_with_extent(dir, first, sync, PREALLOC)
    }

    /// Creates a log segment pre-zeroed up to `initial_extent` bytes (at least [`HEADER`]).
    ///
    /// If the filesystem runs out of space while pre-zeroing after the header is written,
    /// `filled` records the exact byte offset written so commits degrade cleanly instead of
    /// failing before the log is full.
    pub(crate) fn create_with_extent(
        dir: &Path,
        first: u64,
        sync: bool,
        initial_extent: u64,
    ) -> io::Result<Self> {
        let path = Kind::Log.path(dir, first);
        let salt = u32::from_le_bytes(random()?);
        let target = initial_extent.max(HEADER as u64);
        let mut filled = HEADER as u64;
        create(&path, sync, |f| {
            f.write_all(&header(Kind::Log, first, salt))?;
            f.flush()?;
            filled = match fill_range(f.get_ref(), HEADER as u64, target) {
                Ok(end) => end,
                Err(e) if is_full(&e) => HEADER as u64,
                Err(e) => return Err(e),
            };
            Ok(())
        })?;
        Ok(Self {
            file: Arc::new(OpenFile::open(path)?),
            first,
            salt,
            len: HEADER as u64,
            filled,
        })
    }

    /// Writes a frame behind the last one. What a failed attempt leaves there is written over
    /// by the next. When `prefill` is true and the frame passes the zero-filled tail, zeros
    /// are written up to the next [`AHEAD`] boundary and the elapsed microseconds are returned.
    /// Skipping pre-fill on urgent commits is recovery-safe: `Frames::next` stops on EOF as
    /// well as trailing zeros, torn writes still fail salted frame CRCs and truncate at the
    /// frame start, and `filled` advances only to `end` so the next non-urgent commit restores
    /// the pre-filled tail.
    fn append(&mut self, frame: &[u8], prefill: bool) -> io::Result<u64> {
        let file = &self.file.file;
        file.write_all_at(frame, self.len)?;
        let end = self.len + frame.len() as u64;
        let mut fill_us = 0;
        if end > self.filled {
            if prefill {
                let start = Instant::now();
                // If there is no room for that, the file grows as it is written.
                self.filled = fill(file, end).unwrap_or(end);
                fill_us = micros_u64(start.elapsed());
            } else {
                self.filled = end;
            }
        }
        Ok(fill_us)
    }
}

/// Writes zeros from `at` to the next multiple of [`AHEAD`], and says where that is.
fn fill(file: &File, at: u64) -> io::Result<u64> {
    fill_range(file, at, at.next_multiple_of(AHEAD))
}

/// Writes zeros over `at..end`, stopping early on `ENOSPC`/`EDQUOT` and returning the offset
/// actually reached.
fn fill_range(file: &File, mut at: u64, end: u64) -> io::Result<u64> {
    if at >= end {
        return Ok(at);
    }
    let zeros = vec![0_u8; 64 << 10];
    while at < end {
        let some = zeros.len().min((end - at) as usize);
        match file.write_all_at(&zeros[..some], at) {
            Ok(()) => at += some as u64,
            Err(e) if is_full(&e) || e.kind() == io::ErrorKind::FileTooLarge => return Ok(at),
            Err(e) => return Err(e),
        }
    }
    Ok(end)
}

pub(crate) struct Writer {
    pub dir: PathBuf,
    pub sync: bool,
    pub dsync_write: Option<DsyncWriteFn>,
    pub quorum_gate: Option<QuorumGateFn>,
    pub pool: Arc<BatchPool>,
    pub log: Segment,
    /// Last ticket written.
    pub last: u64,
    pub history: Appender,
    pub node_history: NodeAppender,
    pub blobs: Arc<Blobs>,
    pub progress: Arc<Progress>,
    pub notify: Box<dyn Fn() + Send>,
    pub bundles: Bundles,
}

enum DrainOutcome {
    Absorbed,
    Empty,
    Held,
    Disconnected,
}

struct PendingBatch {
    batch: Batch,
    last: u64,
    urgent: bool,
    absorbed: usize,
}

impl PendingBatch {
    fn try_absorb(
        &mut self,
        queue: &Receiver<Message>,
        pool: &BatchPool,
        held: &mut Option<Message>,
    ) -> DrainOutcome {
        match queue.try_recv() {
            Ok(Message::Commit {
                ticket,
                batch: more,
                urgent: more_urgent,
            }) => {
                let recycled = self.batch.absorb(*more);
                pool.recycle(recycled);
                self.last = ticket;
                self.urgent = more_urgent;
                self.absorbed = self.absorbed.saturating_add(1);
                DrainOutcome::Absorbed
            }
            Ok(other @ Message::Snapshot(_)) => {
                *held = Some(other);
                DrainOutcome::Held
            }
            Err(TryRecvError::Empty) => DrainOutcome::Empty,
            Err(TryRecvError::Disconnected) => DrainOutcome::Disconnected,
        }
    }
}

impl Writer {
    pub(crate) fn run(mut self, queue: &Receiver<Message>) {
        let mut held = None;
        let mut snapshot = None;
        let mut prev_batch_coalesced = false;
        while let Some(message) = held.take().or_else(|| queue.recv().ok()) {
            match message {
                Message::Commit {
                    ticket: last,
                    batch,
                    urgent,
                } => {
                    let mut pending = PendingBatch {
                        batch: *batch,
                        last,
                        urgent,
                        absorbed: 0,
                    };
                    let mut disconnected = false;
                    while !pending.urgent && pending.batch.buf.len() < GROUP {
                        match pending.try_absorb(queue, &self.pool, &mut held) {
                            DrainOutcome::Absorbed => {}
                            DrainOutcome::Empty | DrainOutcome::Held => break,
                            DrainOutcome::Disconnected => {
                                disconnected = true;
                                break;
                            }
                        }
                    }
                    let burst_active = self.sync && (pending.absorbed > 0 || prev_batch_coalesced);
                    if !pending.urgent
                        && pending.batch.buf.len() < GROUP
                        && held.is_none()
                        && !disconnected
                        && burst_active
                    {
                        let deadline = Instant::now() + MAX_COALESCE_SPIN;
                        while Instant::now() < deadline {
                            thread::yield_now();
                            match pending.try_absorb(queue, &self.pool, &mut held) {
                                DrainOutcome::Absorbed => {
                                    if pending.urgent || pending.batch.buf.len() >= GROUP {
                                        break;
                                    }
                                }
                                DrainOutcome::Empty => {}
                                DrainOutcome::Held | DrainOutcome::Disconnected => break,
                            }
                        }
                    }
                    self.write(pending.batch, pending.last, pending.urgent);
                    prev_batch_coalesced = pending.absorbed > 0;
                }
                Message::Snapshot(cut) => {
                    self.start_snapshot(*cut, &mut snapshot);
                }
            }
        }
        if let Some(thread) = snapshot {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=shutdown join of background snapshot thread; fatal I/O errors abort directly
            let _ = thread.join();
        }
    }

    /// Writes the commits up to ticket `last` as one frame.
    fn write(&mut self, mut batch: Batch, last: u64, urgent: bool) {
        batch.buf[HEAD..HEAD + 8].copy_from_slice(&(self.last + 1).to_le_bytes());
        batch.buf[HEAD + 8..PREFIX].copy_from_slice(&last.to_le_bytes());
        seal(&mut batch.buf, self.log.salt);
        let log = &Arc::clone(&self.log.file);
        let end = self.log.len.checked_add(batch.buf.len() as u64);
        let mut used_dsync = false;
        if self.sync
            && end.is_some_and(|e| e <= self.log.filled)
            && let Some(dsync_fn) = self.dsync_write
        {
            let start = Instant::now();
            let ok = patiently("write", &log.path, || {
                dsync_fn(&log.file, &batch.buf, self.log.len)
            });
            if ok {
                self.progress.record_sync(start.elapsed());
                used_dsync = true;
            }
        }
        if !used_dsync {
            let fill_us = patiently("write", &log.path, || self.log.append(&batch.buf, !urgent));
            if fill_us > 0 {
                self.progress.fill_us.fetch_add(fill_us, Ordering::Relaxed);
                self.progress
                    .fill_max_us
                    .fetch_max(fill_us, Ordering::Relaxed);
            }
            if self.sync {
                let start = Instant::now();
                must(log.file.sync_data(), "sync", &log.path);
                self.progress.record_sync(start.elapsed());
            }
        }
        if !batch.blobs.is_empty() {
            let mut blobs = locked(&self.blobs);
            for &(id, at) in &batch.blobs {
                if let Some(place) = blobs.get_mut(&id) {
                    place.source = Source::Disk(Arc::clone(log), self.log.len + at as u64);
                }
            }
        }
        let bytes = batch.buf.len() as u64;
        self.log.len += bytes;
        self.last = last;
        // Before a snapshot can drop them from the log.
        for &id in &batch.bundles {
            let place = locked(&self.blobs).get(&id).cloned();
            self.bundles.keep_place(id, place.as_ref(), self.sync);
        }
        let records = batch.history.iter();
        let records = records.map(|(range, keys)| (&batch.buf[range.clone()], *keys));
        self.history.append(records, last);
        let node_records = batch.node_history.iter();
        let node_records = node_records.map(|(range, keys)| (&batch.buf[range.clone()], *keys));
        self.node_history.append(node_records, last);
        self.pool.recycle(batch.buf);
        let progress = &self.progress;
        progress.batches.fetch_add(1, Ordering::Relaxed);
        progress.bytes.fetch_add(bytes, Ordering::Relaxed);
        let quorum_ok = self.quorum_gate.as_ref().is_none_or(|gate| {
            still_named(log, self.log.len) && gate() && still_named(log, self.log.len)
        });
        if quorum_ok {
            progress.record_flushed(last, urgent);
            progress.durable.store(last, Ordering::Release);
            (self.notify)();
        } else {
            note(format_args!(
                "quorum replication not confirmed, fencing ticket {last}"
            ));
        }
    }

    /// Starts a snapshot thread and rotates to a new WAL segment when needed.
    fn start_snapshot(&mut self, cut: Cut, running: &mut Option<JoinHandle<()>>) {
        // The previous one is over, or this one would not have been ordered.
        if let Some(done) = running.take() {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=reaping already-finished snapshot handle before spawning the next snapshot
            let _ = done.join();
        }
        let (history, unsynced) = self.history.cut();
        let (node_history, of_nodes) = self.node_history.cut();
        // What follows the snapshot goes into a new segment.
        if self.log.first <= self.last {
            self.log = patiently("create a log segment in", &self.dir, || {
                Segment::create(&self.dir, self.last + 1, self.sync)
            });
        }
        let task = Arc::new(Task {
            dir: self.dir.clone(),
            sync: self.sync,
            last: self.last,
            history,
            node_history,
            unsynced: [unsynced, of_nodes],
            cut,
            blobs: Arc::clone(&self.blobs),
            progress: Arc::clone(&self.progress),
        });
        let theirs = Arc::clone(&task);
        let thread = thread::Builder::new()
            .name("store-snapshot".into())
            .stack_size(512 << 10);
        match thread.spawn(move || theirs.run()) {
            Ok(thread) => *running = Some(thread),
            Err(e) => {
                note(format_args!("no thread for a snapshot: {e}"));
                task.sync_history();
                self.progress.snapshotting.store(false, Ordering::Release);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::mpsc;

    use super::*;

    fn test_batch(payload: &[u8]) -> Batch {
        let mut batch = Batch::default();
        batch.buf.extend_from_slice(payload);
        batch
    }

    #[test]
    fn quorum_must_confirm_the_writers_own_segment() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let progress = Arc::new(Progress::default());
        let (tx, rx) = mpsc::channel();
        let mut writer = test_writer(dir.path(), true, Arc::clone(&progress), move || {
            tx.send(()).unwrap();
        });
        let path = writer.log.file.path.clone();
        let actual = dir.path().join("original");
        let stale = dir.path().join("stale");
        std::fs::copy(&path, &stale)?;
        let replace = {
            let actual = actual.clone();
            let path = path.clone();
            move || {
                std::fs::rename(&path, &actual).unwrap();
                std::fs::rename(&stale, &path).unwrap();
                true
            }
        };
        writer.quorum_gate = Some(Arc::new(replace));
        writer.write(test_batch(b"swapped-during-scan"), 1, false);
        assert_eq!(progress.durable.load(Ordering::Acquire), 0);
        assert!(rx.try_recv().is_err());
        writer.quorum_gate = Some(Arc::new(|| panic!("wrong segment reached the gate")));
        writer.write(test_batch(b"already-replaced"), 2, false);
        assert_eq!(progress.durable.load(Ordering::Acquire), 0);
        assert!(rx.try_recv().is_err());
        std::fs::rename(&actual, &path)?;
        writer.quorum_gate = Some(Arc::new(|| true));
        writer.write(test_batch(b"confirmed"), 3, false);
        assert_eq!(progress.durable.load(Ordering::Acquire), 3);
        rx.try_recv().unwrap();
        assert_eq!(count_wal_frames(&path)?, 3);
        Ok(())
    }

    fn test_writer(
        dir: &Path,
        sync: bool,
        progress: Arc<Progress>,
        notify: impl Fn() + Send + 'static,
    ) -> Writer {
        let log = Segment::create(dir, 1, sync).expect("creates log segment");
        let history =
            Appender::open(dir, sync, 4 << 10, (0, 0), &BTreeSet::new()).expect("opens history");
        let node_history = NodeAppender::open(dir, sync, 4 << 10, (0, 0), &BTreeSet::new())
            .expect("opens node history");
        Writer {
            dir: dir.into(),
            sync,
            dsync_write: None,
            quorum_gate: None,
            pool: Arc::new(BatchPool::default()),
            log,
            last: 0,
            history,
            node_history,
            blobs: Arc::new(Mutex::default()),
            progress,
            notify: Box::new(notify),
            bundles: Bundles::new(dir),
        }
    }

    fn count_wal_frames(path: &Path) -> io::Result<usize> {
        use crate::format::{Frames, Next};
        let mut frames = Frames::open(path, Kind::Log, 1).map_err(io::Error::other)?;
        let mut count = 0_usize;
        loop {
            match frames.next()? {
                Next::Frame(_) => count += 1,
                Next::End => return Ok(count),
                Next::Bad(offset) => {
                    return Err(io::Error::other(format!("corrupt frame at {offset}")));
                }
            }
        }
    }

    type CommitSnapshot = (u64, u64, u64, u64, u64);

    fn run_commit_sequence(commits: &[(u64, &[u8], bool)]) -> (Arc<Progress>, Vec<CommitSnapshot>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let progress = Arc::new(Progress::default());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_writer = Arc::clone(&seen);
        let progress_writer = Arc::clone(&progress);
        let writer = test_writer(dir.path(), false, Arc::clone(&progress), move || {
            let t = progress_writer.telemetry();
            locked(&seen_writer).push((
                progress_writer.durable.load(Ordering::Acquire),
                progress_writer.batches.load(Ordering::Relaxed),
                progress_writer.bytes.load(Ordering::Relaxed),
                t.urgent_commits,
                t.pending_commits,
            ));
        });

        let (tx, rx) = mpsc::channel();
        let now = Instant::now();
        for &(ticket, payload, urgent) in commits {
            progress.record_submitted(ticket, now);
            tx.send(Message::Commit {
                ticket,
                batch: Box::new(test_batch(payload)),
                urgent,
            })
            .expect("enqueues commit");
        }
        drop(tx);
        writer.run(&rx);
        let snapshots = locked(&seen).clone();
        (progress, snapshots)
    }

    #[test]
    fn urgent_commit_flushes_without_absorbing_non_urgent_commits() {
        let b1_len = (PREFIX + b"urgent-1".len()) as u64;
        let grouped_len =
            ((PREFIX + b"normal-2".len()) + b"normal-3".len() + b"normal-4".len()) as u64;
        let (progress, snapshots) = run_commit_sequence(&[
            (1, b"urgent-1", true),
            (2, b"normal-2", false),
            (3, b"normal-3", false),
            (4, b"normal-4", false),
        ]);
        assert_eq!(
            snapshots,
            vec![(1, 1, b1_len, 1, 3), (4, 2, b1_len + grouped_len, 1, 0),]
        );
        let final_t = progress.telemetry();
        assert_eq!(final_t.pending_commits, 0);
        assert_eq!(final_t.urgent_commits, 1);
        assert_eq!(final_t.oldest_pending_age_us, 0);
    }

    #[test]
    fn non_urgent_batch_stops_absorbing_after_urgent_commit() {
        let (_progress, snapshots) = run_commit_sequence(&[
            (1, b"payload", false),
            (2, b"payload", true),
            (3, b"payload", false),
            (4, b"payload", false),
        ]);
        let projected: Vec<_> = snapshots
            .into_iter()
            .map(|(durable, batches, _bytes, urgent, pending)| (durable, batches, urgent, pending))
            .collect();
        assert_eq!(projected, vec![(2, 1, 1, 2), (4, 2, 1, 0)]);
    }

    #[test]
    fn urgent_commit_skips_prefill_until_non_urgent_commit_restores_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let progress = Arc::new(Progress::default());
        let mut writer = test_writer(dir.path(), false, Arc::clone(&progress), || {});
        writer.log = Segment::create_with_extent(dir.path(), 1, false, HEADER as u64)
            .expect("creates minimal log segment");

        let first = test_batch(b"urgent");
        let first_end = HEADER as u64 + first.buf.len() as u64;
        writer.write(first, 1, true);
        assert_eq!(writer.log.filled, first_end);
        assert_eq!(
            writer.log.file.file.metadata().expect("metadata").len(),
            first_end
        );
        let after_urgent = progress.telemetry();
        assert_eq!(after_urgent.fill_us, 0);
        assert_eq!(after_urgent.fill_max_us, 0);
        assert_eq!(after_urgent.urgent_commits, 1);

        let second = test_batch(b"normal");
        let second_end = first_end + second.buf.len() as u64;
        writer.write(second, 2, false);
        let expected_filled = second_end.next_multiple_of(AHEAD);
        assert_eq!(writer.log.filled, expected_filled);
        assert_eq!(
            writer.log.file.file.metadata().expect("metadata").len(),
            expected_filled
        );
        let after_normal = progress.telemetry();
        assert!(
            after_normal.fill_max_us <= after_normal.fill_us,
            "{after_normal:?}"
        );
        assert_eq!(after_normal.urgent_commits, 1);
    }

    #[test]
    fn wal_segment_upfront_nocow_prezero_verified() -> io::Result<()> {
        use std::io::Read as _;

        use crate::format::{Frames, Next};

        let dir = tempfile::tempdir()?;
        let progress = Arc::new(Progress::default());
        let mut writer = test_writer(dir.path(), true, Arc::clone(&progress), || {});

        // Fresh segment is pre-zeroed up to PREALLOC before the first record append.
        assert_eq!(writer.log.len, HEADER as u64);
        assert_eq!(writer.log.filled, PREALLOC);
        assert_eq!(writer.log.file.file.metadata()?.len(), PREALLOC);
        let mut bytes = Vec::new();
        File::open(&writer.log.file.path)?.read_to_end(&mut bytes)?;
        assert_eq!(bytes.len() as u64, PREALLOC);
        assert!(bytes[HEADER..].iter().all(|&b| b == 0));

        // Recovery treats a freshly pre-zeroed empty segment as clean EOF.
        let mut empty_frames =
            Frames::open(&writer.log.file.path, Kind::Log, 1).map_err(io::Error::other)?;
        assert!(matches!(empty_frames.next()?, Next::End));

        // Early commits overwrite pre-zeroed bytes in place with zero fill work or i_size growth.
        writer.write(test_batch(b"commit-one"), 1, false);
        writer.write(test_batch(b"commit-two"), 2, true);
        assert_eq!(writer.log.filled, PREALLOC);
        assert_eq!(writer.log.file.file.metadata()?.len(), PREALLOC);
        let telemetry = progress.telemetry();
        assert_eq!(telemetry.fill_us, 0);
        assert_eq!(telemetry.fill_max_us, 0);
        assert_eq!(telemetry.urgent_commits, 1);
        assert_eq!(telemetry.nocow_segments, 0);

        // Crossing PREALLOC extends on the GROWTH boundary and keeps CRC framing intact.
        let large_payload = vec![b'z'; PREALLOC as usize];
        writer.write(test_batch(&large_payload), 3, false);
        assert!(writer.log.filled > PREALLOC);
        assert_eq!(writer.log.filled % GROWTH, 0);
        assert_eq!(writer.log.file.file.metadata()?.len(), writer.log.filled);

        assert_eq!(count_wal_frames(&writer.log.file.path)?, 3);
        Ok(())
    }

    #[test]
    fn oldest_pending_age_tracks_oldest_unflushed_commit() {
        let progress = Progress::default();
        let now = Instant::now();
        let older = now
            .checked_sub(Duration::from_secs(5))
            .expect("monotonic clock past 5s");
        let newer = now
            .checked_sub(Duration::from_secs(1))
            .expect("monotonic clock past 1s");

        progress.record_submitted(1, older);
        progress.record_submitted(2, newer);
        let t_two = progress.telemetry();
        assert_eq!(t_two.pending_commits, 2);
        assert!(t_two.oldest_pending_age_us >= 4_500_000, "{t_two:?}");

        progress.record_flushed(1, false);
        let t_one = progress.telemetry();
        assert_eq!(t_one.pending_commits, 1);
        assert!(t_one.oldest_pending_age_us >= 900_000, "{t_one:?}");
        assert!(
            t_one.oldest_pending_age_us < t_two.oldest_pending_age_us,
            "{t_one:?} vs {t_two:?}"
        );

        progress.record_flushed(2, true);
        let t_done = progress.telemetry();
        assert_eq!(t_done.pending_commits, 0);
        assert_eq!(t_done.oldest_pending_age_us, 0);
        assert_eq!(t_done.urgent_commits, 1);
    }

    #[test]
    fn dsync_write_fast_path_fallback_growth_and_pool_recycle() -> io::Result<()> {
        use std::sync::atomic::AtomicUsize;

        static CALLS: AtomicUsize = AtomicUsize::new(0);
        static MODE: AtomicUsize = AtomicUsize::new(0);
        fn fake_dsync(file: &File, data: &[u8], offset: u64) -> io::Result<bool> {
            CALLS.fetch_add(1, Ordering::SeqCst);
            if MODE.load(Ordering::SeqCst) == 0 {
                file.write_all_at(data, offset)?;
                file.sync_data()?;
                Ok(true)
            } else {
                Ok(false)
            }
        }

        CALLS.store(0, Ordering::SeqCst);
        MODE.store(0, Ordering::SeqCst);

        let dir = tempfile::tempdir()?;
        let progress = Arc::new(Progress::default());
        let mut writer = test_writer(dir.path(), true, Arc::clone(&progress), || {});
        writer.dsync_write = Some(fake_dsync);
        let pool = Arc::clone(&writer.pool);

        // Pre-allocated commit takes the single-syscall dsync path and recycles its buffer.
        writer.write(test_batch(b"dsync-hit"), 1, false);
        assert_eq!(CALLS.load(Ordering::SeqCst), 1);
        assert_eq!(pool.len(), 1);
        assert_eq!(progress.durable.load(Ordering::Acquire), 1);

        // Returning Ok(false) cleanly falls back to append + sync_data.
        MODE.store(1, Ordering::SeqCst);
        writer.write(test_batch(b"dsync-fallback"), 2, false);
        assert_eq!(CALLS.load(Ordering::SeqCst), 2);
        assert_eq!(progress.durable.load(Ordering::Acquire), 2);

        // Crossing filled boundary bypasses dsync so i_size extension gets fdatasync.
        MODE.store(0, Ordering::SeqCst);
        let big = vec![b'g'; PREALLOC as usize];
        writer.write(test_batch(&big), 3, false);
        assert_eq!(CALLS.load(Ordering::SeqCst), 2, "growth must skip dsync");
        assert!(writer.log.filled > PREALLOC);
        assert_eq!(progress.durable.load(Ordering::Acquire), 3);

        // Quorum gate returning false fences durable advancement.
        writer.quorum_gate = Some(Arc::new(|| false));
        writer.write(test_batch(b"fenced"), 4, false);
        assert_eq!(progress.durable.load(Ordering::Acquire), 3);

        // Once quorum gate succeeds, durable advances past the previously fenced commit.
        writer.quorum_gate = Some(Arc::new(|| true));
        writer.write(test_batch(b"quorum-ok"), 5, false);
        assert_eq!(progress.durable.load(Ordering::Acquire), 5);

        // Verify all 5 frames recover cleanly.
        assert_eq!(count_wal_frames(&writer.log.file.path)?, 5);
        Ok(())
    }
}
