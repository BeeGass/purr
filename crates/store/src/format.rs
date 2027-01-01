//! The shapes of the files, and the file operations that have to be done right.
//!
//! All integers are little-endian or `postcard` variable-length ones, so the files move
//! between machines. Every file starts with a header: magic, format version, a number
//! (first ticket of a log segment, last ticket of a snapshot, number of a history segment),
//! a random salt and a CRC-32C of these. Frames follow: body length, CRC-32C of the body,
//! CRC-32C of those two, then the body. Both checksums start from the salt, so neither bytes
//! left over from an earlier file nor bytes a user put into a script can pass for a frame.
//!
//! A log frame holds one group commit: its first and last ticket, then records, each a tag,
//! a length and the payload. Zeros follow the last one. A snapshot frame holds a tag and one
//! payload, a history frame one job, an index frame the index of a history segment.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::StoreError;

/// The version of the files, and with it of the encoding of everything persisted: events,
/// state and job records are `postcard`, which has no optional fields. Enums only gain
/// variants at the end. A struct gains a field only at its end, with a new number in
/// [`purr_core::format`] and a `deserialize_with` that leaves it at its default when the
/// file being read is older. Older files are then still read, but not appended to. The
/// committed fixtures show whether any of this was forgotten.
pub(crate) const VERSION: u32 = purr_core::format::VERSION;
/// Size of a file header.
pub(crate) const HEADER: usize = 24;
/// Size of a frame head.
pub(crate) const HEAD: usize = 16;
/// Size of a record head in a log frame: tag and length.
pub(crate) const RECORD: usize = 5;
/// Initial zero-filled WAL segment size (`1 MiB`), allocated up front when a segment is created
/// so commits within the first extent overwrite allocated blocks below `i_size`.
pub(crate) const PREALLOC: u64 = 1 << 20;
/// Incremental zero-fill alignment (`1 MiB`) when a WAL segment grows past [`PREALLOC`].
pub(crate) const GROWTH: u64 = 1 << 20;

pub(crate) const EVENT: u8 = 1;
pub(crate) const HISTORY: u8 = 2;
pub(crate) const BLOB: u8 = 3;
pub(crate) const STATE: u8 = 4;
pub(crate) const NEWS: u8 = 5;
pub(crate) const NODE_HISTORY: u8 = 6;

/// The numbered files of a store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Log,
    Snapshot,
    History,
    Index,
    NodeHistory,
    Front,
}

impl Kind {
    const fn parts(self) -> (&'static [u8; 4], &'static str, &'static str) {
        match self {
            Self::Log => (b"PURW", "wal-", ".log"),
            Self::Snapshot => (b"PURS", "snap-", ".bin"),
            Self::History => (b"PURH", "history-", ".log"),
            Self::Index => (b"PURI", "history-", ".idx"),
            Self::NodeHistory => (b"PURN", "nodes-", ".log"),
            Self::Front => (b"PURF", "front-", ".log"),
        }
    }

    pub(crate) fn path(self, dir: &Path, number: u64) -> PathBuf {
        let (_, prefix, suffix) = self.parts();
        dir.join(format!("{prefix}{number:012}{suffix}"))
    }

    pub(crate) fn parse(name: &str) -> Option<(Self, u64)> {
        let kinds = [
            Self::Log,
            Self::Snapshot,
            Self::History,
            Self::Index,
            Self::NodeHistory,
        ];
        kinds.into_iter().find_map(|kind| {
            let (_, prefix, suffix) = kind.parts();
            let number = name.strip_prefix(prefix)?.strip_suffix(suffix)?;
            Some((kind, number.parse().ok()?))
        })
    }
}

pub(crate) fn header(kind: Kind, number: u64, salt: u32) -> [u8; HEADER] {
    let mut h = [0; HEADER];
    h[..4].copy_from_slice(kind.parts().0);
    h[4..8].copy_from_slice(&VERSION.to_le_bytes());
    h[8..16].copy_from_slice(&number.to_le_bytes());
    h[16..20].copy_from_slice(&salt.to_le_bytes());
    let crc = crc32c::crc32c(&h[..20]);
    h[20..].copy_from_slice(&crc.to_le_bytes());
    h
}

