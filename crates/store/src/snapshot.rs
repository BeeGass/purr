//! Snapshots: the whole state and the blobs it still needs, so that the log before them can
//! be dropped.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use purr_core::ids::BlobId;
use purr_core::state::State;

use crate::blobs::{Blobs, Place, Source, locked};
use crate::format::{
    BLOB, Frames, HEAD, HEADER, Kind, Next, OpenFile, STATE, Unsynced, create, decode_as, encode,
    header, is_full, must, note, random, seal, sync_dir,
};
use crate::history::Position;
use crate::writer::Progress;
use crate::{Journal, StoreError};

/// What the controller thread decided should go into a snapshot.
#[derive(Debug)]
pub(crate) struct Cut {
    pub keep_events: bool,
    pub state: State,
    pub journal: Journal,
    /// Blobs put from this epoch on stay, even if no job in `state` refers to them.
    pub epoch: u64,
}

/// A snapshot to write.
pub(crate) struct Task {
    pub dir: PathBuf,
    pub sync: bool,
    /// Last ticket it includes.
    pub last: u64,
    /// Where the history ended then.
    pub history: Position,
    /// Where the node/reservation history ended then.
    pub node_history: Position,
    /// What of them has to be on disk before there is a snapshot that says so.
    pub unsynced: [Unsynced; 2],
    pub cut: Cut,
    pub blobs: Arc<Blobs>,
    pub progress: Arc<Progress>,
}

impl Task {
    pub(crate) fn run(&self) {
        let path = Kind::Snapshot.path(&self.dir, self.last);
        match self.write(&path) {
            // A blob that cannot be read, or no space. Nothing has been removed yet, so the
            // store is no worse off without this snapshot and everything else keeps working.
            Err(e) if e.kind() == io::ErrorKind::InvalidData || is_full(&e) => {
                note(format_args!("no snapshot: {e}"));
            }
            written => must(written, "write", &path),
        }
        self.progress.snapshotting.store(false, Ordering::Release);
    }

    /// Forgets the blobs that nothing needs any more and returns the others.
    fn live_blobs(&self) -> Vec<(BlobId, Place)> {
        let jobs = self.cut.state.jobs.iter();
        let used: HashSet<BlobId> = jobs
            .flat_map(|j| {
                [Some(j.spec.env), j.spec.script]
                    .into_iter()
                    .flatten()
                    .chain(
                        j.work
                            .iter()
                            .flat_map(|w| w.artifacts.iter().map(|a| a.blob)),
                    )
            })
            .collect();
        let mut blobs = locked(&self.blobs);
        blobs.retain(|id, place| place.epoch >= self.cut.epoch || used.contains(id));
        blobs
            .iter()
            .map(|(id, place)| (*id, place.clone()))
            .collect()
    }

    /// No later snapshot does it: each only knows what was written since the one before.
    pub(crate) fn sync_history(&self) {
        if self.sync {
            (self.unsynced.iter()).for_each(|files| files.sync(&self.dir));
        }
    }

    fn write(&self, path: &Path) -> io::Result<()> {
        self.sync_history();
        let salt = u32::from_le_bytes(random()?);
        let places = self.live_blobs();
        let mut moved = Vec::with_capacity(places.len());
        let mut len = HEADER as u64;
        create(path, self.sync, |out| {
            out.write_all(&header(Kind::Snapshot, self.last, salt))?;
            let mut frame = vec![0; HEAD];
            frame.push(STATE);
            let head = (
                self.history,
                self.node_history,
                places.len() as u64,
                &self.cut.state,
                &self.cut.journal,
            );
            encode(&head, &mut frame);
            seal(&mut frame, salt);
            out.write_all(&frame)?;
            len += frame.len() as u64;
            for (id, place) in &places {
                frame.truncate(HEAD);
                frame.push(BLOB);
                frame.extend_from_slice(&id.0);
                frame.extend_from_slice(&place.read()?);
                seal(&mut frame, salt);
                out.write_all(&frame)?;
                moved.push((*id, len + (HEAD + 1 + 16) as u64));
                len += frame.len() as u64;
            }
            Ok(())
        })?;
        // Readers move to the new file before the old ones go.
        let file = Arc::new(OpenFile::open(path.into())?);
        let mut blobs = locked(&self.blobs);
        for (id, at) in moved {
            if let Some(place) = blobs.get_mut(&id) {
                place.source = Source::Disk(Arc::clone(&file), at);
            }
        }
        drop(blobs);
        self.progress.snapshot_len.store(len, Ordering::Relaxed);
        remove_replaced(&self.dir, self.last, self.sync, self.cut.keep_events)
    }
}

