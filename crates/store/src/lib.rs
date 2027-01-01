//! The controller's memory: write-ahead log, snapshots, blobs and job history.
//!
//! [`Store::open`] recovers the state from the newest snapshot and the log after it. Events,
//! blobs and records of finished jobs are appended to the next commit; [`Store::commit`]
//! hands it to a writer thread, which writes and syncs whatever has gathered, and
//! [`Store::durable`] says how far that got. Snapshots are written in the background so
//! that old log segments can go.
//!
//! One process at a time holds the directory, by a file lock. Local file systems (ext4,
//! XFS, btrfs, ZFS) work. NFS works if its locks are kept by the server and its export is
//! synchronous; a mount that keeps locks local is refused. Whether the export is
//! synchronous cannot be seen from a client, and a host cut off for longer than the NFS
//! lease can lose its lock to another.

mod blobs;
mod bundles;
mod format;
mod front;
pub mod ha;
mod history;
mod journal;
pub use journal::{Journal, RETAINED};
mod node_history;
mod recover;
mod snapshot;
pub mod timeline;
mod writer;

use std::fmt;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use purr_core::event::Event;
use purr_core::ids::BlobId;
use purr_core::job::Job;
use purr_core::node_history::HistoryEntry;
use purr_core::spec::BUNDLE_LABEL;
use purr_core::state::State;

pub use bundles::Bundles;
pub use history::History;
pub use node_history::NodeHistory;
pub use writer::{DsyncWriteFn, QuorumGateFn, WriterTelemetry};

use blobs::{Blobs, Place, Source, locked};
use format::{BLOB, EVENT, HISTORY, NODE_HISTORY, RECORD, encode, fatal, record};
use front::Front;
pub use front::binding::runtime_owner;
use history::Keys;
use node_history::NodeKeys;
use snapshot::Cut;
use writer::{Batch, BatchPool, Message, PREFIX, Progress, Writer};

/// Commits that may wait for the writer before [`Store::commit`] blocks.
/// Kept compact (`512` boxed slots ≈ `16 KiB`) so an idle daemon does not reserve a
/// `720 KiB` anonymous channel buffer.
const QUEUE: usize = 512;

// EXHAUSTIVE-CLOSED-DOMAIN: workspace-internal config struct constructed via struct literals
/// How the store behaves.
#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// Sync to disk before a commit counts as durable.
    pub sync: bool,
    /// Bytes of log after which a snapshot is taken.
    pub snapshot_after: u64,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            sync: true,
            snapshot_after: 64 << 20,
        }
    }
}

/// What has to happen to a commit before it counts.
#[derive(Default)]
pub struct Commits<'a> {
    /// Confirms a copy elsewhere before [`Store::durable`] counts a commit.
    pub gate: Option<QuorumGateFn>,
    /// A directory in memory, which lives as long as the machine does. With it
    /// [`Store::written`] counts a commit at once.
    pub front: Option<&'a Path>,
}

/// Why the store cannot be used.
#[non_exhaustive]
#[derive(Debug)]
pub enum StoreError {
    /// A file operation failed.
    Io(PathBuf, io::Error),
    /// Another process uses the directory.
    Locked(PathBuf),
    /// The directory is mounted with this option, which keeps file locks on one host.
    LocalLocks(PathBuf, String),
    /// A file does not hold what it should.
    Damaged {
        /// Which file.
        file: PathBuf,
        /// Where in it.
        offset: u64,
        /// What is wrong.
        what: String,
    },
}

const _: () = assert!(std::mem::size_of::<StoreError>() <= 64);

impl StoreError {
    fn io(path: &Path) -> impl Fn(io::Error) -> Self + '_ {
        move |e| Self::Io(path.into(), e)
    }

    fn damaged(path: &Path, offset: u64, what: impl Into<String>) -> Self {
        Self::Damaged {
            file: path.into(),
            offset,
            what: what.into(),
        }
    }
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(path, e) => write!(f, "{}: {e}", path.display()),
            Self::Locked(path) => {
                write!(f, "{} is in use by another controller", path.display())
            }
            Self::LocalLocks(path, option) => write!(
                f,
                "{} is mounted with `{option}`, so a controller on another host would not be \
                 kept out; mount it with locks on the server, or use a local directory",
                path.display()
            ),
            Self::Damaged { file, offset, what } => {
                write!(
                    f,
                    "{} is damaged at offset {offset}: {what}",
                    file.display()
                )
            }
        }
    }
}

