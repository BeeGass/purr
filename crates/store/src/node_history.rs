//! Closed node out-of-service spans and reservation intervals in append-only
//! segments, persisted alongside job history for `sreport` utilization reports.
//!
//! Each segment tracks its `(min_from, max_end)` bounds and earliest end time
//! in memory so range queries only read segments that can overlap `[start, end)`.
//! With [`NodeHistory::keep_for`], records that ended before the cutoff are
//! excluded from queries and full segments are removed once all of their records
//! are expired and no snapshot needs them to recover.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use purr_core::node_history::HistoryEntry;
use purr_core::time::Time;

use crate::StoreError;
use crate::blobs::locked;
use crate::format::{
    Frames, HEAD, HEADER, Kind, Next, OpenFile, STATE, Unsynced, VERSION, create, decode_as, frame,
    header, le64, must, note, patiently, random, seal,
};
use crate::history::Position;

/// How much of a segment is read at a time.
const READ: usize = 64 << 10;

/// Time bounds extracted from one [`HistoryEntry`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NodeKeys {
    from: i64,
    end: i64,
}

impl NodeKeys {
    pub(crate) fn of(entry: &HistoryEntry) -> Self {
        match entry {
            HistoryEntry::Node(span) => Self {
                from: span.start.0,
                end: span.end.0,
            },
            HistoryEntry::Reservation(span) => Self {
                from: span.start.0,
                end: span.end.0,
            },
        }
    }
}

/// Milliseconds since the Unix epoch, matching [`Time`].
fn now() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

#[derive(Debug)]
struct Segment {
    number: u64,
    salt: u32,
    version: u32,
    len: u64,
    min_from: i64,
    max_end: i64,
    oldest: i64,
}

impl Segment {
    fn new(number: u64, salt: u32, version: u32) -> Self {
        Self {
            number,
            salt,
            version,
            len: HEADER as u64,
            min_from: i64::MAX,
            max_end: i64::MIN,
            oldest: i64::MAX,
        }
    }

    fn add(&mut self, len: u64, keys: NodeKeys) {
        self.min_from = self.min_from.min(keys.from);
        self.max_end = self.max_end.max(keys.end);
        self.oldest = self.oldest.min(keys.end);
        self.len += len;
    }

    fn may_hold(&self, start: i64, end: i64, cutoff: i64) -> bool {
        self.len > HEADER as u64
            && self.max_end >= cutoff
            && self.max_end > start
            && self.min_from < end
    }
}

#[derive(Debug, Default)]
struct Index {
    segments: Vec<Segment>,
    /// Last ticket whose node-history records have been written.
    written: u64,
}

impl Index {
    /// Removes full segments before `needed` whose records all ended before
    /// `cutoff`, returning their segment numbers.
    fn forget(&mut self, needed: u64, cutoff: i64) -> Vec<u64> {
        let full = self.segments.len().saturating_sub(1);
        let gone: Vec<u64> = self.segments[..full]
            .iter()
            .filter(|s| s.number < needed && s.max_end < cutoff)
            .map(|s| s.number)
            .collect();
        if !gone.is_empty() {
            self.segments.retain(|s| !gone.contains(&s.number));
        }
        gone
    }
}

#[derive(Debug)]
struct Shared {
    dir: PathBuf,
    index: Mutex<Index>,
    caught_up: Condvar,
    /// Last ticket committed by the controller.
    committed: AtomicU64,
    /// Retention duration in milliseconds, or zero to keep all entries.
    keep: AtomicI64,
}

/// Read access to persisted node and reservation history spans. Cheap to clone
/// and safe to send to reader threads.
#[derive(Clone, Debug)]
pub struct NodeHistory {
    shared: Arc<Shared>,
}

impl NodeHistory {
    /// Everything up to `ticket` must be visible to subsequent queries.
    pub(crate) fn committed_up_to(&self, ticket: u64) {
        self.shared.committed.store(ticket, Ordering::Release);
    }

    /// Forget entries that ended longer than `keep` ago. `None` keeps all
    /// entries.
    pub fn keep_for(&self, keep: Option<Duration>) {
        let millis = keep.map_or(0, |keep| {
            i64::try_from(keep.as_millis()).unwrap_or(i64::MAX).max(1)
        });
        self.shared.keep.store(millis, Ordering::Relaxed);
    }

    fn cutoff(&self) -> i64 {
        match self.shared.keep.load(Ordering::Relaxed) {
            0 => i64::MIN,
            keep => now().saturating_sub(keep),
        }
    }

