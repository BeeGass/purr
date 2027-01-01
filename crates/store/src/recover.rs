//! Opening a store: the newest snapshot that can be read, then every later commit of the
//! log, in order. The only thing ever cut off is a torn write at the end of the log.

use std::collections::{BTreeSet, HashMap};
use std::fs::{self, DirBuilder, File, OpenOptions, TryLockError};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use purr_core::event::Event;
use purr_core::ids::BlobId;
use purr_core::job::Job;
use purr_core::node_history::HistoryEntry;
use purr_core::state::State;

use crate::blobs::{Place, Source};
use crate::bundles::Bundles;
use crate::format::{
    BLOB, EVENT, Frames, HEAD, HEADER, HISTORY, Kind, NODE_HISTORY, Next, OpenFile, VERSION,
    create, decode_as, encode, frame, le64, note, random, seal, split_record, sync_dir,
    sync_parent,
};
use crate::front::Left;
use crate::history::{Appender, Keys};
use crate::node_history::{NodeAppender, NodeKeys};
use crate::snapshot::{self, Loaded};
use crate::writer::Segment;
use crate::{Journal, StoreError};

/// Everything a [`crate::Store`] starts from.
pub(crate) struct Recovered {
    pub state: State,
    pub journal: Journal,
    pub key: [u64; 2],
    pub blobs: HashMap<BlobId, Place>,
    pub log: Segment,
    pub last: u64,
    pub history: Appender,
    pub node_history: NodeAppender,
    /// Bytes of log that the snapshot does not cover.
    pub log_bytes: u64,
    pub snapshot_len: u64,
    /// What the log had not been given yet when its last controller ended. It has it now.
    pub left: Left,
    pub lock: File,
}

#[derive(Default)]
struct Files {
    logs: BTreeSet<u64>,
    snapshots: BTreeSet<u64>,
    history: BTreeSet<u64>,
    node_history: BTreeSet<u64>,
}

pub(crate) fn recover(
    dir: &Path,
    sync: bool,
    history_limit: u64,
    keep_events: bool,
) -> Result<Recovered, StoreError> {
    let io = StoreError::io(dir);
    prepare(dir, sync).map_err(&io)?;
    check_locks(dir)?;
    let lock = lock(dir)?;
    let files = list(dir).map_err(&io)?;
    let key = key(dir, sync)?;

    let mut broken = None;
    let mut loaded = None;
    for &last in files.snapshots.iter().rev() {
        match snapshot::load(dir, last) {
            Ok(snapshot) => {
                loaded = Some((last, snapshot));
                break;
            }
            Err(e) => {
                broken.get_or_insert(e);
            }
        }
    }
    let (start, snapshot) = loaded.unwrap_or((0, Loaded::default()));
    let mut replay = Replay {
        state: snapshot.state,
        journal: snapshot.journal,
        blobs: snapshot.blobs,
        last: start,
        finished: Vec::new(),
        node_spans: Vec::new(),
        bundles: Vec::new(),
        log_bytes: 0,
        left: Left::read(dir).map_err(&io)?,
    };
    let logs: Vec<u64> = files
        .logs
        .range(start.saturating_add(1)..)
        .copied()
        .collect();
    // A snapshot is only written once the segment after it exists, and history only once
    // the first segment does.
    let missing = logs.is_empty()
        && (start > 0
            || broken.is_some()
            || !files.history.is_empty()
            || !files.node_history.is_empty());
    let newest = if missing {
        let path = Kind::Log.path(dir, start + 1);
        Err(StoreError::damaged(&path, 0, "the log is missing"))
    } else {
        replay.logs(dir, &logs, sync)
    };
    // An older snapshot will do if the log since then is complete. If it is not, the newer
    // snapshot that could not be read is the thing to report.
    let newest = match (newest, broken) {
        (Ok(newest), Some(e)) => {
            note(format_args!(
                "{e}; going on from the log since the snapshot before"
            ));
            newest
        }
        (Ok(newest), None) => newest,
        (Err(e), broken) => return Err(broken.unwrap_or(e)),
    };

    let mut history = Appender::open(dir, sync, history_limit, snapshot.history, &files.history)?;
    let finished = replay.finished.iter();
    let finished = finished.map(|(job, keys)| (job.as_slice(), *keys));
    history.append(finished, replay.last);
    let mut node_history = NodeAppender::open(
        dir,
        sync,
        history_limit,
        snapshot.node_history,
        &files.node_history,
    )?;
    let node_spans = replay.node_spans.iter();
    let node_spans = node_spans.map(|(entry, keys)| (entry.as_slice(), *keys));
    node_history.append(node_spans, replay.last);
    let bundles = Bundles::new(dir);
    for id in &replay.bundles {
        bundles.keep_place(*id, replay.blobs.get(id), sync);
    }

    let log = match newest {
        Some(log) => log,
        None => Segment::create(dir, replay.last + 1, sync).map_err(&io)?,
    };
    if sync {
        // What was just read may so far only be in the page cache, and nothing may be acted
        // on before it is on disk.
        let file = &log.file;
        file.file.sync_data().map_err(StoreError::io(&file.path))?;
        sync_dir(dir).map_err(&io)?;
    }
    snapshot::remove_replaced(dir, start, sync, keep_events).map_err(&io)?;
    replay.journal.align(replay.state.applied);
    Ok(Recovered {
        state: replay.state,
        journal: replay.journal,
        key,
        blobs: replay.blobs,
        log,
        last: replay.last,
        history,
        node_history,
        log_bytes: replay.log_bytes,
        snapshot_len: snapshot.len,
        left: replay.left,
        lock,
    })
}