impl std::error::Error for StoreError {}

/// The blobs of a job that are kept with its record.
fn bundled(job: &Job) -> impl Iterator<Item = BlobId> {
    let wanted = job.spec.labels.iter().any(|l| l.0 == BUNDLE_LABEL);
    let blobs = [Some(job.spec.env), job.spec.script];
    blobs.into_iter().flatten().filter(move |_| wanted)
}

/// The controller's side of the store.
pub struct Store {
    journal: Journal,
    keep_events: bool,
    options: Options,
    /// Secret behind blob names.
    key: [u64; 2],
    blobs: Arc<Blobs>,
    /// What the next commit holds.
    pending: Batch,
    /// Recycled batch byte buffers shared with the writer thread.
    pool: Arc<BatchPool>,
    /// Calls of [`Store::maybe_snapshot`] so far, plus one.
    epoch: u64,
    /// The last commit.
    ticket: u64,
    front: Option<Front>,
    /// Every commit up to this one is in the front files or on disk.
    kept: u64,
    /// Bytes of log since the last snapshot was ordered.
    unsnapshotted: u64,
    progress: Arc<Progress>,
    history: History,
    node_history: NodeHistory,
    bundles: Bundles,
    queue: Option<SyncSender<Message>>,
    writer: Option<JoinHandle<()>>,
    /// Held until the writer is done.
    _lock: File,
}

impl Store {
    /// Opens or creates the store in `dir` and recovers the state. `notify` is called from
    /// the writer thread whenever [`Store::durable`] has advanced; it must only wake someone,
    /// not wait for the store.
    ///
    /// # Errors
    ///
    /// Returns `StoreError` if acquiring the directory lock, verifying mount
    /// options, recovering the snapshot or log, or spawning the writer thread
    /// fails.
    pub fn open(
        dir: &Path,
        options: Options,
        notify: impl Fn() + Send + 'static,
    ) -> Result<(Self, State), StoreError> {
        Self::open_with_events(dir, options, false, notify)
    }

    /// Open with optional private retention of the events in retiring logs.
    ///
    /// # Errors
    /// As for [`Self::open`], including any failure to preserve archived events.
    pub fn open_with_events(
        dir: &Path,
        options: Options,
        keep_events: bool,
        notify: impl Fn() + Send + 'static,
    ) -> Result<(Self, State), StoreError> {
        Self::open_as(dir, options, keep_events, None, Commits::default(), notify)
    }

    /// Open with an optional single-syscall durable write callback (such as
    /// `pwritev2(..., RWF_DSYNC)`).
    ///
    /// # Errors
    /// As for [`Self::open`].
    pub fn open_with_dsync(
        dir: &Path,
        options: Options,
        dsync_write: Option<DsyncWriteFn>,
        notify: impl Fn() + Send + 'static,
    ) -> Result<(Self, State), StoreError> {
        Self::open_with_events_and_dsync(dir, options, false, dsync_write, None, notify)
    }

    /// Open a disk-backed store with optional archived events, durable writes and a quorum gate.
    ///
    /// # Errors
    /// As for [`Self::open`], including any failure to preserve archived events.
    pub fn open_with_events_and_dsync(
        dir: &Path,
        options: Options,
        keep_events: bool,
        dsync_write: Option<DsyncWriteFn>,
        quorum_gate: Option<QuorumGateFn>,
        notify: impl Fn() + Send + 'static,
    ) -> Result<(Self, State), StoreError> {
        let commits = Commits {
            gate: quorum_gate,
            front: None,
        };
        Self::open_as(dir, options, keep_events, dsync_write, commits, notify)
    }

