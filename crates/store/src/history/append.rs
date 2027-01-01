//! The writer's side of the history: appending records, syncing them, and removing segments
//! that hold only forgotten ones.

use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::StoreError;
use crate::blobs::locked;
use crate::bundles::Bundles;
use crate::format::{
    Frames, HEAD, HEADER, Kind, Next, OpenFile, STATE, Unsynced, VERSION, create, header, must,
    note, patiently, random, seal,
};

use super::index::{Keys, Segment, read_index, scan, write_index};
use super::{History, Position, Shared, now};

/// The writer thread's side of the history.
#[derive(Debug)]
pub(crate) struct Appender {
    history: History,
    /// Size at which a new segment is started.
    limit: u64,
    /// The newest segment.
    file: Option<Arc<OpenFile>>,
    /// What the next snapshot needs on disk.
    unsynced: Unsynced,
    /// When segments were last looked over for removal.
    looked: Option<Instant>,
}

impl Appender {
    /// Brings the segments in `dir` back to where they were at `end` and indexes them. What
    /// came after is still in the log and will be appended again.
    pub(crate) fn open(
        dir: &Path,
        sync: bool,
        limit: u64,
        end: Position,
        numbers: &BTreeSet<u64>,
    ) -> Result<Self, StoreError> {
        let (newest, length) = end;
        if newest > 0 && !numbers.contains(&newest) {
            let path = Kind::History.path(dir, newest);
            return Err(StoreError::damaged(&path, 0, "the file is missing"));
        }
        let history = History {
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
            let path = Kind::History.path(dir, number);
            let io = StoreError::io(&path);
            if number > newest {
                fs::remove_file(&path).map_err(&io)?;
                continue;
            }
            let size = fs::metadata(&path).map_err(&io)?.len();
            let segment = if number == newest {
                if size < length {
                    let what = "shorter than the snapshot says";
                    return Err(StoreError::damaged(&path, size, what));
                }
                let open = OpenFile::open(path.clone()).map_err(&io)?;
                if size > length {
                    open.truncate(length, sync).map_err(&io)?;
                }
                file = Some(Arc::new(open));
                scan(dir, number)?
            } else if let Some(saved) = {
                let version = Frames::open(&path, Kind::History, number)?.version;
                read_index(dir, number, size, version)
            } {
                saved
            } else {
                let segment = scan(dir, number)?;
                write_index(dir, sync, &segment).map_err(&io)?;
                segment
            };
            locked(&history.shared.index).push(segment);
        }
        Ok(Self {
            history,
            limit,
            file,
            unsynced: Unsynced::default(),
            looked: None,
        })
    }

    pub(crate) fn history(&self) -> History {
        self.history.clone()
    }

    /// Appends the records of the commits up to `ticket`. They are synced later: until then
    /// the log has them too.
    pub(crate) fn append<'a>(
        &mut self,
        records: impl Iterator<Item = (&'a [u8], Keys)>,
        ticket: u64,
    ) {
        let mut records = records.peekable();
        if records.peek().is_some() {
            let (file, salt, len) = self.make_room();
            let mut frames = Vec::new();
            let mut added = Vec::new();
            for (job, keys) in records {
                let at = frames.len();
                frames.resize(at + HEAD, 0);
                frames.extend_from_slice(job);
                seal(&mut frames[at..], salt);
                added.push(((frames.len() - at) as u64, keys));
            }
            patiently("write", &file.path, || file.append(len, &frames));
            self.unsynced.written(&file);
            let mut index = locked(&self.history.shared.index);
            for (len, keys) in added {
                index.note_attempt(keys.id, keys.attempt);
                if let Some(segment) = index.segments.last_mut() {
                    segment.add(len, keys);
                }
            }
        }
        locked(&self.history.shared.index).written = ticket;
        self.history.shared.caught_up.notify_all();
        self.forget();
    }

    /// The segment to append to, its salt and its length, starting a new one if there is
    /// none or the newest is full.
    fn make_room(&mut self) -> (Arc<OpenFile>, u32, u64) {
        let keep = self.history.shared.keep.load(Ordering::Relaxed);
        let newest = {
            let index = locked(&self.history.shared.index);
            index.segments.last().map(|s| {
                // A segment is also full when its first records are half as old as records
                // are kept, or it could not be removed while records are added to it. One of
                // an older version is not added to.
                let aged = keep > 0 && s.oldest < now().saturating_sub(keep / 2);
                let full = s.len >= self.limit || aged || s.version != VERSION;
                (s.number, s.salt, s.len, full)
            })
        };
        if let (Some(file), Some((_, salt, len, false))) = (&self.file, newest) {
            return (Arc::clone(file), salt, len);
        }
        let dir = self.history.shared.dir.clone();
        if let Some((number, ..)) = newest {
            // Full: save its index, so that a start need not read it. One that is damaged is
            // made again.
            let index = locked(&self.history.shared.index);
            if let Some(segment) = index.segments.last() {
                let path = Kind::Index.path(&dir, number);
                patiently("write", &path, || write_index(&dir, false, segment));
            }
        }
        let number = newest.map_or(1, |(number, ..)| number + 1);
        let path = Kind::History.path(&dir, number);
        let salt = u32::from_le_bytes(must(random(), "read", Path::new("/dev/urandom")));
        let head = header(Kind::History, number, salt);
        // Until there is a snapshot that names it, a start makes it anew from the log.
        patiently("create", &path, || {
            create(&path, false, |f| f.write_all(&head))
        });
        self.unsynced.created();
        let file = Arc::new(must(OpenFile::open(path.clone()), "open", &path));
        self.file = Some(Arc::clone(&file));
        locked(&self.history.shared.index).push(Segment::new(number, salt));
        (file, salt, HEADER as u64)
    }

    /// Removes the segments that hold only forgotten records, looking four times within the
    /// time records are kept, and at least every hour.
    fn forget(&mut self) {
        let keep = self.history.shared.keep.load(Ordering::Relaxed);
        if keep == 0 {
            return;
        }
        let pause = Duration::from_millis(keep.unsigned_abs() / 4).min(Duration::from_secs(3600));
        if self.looked.is_some_and(|looked| looked.elapsed() < pause) {
            return;
        }
        self.looked = Some(Instant::now());
        let dir = &self.history.shared.dir;
        Bundles::new(dir).forget(self.history.cutoff());
        // Recovery goes back to where a snapshot says the history ended, so the segment it
        // names and those after it have to stay.
        let Some(needed) = oldest_named(dir) else {
            return;
        };
        let cutoff = self.history.cutoff();
        let gone = locked(&self.history.shared.index).forget(needed, cutoff);
        for number in gone {
            // The index first: a segment without one is only read again.
            for kind in [Kind::Index, Kind::History] {
                let path = kind.path(dir, number);
                if let Err(e) = fs::remove_file(&path)
                    && e.kind() != io::ErrorKind::NotFound
                {
                    note(format_args!("{}: {e}", path.display()));
                }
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

/// The oldest segment that a snapshot in `dir` names as the end of the history, or `None`
/// if there is no snapshot or one cannot be read.
pub(super) fn oldest_named(dir: &Path) -> Option<u64> {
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
        // The state begins with where the history ended.
        let ((number, _), _) = postcard::take_from_bytes::<Position>(state).ok()?;
        if tag != STATE {
            return None;
        }
        oldest = Some(oldest.map_or(number, |known| known.min(number)));
    }
    oldest
}