/// Removes the log segments and snapshots that the snapshot of ticket `last` replaces.
pub(crate) fn remove_replaced(
    dir: &Path,
    last: u64,
    sync: bool,
    keep_events: bool,
) -> io::Result<()> {
    if keep_events && last > 0 {
        crate::timeline::preserve(dir, last, sync)?;
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let replaced = match entry.file_name().to_str().and_then(Kind::parse) {
            Some((Kind::Log, first)) => first <= last,
            Some((Kind::Snapshot, of)) => of < last,
            _ => false,
        };
        if replaced {
            fs::remove_file(entry.path())?;
        }
    }
    if sync {
        sync_dir(dir)?;
    }
    Ok(())
}

/// What a snapshot holds.
#[derive(Default)]
pub(crate) struct Loaded {
    pub state: State,
    pub journal: Journal,
    pub history: Position,
    pub node_history: Position,
    pub blobs: HashMap<BlobId, Place>,
    pub len: u64,
}

pub(crate) fn load(dir: &Path, last: u64) -> Result<Loaded, StoreError> {
    let path = Kind::Snapshot.path(dir, last);
    let mut frames = Frames::open(&path, Kind::Snapshot, last)?;
    // Blobs stay where they are and are read through this handle.
    let file = Arc::new(OpenFile {
        file: fs::File::open(&path).map_err(StoreError::io(&path))?,
        path: path.clone(),
    });

    let version = frames.version;
    let (at, payload) = expect(&mut frames, STATE, &path)?;
    let decoded = if version < 3 {
        decode_as::<(Position, u64, State)>(version, payload).map(|(history, count, state)| {
            let journal = Journal::after(state.applied);
            (history, (0, 0), count, state, journal)
        })
    } else if version < 6 {
        decode_as::<(Position, u64, State, Journal)>(version, payload)
            .map(|(history, count, state, journal)| (history, (0, 0), count, state, journal))
    } else {
        decode_as::<(Position, Position, u64, State, Journal)>(version, payload)
    };
    let Some((history, node_history, count, state, journal)) =
        decoded.filter(|(_, _, _, s, j)| j.valid(s.applied))
    else {
        return Err(StoreError::damaged(
            &path,
            at,
            "the state cannot be decoded",
        ));
    };
    let mut blobs = HashMap::new();
    for _ in 0..count {
        let (at, payload) = expect(&mut frames, BLOB, &path)?;
        let Some((id, content)) = payload.split_first_chunk::<16>() else {
            return Err(StoreError::damaged(&path, at, "a blob is cut short"));
        };
        let source = Source::Disk(Arc::clone(&file), at + 16);
        blobs.insert(BlobId(*id), Place::new(source, content));
    }
    if frames.pos != frames.size {
        let what = "more follows the last blob";
        return Err(StoreError::damaged(&path, frames.pos, what));
    }
    Ok(Loaded {
        state,
        journal,
        history,
        node_history,
        blobs,
        len: frames.size,
    })
}

/// The payload of the next frame, which has to carry this tag, and its position.
fn expect<'a>(frames: &'a mut Frames, tag: u8, path: &Path) -> Result<(u64, &'a [u8]), StoreError> {
    let (at, what) = match frames.next().map_err(StoreError::io(path))? {
        Next::Frame(at) if frames.body.first() == Some(&tag) => {
            return Ok((at + (HEAD + 1) as u64, &frames.body[1..]));
        }
        Next::Frame(at) | Next::Bad(at) => (at, "bad frame"),
        Next::End => (frames.pos, "the file ends early"),
    };
    Err(StoreError::damaged(path, at, what))
}