    /// Returns all committed entries whose `[start, end)` interval overlaps
    /// `[start, end)` and that have not aged past the configured retention
    /// cutoff.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if opening or reading a segment fails, or
    /// `InvalidData` if a frame fails CRC validation or cannot be decoded as a
    /// [`HistoryEntry`].
    pub fn query(&self, start: Time, end: Time) -> io::Result<Vec<HistoryEntry>> {
        if end <= start {
            return Ok(Vec::new());
        }
        let shared = &*self.shared;
        let target = shared.committed.load(Ordering::Acquire);
        let cutoff = self.cutoff();
        let spans: Vec<(u64, u32, u32, u64)> = {
            let index = shared
                .caught_up
                .wait_while(locked(&shared.index), |i| i.written < target)
                .unwrap_or_else(PoisonError::into_inner);
            index
                .segments
                .iter()
                .filter(|s| s.may_hold(start.0, end.0, cutoff))
                .map(|s| (s.number, s.salt, s.version, s.len))
                .collect()
        };
        let mut found = Vec::new();
        let mut data = Vec::new();
        for (number, salt, version, snap_len) in spans {
            let path = Kind::NodeHistory.path(&shared.dir, number);
            let file = match File::open(&path) {
                Ok(file) => file,
                // Aged out and unlinked concurrently after snapshot of spans.
                Err(e) if e.kind() == io::ErrorKind::NotFound && cutoff > i64::MIN => continue,
                Err(e) => return Err(e),
            };
            let mut file = BufReader::with_capacity(READ, file);
            let mut at = HEADER as u64;
            let skip = io::SeekFrom::Start(at);
            io::Seek::seek(&mut file, skip)?;
            while at < snap_len {
                let damaged = || {
                    let what = format!("{} is damaged at offset {at}", path.display());
                    io::Error::new(io::ErrorKind::InvalidData, what)
                };
                let room = (snap_len - at)
                    .checked_sub(HEAD as u64)
                    .ok_or_else(damaged)?;
                data.resize(HEAD, 0);
                file.read_exact(&mut data)?;
                let body = usize::try_from(le64(&data))
                    .ok()
                    .filter(|&body| body as u64 <= room)
                    .ok_or_else(damaged)?;
                data.resize(HEAD + body, 0);
                file.read_exact(&mut data[HEAD..])?;
                let entry = frame(&data, salt)
                    .and_then(|bytes| decode_as::<HistoryEntry>(version, bytes))
                    .ok_or_else(damaged)?;
                at += (HEAD + body) as u64;
                let keys = NodeKeys::of(&entry);
                if keys.end < cutoff || keys.end <= start.0 || keys.from >= end.0 {
                    continue;
                }
                found.push(entry);
            }
        }
        Ok(found)
    }
}

/// The writer thread's side of the node and reservation history log.
#[derive(Debug)]
pub(crate) struct NodeAppender {
    history: NodeHistory,
    limit: u64,
    file: Option<Arc<OpenFile>>,
    /// What the next snapshot needs on disk.
    unsynced: Unsynced,
    looked: Option<Instant>,
}

impl NodeAppender {
    /// Brings `nodes-*.log` segments in `dir` back to `end` and scans their
    /// bounds. Segments newer than `end.0` are removed because their records
    /// remain in the WAL and will be replayed.
    pub(crate) fn open(
        dir: &Path,
        sync: bool,
        limit: u64,
        end: Position,
        numbers: &BTreeSet<u64>,
    ) -> Result<Self, StoreError> {
        let (newest, length) = end;
        if newest > 0 && !numbers.contains(&newest) {
            let path = Kind::NodeHistory.path(dir, newest);
            return Err(StoreError::damaged(&path, 0, "the file is missing"));
        }
        let history = NodeHistory {
            shared: Arc::new(Shared {
                dir: dir.into(),
                index: Mutex::default(),
                caught_up: Condvar::new(),
                committed: AtomicU64::new(0),
                keep: AtomicI64::new(0),
            }),
        };
        let mut file = None;
        for &number in numbers {
            let path = Kind::NodeHistory.path(dir, number);
            let io = StoreError::io(&path);
            if number > newest {
                fs::remove_file(&path).map_err(&io)?;
                continue;
            }
            let size = fs::metadata(&path).map_err(&io)?.len();
            if number == newest {
                if size < length {
                    let what = "shorter than the snapshot says";
                    return Err(StoreError::damaged(&path, size, what));
                }
                let open = OpenFile::open(path.clone()).map_err(&io)?;
                if size > length {
                    open.truncate(length, sync).map_err(&io)?;
                }
                file = Some(Arc::new(open));
            }
            let segment = scan(dir, number)?;
            locked(&history.shared.index).segments.push(segment);
        }
        Ok(Self {
            history,
            limit,
            file,
            unsynced: Unsynced::default(),
            looked: None,
        })
    }