/// The state while the log is applied to it.
struct Replay {
    state: State,
    journal: Journal,
    blobs: HashMap<BlobId, Place>,
    last: u64,
    /// Records of finished jobs found in the log.
    finished: Vec<(Vec<u8>, Keys)>,
    /// Closed node/reservation history spans found in the log.
    node_spans: Vec<(Vec<u8>, NodeKeys)>,
    /// The blobs to keep with them.
    bundles: Vec<BlobId>,
    log_bytes: u64,
    left: Left,
}

impl Replay {
    /// Applies the segments that start with the tickets in `logs` and returns the last one.
    fn logs(
        &mut self,
        dir: &Path,
        logs: &[u64],
        sync: bool,
    ) -> Result<Option<Segment>, StoreError> {
        let mut newest = None;
        for (i, &first) in logs.iter().enumerate() {
            let path = Kind::Log.path(dir, first);
            let io = StoreError::io(&path);
            if first != self.last + 1 {
                let what = format!("commits {} to {} are missing", self.last + 1, first - 1);
                return Err(StoreError::damaged(&path, 0, what));
            }
            let mut frames = Frames::open(&path, Kind::Log, first)?;
            let file = Arc::new(OpenFile::open(path.clone()).map_err(&io)?);
            let mut filled = frames.size;
            loop {
                match frames.next().map_err(&io)? {
                    Next::Frame(at) => self
                        .frame(frames.version, &frames.body, at + HEAD as u64, &file)
                        .map_err(|what| StoreError::damaged(&path, at, what))?,
                    Next::Bad(at) => {
                        let torn = i + 1 == logs.len()
                            && !intact_after(&file, at, frames.salt).map_err(&io)?;
                        if !torn {
                            return Err(StoreError::damaged(&path, at, "the log is corrupt"));
                        }
                        note(format_args!(
                            "{}: cutting off a torn write of {} bytes at offset {at}",
                            path.display(),
                            frames.size - at
                        ));
                        file.truncate(at, sync).map_err(&io)?;
                        filled = at;
                        break;
                    }
                    Next::End => break,
                }
            }
            if i + 1 == logs.len() {
                filled = filled.max(self.catch_up(&mut frames, &file, sync)?);
            }
            self.log_bytes += frames.pos - HEADER as u64;
            // A segment of an earlier version is read, but never appended to.
            newest = (frames.version == VERSION).then(|| Segment {
                file,
                first,
                salt: frames.salt,
                len: frames.pos,
                filled,
            });
        }
        Ok(newest)
    }

    /// Adds to the end of the log what was kept elsewhere and never got there. Returns where it
    /// ends then.
    fn catch_up(
        &mut self,
        frames: &mut Frames,
        file: &Arc<OpenFile>,
        sync: bool,
    ) -> Result<u64, StoreError> {
        if let Some(body) = self
            .left
            .recoverable(self.last, frames.version)
            .map_err(StoreError::io(&file.path))?
        {
            let at = frames.pos;
            let mut frame = vec![0; HEAD];
            frame.extend_from_slice(&body);
            seal(&mut frame, frames.salt);
            file.append(at, &frame)
                .and_then(|()| if sync { file.file.sync_data() } else { Ok(()) })
                .map_err(StoreError::io(&file.path))?;
            self.frame(frames.version, &body, at + HEAD as u64, file)
                .map_err(|what| StoreError::damaged(&file.path, at, what))?;
            frames.pos = at + frame.len() as u64;
        }
        Ok(frames.pos)
    }