    /// Open with optional archived-event retention, single-syscall durable write callback,
    /// and what has to happen to a commit before it counts.
    ///
    /// # Errors
    /// As for [`Self::open`], including any failure to preserve archived events.
    pub fn open_as(
        dir: &Path,
        options: Options,
        keep_events: bool,
        dsync_write: Option<DsyncWriteFn>,
        commits: Commits<'_>,
        notify: impl Fn() + Send + 'static,
    ) -> Result<(Self, State), StoreError> {
        // Small snapshots go with small history segments, mostly for the sake of tests.
        let history_limit = options.snapshot_after.clamp(4 << 10, 32 << 20);
        let recovered = recover::recover(dir, options.sync, history_limit, keep_events)?;
        let progress = Arc::new(Progress::default());
        progress.durable.store(recovered.last, Ordering::Release);
        let snapshot_len = recovered.snapshot_len;
        progress.snapshot_len.store(snapshot_len, Ordering::Relaxed);
        let blobs = Arc::new(Mutex::new(recovered.blobs));
        let pool = Arc::new(BatchPool::default());
        let history = recovered.history.history();
        history.committed_up_to(recovered.last);
        let node_history = recovered.node_history.node_history();
        node_history.committed_up_to(recovered.last);
        let writer = Writer {
            dir: dir.into(),
            sync: options.sync,
            dsync_write,
            quorum_gate: commits.gate,
            pool: Arc::clone(&pool),
            log: recovered.log,
            last: recovered.last,
            history: recovered.history,
            node_history: recovered.node_history,
            blobs: Arc::clone(&blobs),
            progress: Arc::clone(&progress),
            notify: Box::new(notify),
            bundles: Bundles::new(dir),
        };
        // What they held is in the log by now.
        recovered.left.remove().map_err(StoreError::io(dir))?;
        let front = commits
            .front
            .map(|at| Front::open(dir, at).map_err(StoreError::io(at)))
            .transpose()?;
        let (queue, messages) = mpsc::sync_channel(QUEUE);
        let writer = thread::Builder::new()
            .name("store-writer".into())
            .stack_size(512 << 10)
            .spawn(move || writer.run(&messages))
            .map_err(StoreError::io(dir))?;
        let store = Self {
            keep_events,
            journal: recovered.journal,
            options,
            key: recovered.key,
            blobs,
            pending: Batch::with_buf(pool.take()),
            pool,
            epoch: 1,
            ticket: recovered.last,
            front,
            kept: recovered.last,
            unsnapshotted: recovered.log_bytes,
            progress,
            history,
            node_history,
            bundles: Bundles::new(dir),
            queue: Some(queue),
            writer: Some(writer),
            _lock: recovered.lock,
        };
        Ok((store, recovered.state))
    }

    /// Resolve an input without pinning or storing it. This lets a dry run
    /// consult the same workload history as the corresponding submission.
    #[must_use]
    pub fn preview_blob(&self, bytes: &[u8]) -> BlobId {
        let mut attempt = 0;
        loop {
            let id = blobs::name(self.key, bytes, attempt);
            let place = locked(&self.blobs).get(&id).cloned();
            if place
                .is_none_or(|p| p.len as usize == bytes.len() && p.read().is_ok_and(|b| b == bytes))
            {
                return id;
            }
            attempt += 1;
        }
    }

    /// Remembers bytes under their content hash. They are durable once a later commit is.
    pub fn put_blob(&mut self, bytes: &[u8]) -> BlobId {
        let mut attempt = 0;
        loop {
            let id = blobs::name(self.key, bytes, attempt);
            // Stamped in the same step as it is found: a snapshot thread that is about to
            // forget unused blobs either sees the stamp or has forgotten this one already.
            let known = locked(&self.blobs).get_mut(&id).map(|place| {
                place.epoch = self.epoch;
                place.clone()
            });
            let Some(known) = known else {
                let at = self.pending.buf.len() + RECORD + 16;
                record(&mut self.pending.buf, BLOB, |out| {
                    out.extend_from_slice(&id.0);
                    out.extend_from_slice(bytes);
                });
                self.pending.blobs.push((id, at));
                let mut place = Place::new(Source::Memory(bytes.into()), bytes);
                place.epoch = self.epoch;
                locked(&self.blobs).insert(id, place);
                return id;
            };
            // A name is only reused for the same bytes.
            if known.len as usize == bytes.len() && known.read().is_ok_and(|b| b == bytes) {
                return id;
            }
            attempt += 1;
        }
    }

    /// Reads a blob back.
    ///
    /// # Errors
    ///
    /// Returns `NotFound` if no blob with `id` is stored, or an I/O error if
    /// reading the backing file fails.
    pub fn blob(&self, id: BlobId) -> io::Result<Vec<u8>> {
        let place = locked(&self.blobs).get(&id).cloned();
        place
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no such blob"))?
            .read()
    }

    /// The size of a blob, without reading it.
    #[must_use]
    pub fn blob_len(&self, id: BlobId) -> Option<u64> {
        locked(&self.blobs).get(&id).map(|place| place.len.into())
    }

    /// Adds an event to the next commit.
    pub fn append(&mut self, event: &Event) {
        record(&mut self.pending.buf, EVENT, |out| encode(event, out));
    }

    /// The scripts and environments kept with records.
    #[must_use]
    pub fn bundles(&self) -> Bundles {
        self.bundles.clone()
    }