    pub(crate) fn node_history(&self) -> NodeHistory {
        self.history.clone()
    }

    /// Appends records from commits up to `ticket`. They are synced before a
    /// snapshot records the position; until then they also reside in the WAL.
    pub(crate) fn append<'a>(
        &mut self,
        records: impl Iterator<Item = (&'a [u8], NodeKeys)>,
        ticket: u64,
    ) {
        let mut records = records.peekable();
        if records.peek().is_some() {
            let (file, salt, len) = self.make_room();
            let mut frames = Vec::new();
            let mut added = Vec::new();
            for (entry, keys) in records {
                let at = frames.len();
                frames.resize(at + HEAD, 0);
                frames.extend_from_slice(entry);
                seal(&mut frames[at..], salt);
                added.push(((frames.len() - at) as u64, keys));
            }
            patiently("write", &file.path, || file.append(len, &frames));
            self.unsynced.written(&file);
            let mut index = locked(&self.history.shared.index);
            if let Some(segment) = index.segments.last_mut() {
                for (frame_len, keys) in added {
                    segment.add(frame_len, keys);
                }
            }
        }
        locked(&self.history.shared.index).written = ticket;
        self.history.shared.caught_up.notify_all();
        self.forget();
    }

    fn make_room(&mut self) -> (Arc<OpenFile>, u32, u64) {
        let keep = self.history.shared.keep.load(Ordering::Relaxed);
        let newest = {
            let index = locked(&self.history.shared.index);
            index.segments.last().map(|s| {
                let aged = keep > 0 && s.oldest < now().saturating_sub(keep / 2);
                let full = s.len >= self.limit || aged || s.version != VERSION;
                (s.number, s.salt, s.len, full)
            })
        };
        if let (Some(file), Some((_, salt, len, false))) = (&self.file, newest) {
            return (Arc::clone(file), salt, len);
        }
        let dir = self.history.shared.dir.clone();
        let number = newest.map_or(1, |(number, ..)| number + 1);
        let path = Kind::NodeHistory.path(&dir, number);
        let salt = u32::from_le_bytes(must(random(), "read", Path::new("/dev/urandom")));
        let head = header(Kind::NodeHistory, number, salt);
        // Until there is a snapshot that names it, a start makes it anew from the log.
        patiently("create", &path, || {
            create(&path, false, |f| f.write_all(&head))
        });
        self.unsynced.created();
        let file = Arc::new(must(OpenFile::open(path.clone()), "open", &path));
        self.file = Some(Arc::clone(&file));
        locked(&self.history.shared.index)
            .segments
            .push(Segment::new(number, salt, VERSION));
        (file, salt, HEADER as u64)
    }

    fn forget(&mut self) {
        let keep = self.history.shared.keep.load(Ordering::Relaxed);
        if keep == 0 {
            return;
        }
        let pause = Duration::from_millis(keep.unsigned_abs() / 4).min(Duration::from_secs(3600));
        if self.looked.is_some_and(|looked| looked.elapsed() < pause) {
            return;
        }
        let dir = &self.history.shared.dir;
        let Some(needed) = oldest_named(dir) else {
            return;
        };
        self.looked = Some(Instant::now());
        let cutoff = self.history.cutoff();
        let gone = locked(&self.history.shared.index).forget(needed, cutoff);
        for number in gone {
            let path = Kind::NodeHistory.path(dir, number);
            if let Err(e) = fs::remove_file(&path)
                && e.kind() != io::ErrorKind::NotFound
            {
                note(format_args!("{}: {e}", path.display()));
            }
        }
    }

    /// Where the history ends, for a snapshot, and what has to be synced before there is one.
    pub(crate) fn cut(&mut self) -> (Position, Unsynced) {
        let unsynced = std::mem::take(&mut self.unsynced);
        let index = locked(&self.history.shared.index);
        let end = index.segments.last().map_or((0, 0), |s| (s.number, s.len));
        (end, unsynced)
    }
}

