//! Offline event replay. The archive is never a recovery source. A reader
//! validates complete frames without truncating a torn tail or writing locks.

use std::collections::BTreeMap;
use std::fs::{self, DirBuilder};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use purr_core::event::Event;
use purr_core::news::News;
use purr_core::state::State;
use purr_core::time::Time;

use crate::format::{
    BLOB, EVENT, Frames, HEAD, HEADER, HISTORY, Kind, NEWS, NODE_HISTORY, Next, STATE, create,
    decode_as, encode, header, le64, random, record, seal, split_record, sync_dir,
};
use crate::{Journal, StoreError, snapshot};

fn files(dir: &Path) -> io::Result<BTreeMap<u64, PathBuf>> {
    let mut logs = BTreeMap::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if let Some((Kind::Log, first)) = entry.file_name().to_str().and_then(Kind::parse)
            && (first == 0
                || !entry.file_type()?.is_file()
                || logs.insert(first, entry.path()).is_some())
        {
            return Err(io::Error::other("invalid or duplicate event log"));
        }
    }
    Ok(logs)
}

/// Make a new archival copy, omitting all script, environment and history
/// records. Preserve the format version, original commit bounds and CRC salt.
fn retire(file: &Path, first: u64, dest: &Path, sync: bool) -> io::Result<()> {
    let mut frames = Frames::open(file, Kind::Log, first).map_err(io::Error::other)?;
    let mut original = [0; HEADER];
    fs::File::open(file)?.read_exact(&mut original)?;
    create(&Kind::Log.path(dest, first), sync, |out| {
        out.write_all(&original)?;
        loop {
            match frames.next()? {
                Next::End => return Ok(()),
                Next::Bad(_) => return Err(io::Error::other("corrupt retiring log")),
                Next::Frame(_) => {}
            }
            let (bounds, mut rest) = frames
                .body
                .split_first_chunk::<16>()
                .ok_or_else(|| io::Error::other("truncated commit"))?;
            let mut filtered = vec![0; HEAD];
            filtered.extend_from_slice(bounds);
            while !rest.is_empty() {
                let (tag, bytes, more) =
                    split_record(rest).ok_or_else(|| io::Error::other("truncated event"))?;
                match tag {
                    EVENT | NEWS => record(&mut filtered, tag, |out| out.extend_from_slice(bytes)),
                    BLOB | HISTORY | NODE_HISTORY => {}
                    _ => return Err(io::Error::other("unrecognized log record")), // exhaustive-ok: wire record tag byte (u8)
                }
                rest = more;
            }
            seal(&mut filtered, frames.salt);
            out.write_all(&filtered)?;
        }
    })
}