/// The salt and the version in the header of a file that should be of this kind and have
/// this number.
fn parse_header(h: &[u8; HEADER], kind: Kind, number: u64) -> Result<(u32, u32), String> {
    if h[..4] != *kind.parts().0 {
        return Err("not the expected kind of file".into());
    }
    let version = le32(&h[4..]);
    if version == 0 || version > VERSION {
        return Err(format!("format version {version} is not supported"));
    }
    if le32(&h[20..]) != crc32c::crc32c(&h[..20]) {
        return Err("header checksum does not match".into());
    }
    if le64(&h[8..]) != number {
        return Err("the header does not match the name of the file".into());
    }
    Ok((le32(&h[16..]), version))
}

/// The integer at the start of `data`, or zero if `data` is too short to hold one.
pub(crate) fn le32(data: &[u8]) -> u32 {
    data.first_chunk().copied().map_or(0, u32::from_le_bytes)
}

/// See [`le32`].
pub(crate) fn le64(data: &[u8]) -> u64 {
    data.first_chunk().copied().map_or(0, u64::from_le_bytes)
}

/// Fills in the head of `frame`, which is room for the head followed by the body.
pub(crate) fn seal(frame: &mut [u8], salt: u32) {
    let (head, body) = frame.split_at_mut(HEAD);
    head[..8].copy_from_slice(&(body.len() as u64).to_le_bytes());
    head[8..12].copy_from_slice(&crc32c::crc32c_append(salt, body).to_le_bytes());
    let check = crc32c::crc32c_append(salt, &head[..12]);
    head[12..].copy_from_slice(&check.to_le_bytes());
}

/// Body length and body checksum, if the head is intact.
fn open_head(head: &[u8; HEAD], salt: u32) -> Option<(u64, u32)> {
    let intact = le32(&head[12..]) == crc32c::crc32c_append(salt, &head[..12]);
    intact.then(|| (le64(head), le32(&head[8..])))
}

/// The body of the frame at the start of `data`, if the frame is whole and intact.
pub(crate) fn frame(data: &[u8], salt: u32) -> Option<&[u8]> {
    let (len, crc) = open_head(data.first_chunk()?, salt)?;
    let end = usize::try_from(len).ok()?.checked_add(HEAD)?;
    let body = data.get(HEAD..end)?;
    (crc32c::crc32c_append(salt, body) == crc).then_some(body)
}

/// What comes next in a file of frames.
pub(crate) enum Next {
    /// An intact frame that starts here; its body is in [`Frames::body`].
    Frame(u64),
    /// The bytes from here on are not an intact frame.
    Bad(u64),
    End,
}

/// Reads the frames of a file one at a time.
pub(crate) struct Frames {
    input: BufReader<File>,
    pub salt: u32,
    /// The version that wrote the file; decode its records with [`decode_as`].
    pub version: u32,
    /// Where the next frame starts.
    pub pos: u64,
    pub size: u64,
    pub body: Vec<u8>,
    /// Zeros may follow the last frame.
    filled: bool,
}

impl Frames {
    /// Opens a file and checks that it is what its name says.
    pub(crate) fn open(path: &Path, kind: Kind, number: u64) -> Result<Self, StoreError> {
        let io = StoreError::io(path);
        let file = File::open(path).map_err(&io)?;
        let size = file.metadata().map_err(&io)?.len();
        let mut input = BufReader::new(file);
        let mut header = [0; HEADER];
        if size < HEADER as u64 {
            return Err(StoreError::damaged(path, 0, "shorter than its header"));
        }
        input.read_exact(&mut header).map_err(&io)?;
        let (salt, version) = parse_header(&header, kind, number)
            .map_err(|what| StoreError::damaged(path, 0, what))?;
        Ok(Self {
            input,
            salt,
            version,
            pos: HEADER as u64,
            size,
            body: Vec::new(),
            filled: kind == Kind::Log,
        })
    }