    /// Applies the body of one log frame written by `version`, which is at `at` in `file`.
    fn frame(
        &mut self,
        version: u32,
        body: &[u8],
        at: u64,
        file: &Arc<OpenFile>,
    ) -> Result<(), String> {
        let expected = self.last + 1;
        let (first, upto) = (le64(body), body.get(8..).map_or(0, le64));
        if first != expected || upto < first {
            return Err(format!("expected commit {expected}"));
        }
        let mut rest = body.get(16..).unwrap_or_default();
        self.left.compare(first, upto, rest);
        while !rest.is_empty() {
            let (tag, payload, next) = split_record(rest).ok_or("a record is cut short")?;
            match tag {
                EVENT => {
                    let event: Event =
                        decode_as(version, payload).ok_or("an event cannot be decoded")?;
                    self.state.apply(&event).map_err(|e| e.to_string())?;
                }
                crate::format::NEWS if version >= 3 => {
                    let (before, news): (u64, Vec<Arc<purr_core::news::News>>) =
                        decode_as(version, payload)
                            .ok_or("an event projection cannot be decoded")?;
                    self.journal.replay(before, self.state.applied, &news)?;
                }
                HISTORY => {
                    let job: Job =
                        decode_as(version, payload).ok_or("a job record cannot be decoded")?;
                    // What goes into the history is of the version of its segment.
                    let mut record = payload.to_vec();
                    if version != VERSION {
                        record.clear();
                        encode(&job, &mut record);
                    }
                    self.finished.push((record, Keys::of(&job)));
                    self.bundles.extend(crate::bundled(&job));
                }
                NODE_HISTORY if version >= 6 => {
                    let entry: HistoryEntry = decode_as(version, payload)
                        .ok_or("a node history record cannot be decoded")?;
                    let mut record = payload.to_vec();
                    if version != VERSION {
                        record.clear();
                        encode(&entry, &mut record);
                    }
                    self.node_spans.push((record, NodeKeys::of(&entry)));
                }
                BLOB => {
                    let (id, content) = payload.split_first_chunk().ok_or("a blob is cut short")?;
                    let at = at + (body.len() - next.len() - content.len()) as u64;
                    let place = Place::new(Source::Disk(Arc::clone(file), at), content);
                    self.blobs.insert(BlobId(*id), place);
                }
                other => return Err(format!("unknown kind of record {other}")),
            }
            rest = next;
        }
        self.last = upto;
        Ok(())
    }
}

/// Whether an intact frame starts anywhere behind `at`. A write that was cut short has
/// nothing intact behind it; if something is there, the file is damaged.
pub(crate) fn intact_after(file: &OpenFile, at: u64, salt: u32) -> io::Result<bool> {
    let mut rest = Vec::new();
    (&file.file).seek(SeekFrom::Start(at + 1))?;
    (&file.file).read_to_end(&mut rest)?;
    Ok((0..rest.len()).any(|i| frame(&rest[i..], salt).is_some()))
}

/// Creates the directory, for its owner only.
fn prepare(dir: &Path, sync: bool) -> io::Result<()> {
    let missing: Vec<&Path> = dir
        .ancestors()
        .take_while(|p| !p.as_os_str().is_empty() && !p.exists())
        .collect();
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    if sync {
        for created in missing.iter().rev() {
            sync_parent(created)?;
        }
    }
    if fs::metadata(dir)?.permissions().mode() & 0o077 != 0 {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Refuses a mount that keeps file locks to this host, as NFS does with `nolock`: a
/// controller on another host would not be kept out of the same directory.
fn check_locks(dir: &Path) -> Result<(), StoreError> {
    let dev = fs::metadata(dir).map_err(StoreError::io(dir))?.dev();
    // As the C library splits a device number.
    let major = ((dev >> 32) & 0xffff_f000) | ((dev >> 8) & 0xfff);
    let minor = ((dev >> 12) & 0xffff_ff00) | (dev & 0xff);
    // Without /proc there is no telling, and no reason to refuse.
    let mounts = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    match local_lock_option(&mounts, &format!("{major}:{minor}")) {
        Some(option) => Err(StoreError::LocalLocks(dir.into(), option.into())),
        None => Ok(()),
    }
}

/// Mount options that keep `flock` to one host: NFS, Lustre, GFS2 and OCFS2, CIFS.
const LOCAL_LOCKS: [&str; 6] = [
    "nolock",
    "local_lock=all",
    "local_lock=flock",
    "localflock",
    "localflocks",
    "nobrl",
];

/// The option of the mount of device `id` that keeps locks local, if it has one.
fn local_lock_option<'a>(mountinfo: &'a str, id: &str) -> Option<&'a str> {
    mountinfo
        .lines()
        .filter(|line| line.split(' ').nth(2) == Some(id))
        .find_map(|line| {
            let (_, after) = line.split_once(" - ")?;
            after
                .split(' ')
                .nth(2)?
                .split(',')
                .find(|option| LOCAL_LOCKS.contains(option))
        })
}