    /// Adds the record of an attempt that is over to the next commit. It belongs in the same
    /// commit as the events that ended the attempt: a crash between two commits loses it.
    pub fn append_history(&mut self, job: &Job) {
        self.pending.bundles.extend(bundled(job));
        let at = self.pending.buf.len() + RECORD;
        record(&mut self.pending.buf, HISTORY, |out| encode(job, out));
        let range = at..self.pending.buf.len();
        self.pending.history.push((range, Keys::of(job)));
    }

    /// Adds a closed node or reservation history span to the next commit. It belongs in the
    /// same commit as the event that closed the span: a crash between two commits loses it.
    pub fn append_node_history(&mut self, entry: &HistoryEntry) {
        let at = self.pending.buf.len() + RECORD;
        record(&mut self.pending.buf, NODE_HISTORY, |out| {
            encode(entry, out);
        });
        let range = at..self.pending.buf.len();
        self.pending.node_history.push((range, NodeKeys::of(entry)));
    }

    /// Hands everything appended since the last call to the writer thread and returns the
    /// ticket that covers it. Does not wait for the disk unless thousands of commits are
    /// already waiting.
    pub fn commit(&mut self) -> u64 {
        self.commit_with_urgency(false)
    }

    /// Like [`Self::commit`], but marks the batch as urgent so the writer flushes promptly
    /// without absorbing further queued non-urgent commits or extending the log pre-fill.
    pub fn commit_urgent(&mut self) -> u64 {
        self.commit_with_urgency(true)
    }

    fn commit_with_urgency(&mut self, urgent: bool) -> u64 {
        if !self.pending.is_empty() {
            self.ticket += 1;
            let next_buf = self.pool.take();
            let mut batch = std::mem::replace(&mut self.pending, Batch::with_buf(next_buf));
            self.keep(&mut batch.buf);
            self.unsnapshotted += (batch.buf.len() - PREFIX) as u64;
            self.history.committed_up_to(self.ticket);
            self.node_history.committed_up_to(self.ticket);
            self.progress.record_submitted(self.ticket, Instant::now());
            self.send(Message::Commit {
                ticket: self.ticket,
                batch: Box::new(batch),
                urgent,
            });
        }
        self.ticket
    }

    /// Keeps a commit in the front files, if there are any and they have all that the disk does
    /// not have yet. A gap could not be told from the work of another program (`StoreFiles.tla`).
    fn keep(&mut self, commit: &mut [u8]) {
        let durable = self.durable();
        let whole = self.kept.max(durable) + 1 == self.ticket;
        if let Some(front) = &mut self.front
            && whole
            && front.keep(commit, self.ticket, durable)
        {
            self.kept = self.ticket;
        }
    }

    fn send(&self, message: Message) {
        if self.queue.as_ref().is_none_or(|q| q.send(message).is_err()) {
            fatal(format_args!("the writer thread is gone"));
        }
    }

    /// Set retention for future snapshots. Existing archives are never pruned here.
    pub const fn keep_events(&mut self, enabled: bool) {
        self.keep_events = enabled;
    }

    /// All commits up to this ticket survive the end of this process, whatever ends it. Without
    /// [`Commits::front`] they are on disk.
    #[must_use]
    pub fn written(&self) -> u64 {
        self.kept.max(self.durable())
    }

    /// All commits up to this ticket are on disk.
    #[must_use]
    pub fn durable(&self) -> u64 {
        self.progress.durable.load(Ordering::Acquire)
    }

    /// Starts a snapshot in the background if the log has grown enough. `state` must reflect
    /// exactly the events appended so far. A blob survives if a job in `state` refers to it
    /// or if it was put since the previous call.
    pub fn maybe_snapshot(&mut self, state: &State) {
        self.epoch += 1;
        self.snapshot_from(state, 1);
    }

    /// Like [`Self::maybe_snapshot`], for a caller that also calls [`Self::snapshot_if_quiet`]:
    /// a snapshot begins a new log segment, and commits wait for that. So this one leaves it for
    /// a moment when nobody waits, unless there has been none for long.
    pub fn snapshot_if_late(&mut self, state: &State) {
        self.epoch += 1;
        self.snapshot_from(state, 2);
    }

    /// Starts a snapshot that is due if everything is on disk. `state` has to be what was
    /// committed last.
    pub fn snapshot_if_quiet(&mut self, state: &State) {
        if self.pending.is_empty() && self.durable() == self.ticket {
            self.snapshot_from(state, 1);
        }
    }