    /// Reads on to the end. True if there is nothing but zeros.
    fn ends_in_zeros(&mut self) -> io::Result<bool> {
        loop {
            let some = self.input.fill_buf()?;
            if some.is_empty() || some.iter().any(|b| *b != 0) {
                return Ok(some.is_empty());
            }
            let read = some.len();
            self.input.consume(read);
        }
    }

    pub(crate) fn next(&mut self) -> io::Result<Next> {
        let at = self.pos;
        let left = self.size - at;
        if left == 0 {
            return Ok(Next::End);
        }
        let mut head = [0; HEAD];
        let there = left.min(HEAD as u64) as usize;
        self.input.read_exact(&mut head[..there])?;
        if self.filled && head == [0; HEAD] && self.ends_in_zeros()? {
            return Ok(Next::End);
        }
        if there < HEAD {
            return Ok(Next::Bad(at));
        }
        let Some((len, crc)) = open_head(&head, self.salt) else {
            return Ok(Next::Bad(at));
        };
        let Some(len) = usize::try_from(len)
            .ok()
            .filter(|_| len <= left - HEAD as u64)
        else {
            return Ok(Next::Bad(at));
        };
        self.body.resize(len, 0);
        self.input.read_exact(&mut self.body)?;
        if crc32c::crc32c_append(self.salt, &self.body) != crc {
            return Ok(Next::Bad(at));
        }
        self.pos = at + (HEAD + len) as u64;
        Ok(Next::Frame(at))
    }
}

/// Appends a record to the body of a log frame.
pub(crate) fn record(out: &mut Vec<u8>, tag: u8, payload: impl FnOnce(&mut Vec<u8>)) {
    out.push(tag);
    let at = out.len();
    out.extend_from_slice(&[0; 4]);
    payload(out);
    // A record holds one event, job or blob, all of which arrived in a message far below
    // 4 GB.
    let len = (out.len() - at - 4) as u32;
    out[at..at + 4].copy_from_slice(&len.to_le_bytes());
}

/// Splits off the first record: tag, payload and what follows.
pub(crate) fn split_record(data: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, rest) = data.split_first()?;
    let len = usize::try_from(le32(rest)).ok()?;
    let (payload, rest) = rest.get(4..)?.split_at_checked(len)?;
    Some((tag, payload, rest))
}

pub(crate) fn encode<T: Serialize + ?Sized>(value: &T, out: &mut Vec<u8>) {
    match postcard::to_extend(value, std::mem::take(out)) {
        Ok(bytes) => *out = bytes,
        // None of the types written here has a value that cannot be encoded.
        Err(e) => fatal(format_args!("cannot encode a record: {e}")),
    }
}

/// Decodes a value that has to use up all of `data`, written by this version.
pub(crate) fn decode<T: DeserializeOwned>(data: &[u8]) -> Option<T> {
    let (value, rest) = postcard::take_from_bytes(data).ok()?;
    rest.is_empty().then_some(value)
}

/// [`decode`] for what a file of `version` holds.
pub(crate) fn decode_as<T: DeserializeOwned>(version: u32, data: &[u8]) -> Option<T> {
    purr_core::format::read_as(version, || decode(data))
}

/// Creates a file so that it is there either in full or not at all.
pub(crate) fn create(
    path: &Path,
    sync: bool,
    fill: impl FnOnce(&mut BufWriter<File>) -> io::Result<()>,
) -> io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    let mut out = BufWriter::new(file);
    if let Err(e) = fill(&mut out) {
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort temp-file cleanup while returning the original fill error
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    let file = out.into_inner().map_err(io::IntoInnerError::into_error)?;
    if sync {
        file.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    if sync {
        sync_parent(path)?;
    }
    Ok(())
}

/// Files that were written to or created and not synced since.
#[derive(Debug, Default)]
pub(crate) struct Unsynced {
    files: Vec<Arc<OpenFile>>,
    created: bool,
}

impl Unsynced {
    pub(crate) fn written(&mut self, file: &Arc<OpenFile>) {
        if !self.files.last().is_some_and(|f| Arc::ptr_eq(f, file)) {
            self.files.push(Arc::clone(file));
        }
    }

    pub(crate) const fn created(&mut self) {
        self.created = true;
    }

    /// Makes them durable, with their names in `dir`.
    pub(crate) fn sync(&self, dir: &Path) {
        for file in &self.files {
            must(file.file.sync_data(), "sync", &file.path);
        }
        if self.created {
            must(sync_dir(dir), "sync", dir);
        }
    }
}

/// Makes what was created, renamed or removed in `dir` durable.
pub(crate) fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

/// [`sync_dir`] for the directory that `path` is in.
pub(crate) fn sync_parent(path: &Path) -> io::Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    sync_dir(parent.unwrap_or(Path::new(".")))
}