fn scan(dir: &Path, number: u64) -> Result<Segment, StoreError> {
    let path = Kind::NodeHistory.path(dir, number);
    let mut frames = Frames::open(&path, Kind::NodeHistory, number)?;
    let mut segment = Segment::new(number, frames.salt, frames.version);
    loop {
        match frames.next().map_err(StoreError::io(&path))? {
            Next::Frame(at) => {
                let Some(entry) = decode_as::<HistoryEntry>(frames.version, &frames.body) else {
                    return Err(StoreError::damaged(
                        &path,
                        at,
                        "a node history record cannot be decoded",
                    ));
                };
                segment.add(frames.pos - at, NodeKeys::of(&entry));
            }
            Next::Bad(at) => return Err(StoreError::damaged(&path, at, "bad record")),
            Next::End => return Ok(segment),
        }
    }
}

/// Oldest `nodes-*.log` segment referenced by any snapshot in `dir`, or `None`
/// if there is no snapshot or one cannot be read. Pre-v6 snapshots do not track
/// node history and return `0`, retaining all segments while they exist.
fn oldest_named(dir: &Path) -> Option<u64> {
    let mut oldest: Option<u64> = None;
    for entry in fs::read_dir(dir).ok()? {
        let name = entry.ok()?.file_name();
        let Some((Kind::Snapshot, last)) = name.to_str().and_then(Kind::parse) else {
            continue;
        };
        let path = Kind::Snapshot.path(dir, last);
        let mut frames = Frames::open(&path, Kind::Snapshot, last).ok()?;
        let Ok(Next::Frame(_)) = frames.next() else {
            return None;
        };
        let (&tag, state) = frames.body.split_first()?;
        if tag != STATE {
            return None;
        }
        let number = if frames.version < 6 {
            0
        } else {
            let ((_, (number, _)), _) =
                postcard::take_from_bytes::<(Position, Position)>(state).ok()?;
            number
        };
        oldest = Some(oldest.map_or(number, |known| known.min(number)));
    }
    oldest
}

#[cfg(test)]
mod tests {
    use purr_core::node_history::{NodeSpan, NodeSpanKind, ResvSpan};
    use purr_core::state::State;

    use super::*;
    use crate::format::{encode, seal};
    use crate::{Journal, Options, Store};

    fn open(dir: &Path, snapshot_after: u64) -> Result<Store, StoreError> {
        let options = Options {
            sync: false,
            snapshot_after,
        };
        Ok(Store::open(dir, options, || {})?.0)
    }

    fn commit_entries(store: &mut Store, entries: &[HistoryEntry]) {
        for entry in entries {
            store.append_node_history(entry);
        }
        let ticket = store.commit();
        while store.durable() < ticket {
            std::thread::yield_now();
        }
    }

    fn node_span(node: &str, kind: NodeSpanKind, start: i64, end: i64) -> HistoryEntry {
        HistoryEntry::Node(NodeSpan {
            node: node.to_owned(),
            kind,
            start: Time(start),
            end: Time(end),
            reason: Some("test".to_owned()),
        })
    }

    fn resv_span(name: &str, start: i64, end: i64, nodes: &[&str]) -> HistoryEntry {
        HistoryEntry::Reservation(ResvSpan {
            name: name.to_owned(),
            start: Time(start),
            end: Time(end),
            nodes: nodes.iter().map(|n| (*n).to_owned()).collect(),
        })
    }

    #[test]
    fn round_trips_entries_filters_half_open_ranges_and_recovers()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let mut store = open(dir.path(), 1 << 30)?;
        let before = node_span("n0", NodeSpanKind::Down, 100, 200);
        let touching_start = node_span("n0", NodeSpanKind::Drain, 200, 300);
        let overlapping = resv_span("maint", 250, 450, &["n0", "n1"]);
        let touching_end = node_span("n1", NodeSpanKind::Soak, 500, 600);
        commit_entries(
            &mut store,
            &[
                before.clone(),
                touching_start.clone(),
                overlapping.clone(),
                touching_end,
            ],
        );

        let nh = store.node_history();
        assert_eq!(nh.query(Time(300), Time(500))?, vec![overlapping.clone()]);
        assert_eq!(
            nh.query(Time(250), Time(300))?,
            vec![touching_start.clone(), overlapping.clone()]
        );
        assert_eq!(nh.query(Time(400), Time(400))?, Vec::new());