    /// Starts a snapshot if `times` as much as necessary was written since the last one.
    fn snapshot_from(&mut self, state: &State, times: u64) {
        let epoch = self.epoch - 1;
        let grown = self.unsnapshotted + (self.pending.buf.len() - PREFIX) as u64;
        // As much log again as the last snapshot took, so that large states are not
        // rewritten all the time.
        let last_len = self.progress.snapshot_len.load(Ordering::Relaxed);
        let due = self.options.snapshot_after.max(last_len).max(1);
        if grown < due.saturating_mul(times) || self.progress.snapshotting.load(Ordering::Acquire) {
            return;
        }
        self.commit();
        self.unsnapshotted = 0;
        self.progress.snapshotting.store(true, Ordering::Release);
        // The work is left to the other threads: this is a cheap copy of the state.
        let state = state.clone();
        let mut journal = self.journal.clone();
        journal.align(state.applied);
        self.send(Message::Snapshot(Box::new(Cut {
            keep_events: self.keep_events,
            state,
            journal,
            epoch,
        })));
    }

    /// A handle for queries from another thread.
    #[must_use]
    pub fn history(&self) -> History {
        self.history.clone()
    }

    /// A handle for node and reservation history queries from another thread.
    #[must_use]
    pub fn node_history(&self) -> NodeHistory {
        self.node_history.clone()
    }

    /// Batches written to the log, bytes written and microseconds spent syncing.
    #[must_use]
    pub fn stats(&self) -> [u64; 3] {
        let p = &self.progress;
        [&p.batches, &p.bytes, &p.sync_us].map(|c| c.load(Ordering::Relaxed))
    }

    /// Detailed writer durability latency and queue-depth telemetry.
    #[must_use]
    pub fn writer_telemetry(&self) -> WriterTelemetry {
        self.progress.telemetry()
    }
}