/// How long to wait for the lock. A process that is being started holds what its parent had
/// open for an instant, so a store may still look taken when whoever had it has just ended.
const LOCK_WAIT: Duration = Duration::from_millis(500);

fn lock(dir: &Path) -> Result<File, StoreError> {
    let path = dir.join("lock");
    let io = StoreError::io(&path);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)
        .map_err(&io)?;
    let until = Instant::now() + LOCK_WAIT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) if Instant::now() < until => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(TryLockError::WouldBlock) => return Err(StoreError::Locked(dir.into())),
            Err(TryLockError::Error(e)) => return Err(io(e)),
        }
    }
}

/// The numbered files, after removing those that were never finished.
fn list(dir: &Path) -> io::Result<Files> {
    let mut files = Files::default();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if Path::new(name).extension().is_some_and(|e| e == "tmp") {
            fs::remove_file(entry.path())?;
            continue;
        }
        match Kind::parse(name) {
            Some((Kind::Log, number)) => files.logs.insert(number),
            Some((Kind::Snapshot, number)) => files.snapshots.insert(number),
            Some((Kind::History, number)) => files.history.insert(number),
            Some((Kind::NodeHistory, number)) => files.node_history.insert(number),
            Some((Kind::Index | Kind::Front, _)) | None => false,
        };
    }
    Ok(files)
}

/// The secret behind blob names, made when the store is.
fn key(dir: &Path, sync: bool) -> Result<[u64; 2], StoreError> {
    let path = dir.join("key");
    let io = StoreError::io(&path);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let bytes: [u8; 16] = random().map_err(&io)?;
            create(&path, sync, |f| f.write_all(&bytes)).map_err(&io)?;
            bytes.to_vec()
        }
        Err(e) => return Err(io(e)),
    };
    let Ok(bytes) = <[u8; 16]>::try_from(bytes) else {
        return Err(StoreError::damaged(&path, 0, "not 16 bytes"));
    };
    let key = u128::from_le_bytes(bytes);
    Ok([key as u64, (key >> 64) as u64])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mounts_with_local_locks_are_recognised() {
        let mounts = "\
22 1 259:2 / / rw,relatime shared:1 - ext4 /dev/sda2 rw,errors=remount-ro
40 22 0:44 / /state rw,relatime shared:9 - nfs4 server:/state rw,vers=4.2,hard,local_lock=none,addr=10.0.0.1
41 22 0:45 / /loose rw,relatime shared:10 - nfs server:/loose rw,vers=3,hard,nolock,local_lock=all
42 22 0:46 / /half rw shared:11 - nfs server:/half rw,vers=3,local_lock=flock
43 22 0:47 / /scratch rw shared:12 - lustre mgs@tcp:/fs rw,localflock,lazystatfs
44 22 0:48 / /shared rw shared:13 - lustre mgs@tcp:/fs rw,flock,lazystatfs
45 22 0:49 / /gfs rw shared:14 - gfs2 /dev/vg/gfs rw,localflocks
46 22 0:50 / /smb rw shared:15 - cifs //server/share rw,vers=3.1.1,nobrl";
        assert_eq!(local_lock_option(mounts, "259:2"), None);
        assert_eq!(local_lock_option(mounts, "0:44"), None);
        assert_eq!(local_lock_option(mounts, "0:45"), Some("nolock"));
        assert_eq!(local_lock_option(mounts, "0:46"), Some("local_lock=flock"));
        assert_eq!(local_lock_option(mounts, "0:47"), Some("localflock"));
        assert_eq!(local_lock_option(mounts, "0:48"), None);
        assert_eq!(local_lock_option(mounts, "0:49"), Some("localflocks"));
        assert_eq!(local_lock_option(mounts, "0:50"), Some("nobrl"));
        assert_eq!(local_lock_option(mounts, "9:9"), None);
    }
}