/// A file of the store that is read at random or appended to.
#[derive(Debug)]
pub(crate) struct OpenFile {
    pub file: File,
    pub path: PathBuf,
}

impl OpenFile {
    pub(crate) fn open(path: PathBuf) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(true).open(&path)?;
        Ok(Self { file, path })
    }

    /// Appends to the file, which is `len` long: everything or nothing.
    pub(crate) fn append(&self, len: u64, data: &[u8]) -> io::Result<()> {
        match self.file.write_all_at(data, len) {
            Err(e) => self.file.set_len(len).and(Err(e)),
            done => done,
        }
    }

    /// Cuts the file off at `len`.
    pub(crate) fn truncate(&self, len: u64, sync: bool) -> io::Result<()> {
        self.file.set_len(len)?;
        if sync {
            self.file.sync_all()?;
        }
        Ok(())
    }
}

pub(crate) fn random<const N: usize>() -> io::Result<[u8; N]> {
    let mut out = [0; N];
    File::open("/dev/urandom")?.read_exact(&mut out)?;
    Ok(out)
}

/// Says something the administrator should know.
pub(crate) fn note(message: fmt::Arguments<'_>) {
    let _ = writeln!(io::stderr(), "purr store: {message}");
}

/// After a failed write or sync the kernel may have dropped the data while still serving it
/// from its cache, so nothing that follows can be trusted: stop and let recovery sort it out.
pub(crate) fn fatal(message: fmt::Arguments<'_>) -> ! {
    note(format_args!("{message}; aborting"));
    std::process::abort()
}

/// [`fatal`] for a result, naming the file.
pub(crate) fn must<T>(result: io::Result<T>, what: &str, path: &Path) -> T {
    result.unwrap_or_else(|e| fatal(format_args!("cannot {what} {}: {e}", path.display())))
}

/// True if a write failed for lack of space and nothing else.
pub(crate) fn is_full(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
    )
}

/// [`must`] for something that writes, which is tried again and again while there is no
/// space. Nothing is acknowledged in the meantime, so nothing is lost, and what is there can
/// still be read. Starting anew would not help.
pub(crate) fn patiently<T>(what: &str, path: &Path, mut write: impl FnMut() -> io::Result<T>) -> T {
    let mut waited = false;
    loop {
        let result = write();
        match &result {
            Err(e) if is_full(e) => {
                if !waited {
                    note(format_args!(
                        "cannot {what} {}: {e}; waiting",
                        path.display()
                    ));
                }
                waited = true;
                std::thread::sleep(Duration::from_secs(1));
            }
            _ => {
                if waited && result.is_ok() {
                    note(format_args!("there is space again"));
                }
                return must(result, what, path);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_disk_is_waited_for() {
        let mut tries = 0;
        let written = patiently("write", Path::new("x"), || {
            tries += 1;
            if tries == 1 {
                return Err(io::Error::from_raw_os_error(28));
            }
            Ok(tries)
        });
        assert_eq!(written, 2);
    }

    #[test]
    fn a_failed_append_leaves_nothing_behind() {
        let dir = tempfile::tempdir().expect("a directory");
        let path = dir.path().join("f");
        fs::write(&path, b"abc").expect("written");
        let file = OpenFile::open(path.clone()).expect("opened");
        // As if the file had grown by a part of the write.
        assert!(file.append(2, b"").is_ok());
        file.append(3, b"de").expect("appended");
        assert_eq!(fs::read(&path).expect("read"), b"abcde");
        let read_only = OpenFile {
            file: File::open(&path).expect("opened"),
            path,
        };
        assert!(read_only.append(5, b"f").is_err());
    }
}