/// Without the contents: they hold users' environments, and so their secrets.
impl fmt::Debug for Store {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Store")
            .field("commits", &self.ticket)
            .field("durable", &self.durable())
            .finish_non_exhaustive()
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        // The writer finishes what is queued, then ends.
        self.queue = None;
        if let Some(writer) = self.writer.take()
            && writer.join().is_ok()
            && self.ticket == self.durable()
            && let Some(front) = self.front.take()
            && let Err(error) = front.retire()
        {
            format::note(format_args!("cannot retire runtime log: {error}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use super::*;

    #[test]
    fn a_blob_put_again_while_a_snapshot_waits_survives_it() {
        let dir = tempfile::tempdir().expect("a directory");
        // The writer can be held after a commit, and the snapshot behind it with it.
        let (go, held) = mpsc::channel::<()>();
        let hold = Arc::new(AtomicBool::new(false));
        let holding = Arc::clone(&hold);
        let notify = move || {
            if holding.load(Ordering::SeqCst) {
                let _ = held.recv();
            }
        };
        let options = Options {
            sync: false,
            snapshot_after: 1,
        };
        let (mut store, _) = Store::open(dir.path(), options, notify).expect("opens");
        let id = store.put_blob(b"old");
        store.commit();
        store.maybe_snapshot(&State::default());
        while store.progress.snapshotting.load(Ordering::SeqCst) {
            thread::yield_now();
        }
        // Nothing refers to it and it was not put since, so the next snapshot drops it.
        hold.store(true, Ordering::SeqCst);
        store.put_blob(&[b'f'; 5000]);
        store.commit();
        store.maybe_snapshot(&State::default());
        assert_eq!(store.put_blob(b"old"), id, "before the snapshot thread ran");
        hold.store(false, Ordering::SeqCst);
        go.send(()).expect("the writer is there");
        store.commit();
        drop(store);
        let (store, _) = Store::open(dir.path(), options, || ()).expect("opens");
        assert_eq!(store.blob(id).expect("kept"), b"old");
    }

    #[test]
    fn a_name_taken_by_other_bytes_is_not_reused() {
        let dir = tempfile::tempdir().expect("a directory");
        let options = Options {
            sync: false,
            ..Options::default()
        };
        let (mut store, _) = Store::open(dir.path(), options, || ()).expect("opens");
        // As if something stored earlier had the same hash as these bytes.
        let taken = blobs::name(store.key, b"mine", 0);
        let other = Place::new(Source::Memory(Arc::from(*b"them")), b"them");
        locked(&store.blobs).insert(taken, other);
        let id = store.put_blob(b"mine");
        assert_ne!(id, taken);
        assert_eq!(store.blob(id).expect("kept"), b"mine");
        assert_eq!(store.blob(taken).expect("untouched"), b"them");
        assert_eq!(store.put_blob(b"mine"), id, "and found again");
    }

    #[test]
    fn commit_urgent_bypasses_batching_records_telemetry_and_recovers() {
        let dir = tempfile::tempdir().expect("a directory");
        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (go, held) = mpsc::channel::<()>();
        let hold = Arc::new(AtomicBool::new(false));
        let holding = Arc::clone(&hold);
        let notify = move || {
            if holding.swap(false, Ordering::SeqCst) {
                let _ = entered_tx.send(());
                let _ = held.recv();
            }
        };
        let options = Options {
            sync: true,
            ..Options::default()
        };
        let (mut store, _) = Store::open(dir.path(), options, notify).expect("opens");
        assert_eq!(store.writer_telemetry(), WriterTelemetry::default());
        assert_eq!(store.commit_urgent(), 0, "empty urgent commit is a no-op");
        assert_eq!(store.writer_telemetry(), WriterTelemetry::default());

        hold.store(true, Ordering::SeqCst);
        let b1 = store.put_blob(b"first");
        let t1 = store.commit();
        assert_eq!(t1, 1);
        entered_rx.recv().expect("writer paused after first commit");

        let b2 = store.put_blob(b"urgent");
        let t2 = store.commit_urgent();
        let b3 = store.put_blob(b"third");
        let t3 = store.commit();
        let b4 = store.put_blob(b"fourth");
        let t4 = store.commit();
        assert_eq!((t2, t3, t4), (2, 3, 4));
        assert_eq!(store.writer_telemetry().pending_commits, 3);

        go.send(()).expect("releases writer");
        while store.durable() < t4 {
            thread::yield_now();
        }

        let [batches, bytes, sync_us] = store.stats();
        let telemetry = store.writer_telemetry();
        assert_eq!(batches, 3, "commit 1, urgent commit 2, grouped commits 3+4");
        assert!(bytes > 0);
        assert_eq!(telemetry.urgent_commits, 1);
        assert_eq!(telemetry.pending_commits, 0);
        assert_eq!(telemetry.oldest_pending_age_us, 0);
        assert!(
            telemetry.sync_max_us <= sync_us,
            "{telemetry:?} vs {sync_us}"
        );
        assert!(telemetry.fill_max_us <= telemetry.fill_us, "{telemetry:?}");

        drop(store);
        let (reopened, _) = Store::open(dir.path(), options, || ()).expect("reopens");
        assert_eq!(reopened.blob(b1).expect("b1"), b"first");
        assert_eq!(reopened.blob(b2).expect("b2"), b"urgent");
        assert_eq!(reopened.blob(b3).expect("b3"), b"third");
        assert_eq!(reopened.blob(b4).expect("b4"), b"fourth");
    }

    #[test]
    fn open_with_dsync_recovers_committed_blobs_and_reuses_pool_buffers() {
        use std::os::unix::fs::FileExt as _;
        use std::sync::atomic::AtomicUsize;

        static DSYNC_HITS: AtomicUsize = AtomicUsize::new(0);
        fn sync_write(file: &File, data: &[u8], offset: u64) -> io::Result<bool> {
            DSYNC_HITS.fetch_add(1, Ordering::SeqCst);
            file.write_all_at(data, offset)?;
            file.sync_data()?;
            Ok(true)
        }

        DSYNC_HITS.store(0, Ordering::SeqCst);
        let dir = tempfile::tempdir().expect("tempdir");
        let options = Options {
            sync: true,
            ..Options::default()
        };
        let (mut store, _) =
            Store::open_with_dsync(dir.path(), options, Some(sync_write), || ()).expect("opens");
        let mut ids = Vec::new();
        for i in 0..8_u8 {
            let id = store.put_blob(&[i; 64]);
            let t = store.commit();
            while store.durable() < t {
                thread::yield_now();
            }
            ids.push((id, [i; 64]));
        }
        assert!(DSYNC_HITS.load(Ordering::SeqCst) >= 8);
        assert!(store.pool.len() >= 1);
        drop(store);

        let (reopened, _) =
            Store::open_with_dsync(dir.path(), options, Some(sync_write), || ()).expect("reopens");
        for (id, expected) in ids {
            assert_eq!(reopened.blob(id).expect("blob recovered"), expected);
        }
    }
}