        drop(store);
        let reopened = open(dir.path(), 1 << 30)?;
        assert_eq!(
            reopened.node_history().query(Time(0), Time(200))?,
            vec![before]
        );
        assert_eq!(
            reopened.node_history().query(Time(200), Time(500))?,
            vec![touching_start, overlapping]
        );
        Ok(())
    }

    #[test]
    fn retention_removes_only_expired_full_segments_not_named_by_snapshot()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let mut store = open(dir.path(), 1)?;
        let old = 5_000;
        for round in 0..8 {
            let batch: Vec<HistoryEntry> = (0..64)
                .map(|i| {
                    let node = format!("node-{round}-{i}-padding-for-segment-rollover");
                    node_span(&node, NodeSpanKind::Down, old, old + 100)
                })
                .collect();
            commit_entries(&mut store, &batch);
        }
        let seg_path = |n| Kind::NodeHistory.path(dir.path(), n);
        let newest = (1..1000).take_while(|&n| seg_path(n).exists()).last();
        let newest = newest.ok_or("expected multiple node history segments")?;
        assert!(newest > 1, "expected rollover, got newest={newest}");

        // Without a snapshot, retention must not delete any segment.
        store
            .node_history()
            .keep_for(Some(Duration::from_secs(3600)));
        assert_eq!(oldest_named(dir.path()), None);
        commit_entries(
            &mut store,
            &[node_span("n-pre", NodeSpanKind::Drain, old, old + 50)],
        );
        assert!(seg_path(1).exists());

        store.maybe_snapshot(&State::default());
        while oldest_named(dir.path()).is_none_or(|named| named < newest) {
            std::thread::yield_now();
        }
        let anchored = oldest_named(dir.path()).ok_or("expected anchored snapshot")?;
        let fresh_ts = now();
        let fresh = node_span("n-fresh", NodeSpanKind::Quarantine, fresh_ts - 10, fresh_ts);
        assert_eq!(
            store.node_history().query(Time(0), Time(fresh_ts + 1))?,
            [] as [HistoryEntry; 0]
        );
        commit_entries(&mut store, std::slice::from_ref(&fresh));
        for n in 1..anchored {
            assert!(
                !seg_path(n).exists(),
                "expired segment {n} should be removed"
            );
        }
        assert!(seg_path(anchored).exists());
        assert_eq!(
            store.node_history().query(Time(0), Time(fresh_ts + 1))?,
            vec![fresh.clone()]
        );

        drop(store);
        let reopened = open(dir.path(), 1)?;
        reopened
            .node_history()
            .keep_for(Some(Duration::from_secs(3600)));
        assert_eq!(
            reopened.node_history().query(Time(0), Time(fresh_ts + 1))?,
            vec![fresh]
        );
        Ok(())
    }

    #[test]
    fn corrupt_segment_is_rejected_and_pre_v6_snapshot_retains_segments()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let mut store = open(dir.path(), 1)?;
        commit_entries(&mut store, &[node_span("n0", NodeSpanKind::Down, 10, 20)]);
        // Anchor segment 1 in a snapshot so reopen scans it instead of discarding
        // an unreferenced pre-snapshot tail segment.
        store.maybe_snapshot(&State::default());
        while oldest_named(dir.path()).is_none() {
            std::thread::yield_now();
        }
        drop(store);

        let path = Kind::NodeHistory.path(dir.path(), 1);
        let mut bytes = fs::read(&path)?;
        let idx = HEADER + HEAD + 1;
        if let Some(byte) = bytes.get_mut(idx) {
            *byte ^= 0xff;
        }
        fs::write(&path, bytes)?;
        assert!(open(dir.path(), 1 << 30).is_err());

        // Write a minimal v5 snapshot header + frame and confirm oldest_named returns 0.
        let snap_dir = tempfile::tempdir()?;
        let snap_path = Kind::Snapshot.path(snap_dir.path(), 1);
        let mut head = [0_u8; HEADER];
        head[..4].copy_from_slice(b"PURS");
        head[4..8].copy_from_slice(&5_u32.to_le_bytes());
        head[8..16].copy_from_slice(&1_u64.to_le_bytes());
        head[16..20].copy_from_slice(&7_u32.to_le_bytes());
        let crc = crc32c::crc32c(&head[..20]);
        head[20..].copy_from_slice(&crc.to_le_bytes());
        let mut body = vec![0_u8; HEAD];
        body.push(STATE);
        encode(
            &((1_u64, 24_u64), 0_u64, State::default(), Journal::default()),
            &mut body,
        );
        seal(&mut body, 7);
        create(&snap_path, false, |out| {
            out.write_all(&head)?;
            out.write_all(&body)
        })?;
        assert_eq!(oldest_named(snap_dir.path()), Some(0));
        Ok(())
    }
}