pub(crate) fn preserve(dir: &Path, through: u64, sync: bool) -> io::Result<()> {
    let mut logs = files(dir)?;
    logs.retain(|ticket, _| *ticket <= through);
    let Some((&first, _)) = logs.first_key_value() else {
        return Ok(());
    };
    let dest = dir.join("events");
    match DirBuilder::new().mode(0o700).create(&dest) {
        Ok(()) => {
            if sync {
                sync_dir(dir)?;
            }
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let meta = dest.symlink_metadata()?;
    if !meta.is_dir() || meta.mode() & 0o077 != 0 || meta.uid() != dir.metadata()?.uid() {
        return Err(io::Error::other(
            "event archive must be a private owned directory",
        ));
    }
    if first > 1 && files(&dest)?.is_empty() {
        // Enabling after earlier compactions needs the exact preceding state.
        let last = first - 1;
        let base = snapshot::load(dir, last).map_err(io::Error::other)?;
        let salt = u32::from_le_bytes(random()?);
        create(&Kind::Snapshot.path(&dest, last), sync, |out| {
            out.write_all(&header(Kind::Snapshot, last, salt))?;
            let mut frame = vec![0; HEAD];
            frame.push(STATE);
            encode(
                &(
                    base.history,
                    base.node_history,
                    0u64,
                    base.state,
                    base.journal,
                ),
                &mut frame,
            );
            seal(&mut frame, salt);
            out.write_all(&frame)
        })?;
    }
    for (first, file) in logs {
        retire(&file, first, &dest, sync)?;
    }
    Ok(())
}

/// One frame of an offline timeline. Entries use the news projection's
/// controller time when present. Events can also carry their own time.
#[derive(Debug)]
pub struct Batch {
    /// First commit in the frame.
    pub first: u64,
    /// Last commit in the frame, inclusive.
    pub last: u64,
    /// Original order, including internal transitions.
    pub events: Vec<(Option<Time>, Event)>,
}

/// The initial state of a retained interval followed by committed transitions.
#[derive(Debug)]
pub struct Timeline {
    /// May already have running jobs when recording was enabled.
    pub initial: State,
    /// All complete frames in commit order.
    pub batches: Vec<Batch>,
}

impl Timeline {
    /// Read a stopped controller's state directory, a consistent copy or an
    /// archive alone. Does not start a store, run a plugin or restore any blob.
    ///
    /// # Errors
    /// Refuses a damaged or missing prefix, frame, commit or transition.
    pub fn read(dir: &Path) -> Result<Self, StoreError> {
        let archive = dir.join("events");
        let mut logs = match files(&archive) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(StoreError::Io(archive, e)),
        };
        // A crash between archiving and unlinking can leave both copies.
        // The original frame is authoritative until it has been removed.
        logs.extend(files(dir).map_err(StoreError::io(dir))?);
        let Some((&first, _)) = logs.first_key_value() else {
            return Err(StoreError::damaged(dir, 0, "no event segments"));
        };
        let (mut state, mut journal) = if first == 1 {
            (State::default(), Journal::default())
        } else {
            let base = first - 1;
            let source = if Kind::Snapshot.path(&archive, base).exists() {
                &archive
            } else {
                dir
            };
            let snap = snapshot::load(source, base)?;
            (snap.state, snap.journal)
        };
        let mut result = Self {
            initial: state.clone(),
            batches: Vec::new(),
        };
        let mut expected = first;
        for (number, path) in logs {
            if number != expected {
                return Err(StoreError::damaged(
                    &path,
                    0,
                    format!("expected commit {expected}"),
                ));
            }
            let mut frames = Frames::open(&path, Kind::Log, number)?;
            loop {
                let offset = match frames.next().map_err(StoreError::io(&path))? {
                    Next::End => break,
                    Next::Bad(at) => {
                        return Err(StoreError::damaged(
                            &path,
                            at,
                            "incomplete or corrupt frame",
                        ));
                    }
                    Next::Frame(at) => at,
                };
                let bad = |why: &str| StoreError::damaged(&path, offset, why);
                let (bounds, mut data) = frames
                    .body
                    .split_first_chunk::<16>()
                    .ok_or_else(|| bad("short commit"))?;
                let (start, last) = (le64(bounds), le64(&bounds[8..]));
                expected = purr_core::news::next_ticket(expected, start, last)
                    .ok_or_else(|| bad("gap, rollback or overflow in commit order"))?;
                let mut events = Vec::new();
                let mut times = BTreeMap::new();
                let before = state.applied;
                while !data.is_empty() {
                    let (tag, bytes, next) =
                        split_record(data).ok_or_else(|| bad("short record"))?;
                    match tag {
                        EVENT => {
                            let e: Event = decode_as(frames.version, bytes)
                                .ok_or_else(|| bad("invalid event"))?;
                            state.apply(&e).map_err(|e| bad(&e.to_string()))?;
                            events.push((None, e));
                        }
                        NEWS if frames.version >= 3 => {
                            let (cursor, news): (u64, Vec<Arc<News>>) =
                                decode_as(frames.version, bytes)
                                    .ok_or_else(|| bad("invalid projection"))?;
                            journal
                                .replay(cursor, state.applied, &news)
                                .map_err(|e| bad(&e))?;
                            times.extend(news.iter().map(|n| (n.position, n.at)));
                        }
                        BLOB | HISTORY | NODE_HISTORY => {}
                        _ => return Err(bad("invalid tag")),
                    }
                    data = next;
                }
                for (i, (at, _)) in events.iter_mut().enumerate() {
                    *at = times.get(&(before + i as u64 + 1)).copied();
                }
                result.batches.push(Batch {
                    first: start,
                    last,
                    events,
                });
            }
        }
        Ok(result)
    }
}
