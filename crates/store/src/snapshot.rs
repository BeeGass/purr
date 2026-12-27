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

use crate::StoreError;
use crate::blobs::{Blobs, Place, Source, locked};
use crate::format::{
    BLOB, Frames, HEAD, HEADER, Kind, Next, OpenFile, STATE, create, decode_as, encode, header,
    is_full, must, note, random, seal, sync_dir,
};
use crate::history::Position;
use crate::writer::Progress;

/// What the controller thread decided should go into a snapshot.
#[derive(Debug)]
pub(crate) struct Cut {
    pub state: State,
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
    pub cut: Cut,
    pub blobs: Arc<Blobs>,
    pub progress: Arc<Progress>,
}

impl Task {
    pub(crate) fn run(self) {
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
            .flat_map(|j| [Some(j.spec.env), j.spec.script])
            .flatten()
            .collect();
        let mut blobs = locked(&self.blobs);
        blobs.retain(|id, place| place.epoch >= self.cut.epoch || used.contains(id));
        blobs
            .iter()
            .map(|(id, place)| (*id, place.clone()))
            .collect()
    }

    fn write(&self, path: &Path) -> io::Result<()> {
        let salt = u32::from_le_bytes(random()?);
        let places = self.live_blobs();
        let mut moved = Vec::with_capacity(places.len());
        let mut len = HEADER as u64;
        create(path, self.sync, |out| {
            out.write_all(&header(Kind::Snapshot, self.last, salt))?;
            let mut frame = vec![0; HEAD];
            frame.push(STATE);
            let head = (self.history, places.len() as u64, &self.cut.state);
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
        remove_replaced(&self.dir, self.last, self.sync)
    }
}

/// Removes the log segments and snapshots that the snapshot of ticket `last` replaces.
pub(crate) fn remove_replaced(dir: &Path, last: u64, sync: bool) -> io::Result<()> {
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
    pub history: Position,
    pub blobs: HashMap<BlobId, Place>,
    pub len: u64,
}

pub(crate) fn load(dir: &Path, last: u64) -> Result<Loaded, StoreError> {
    let path = Kind::Snapshot.path(dir, last);
    let mut frames = Frames::open(&path, Kind::Snapshot, last)?;
    // Blobs stay where they are and are read through this handle.
    let file = Arc::new(OpenFile::open(path.clone()).map_err(StoreError::io(&path))?);

    let version = frames.version;
    let (at, payload) = expect(&mut frames, STATE, &path)?;
    let Some((history, count, state)) = decode_as::<(Position, u64, State)>(version, payload)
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
        history,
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
