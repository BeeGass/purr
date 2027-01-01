//! What a node writes and removes for `sbcast` and `srun --bcast`. The processes that do it
//! are the job's user, as whoever writes a file of theirs has to be: the shepherd starts them
//! and feeds them.

use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{self, BufWriter, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use purr_core::step::FileSpec;
use purr_net::poll::Waker;
use rustix::fs::{CWD, RenameFlags, Timespec, Timestamps};
use rustix::io::Errno;

/// Buffer capacity for direct in-process file writes (64 KiB).
const DIRECT_BUFFER: usize = 64 << 10;
/// Process-wide sequence counter keeping temp filenames distinct across concurrent writers.
static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
mod tests;

/// The words that tell [`receive`] what to write.
pub(crate) fn arguments(spec: &FileSpec) -> Vec<String> {
    let times = spec.times.map_or_else(
        || "-".to_owned(),
        |(read, written)| format!("{read},{written}"),
    );
    vec![
        spec.path.clone(),
        format!("{:o}", spec.mode),
        spec.size.to_string(),
        times,
        u8::from(spec.force).to_string(),
        u8::from(spec.make_dir).to_string(),
    ]
}

fn parsed(args: &[String]) -> Option<FileSpec> {
    let [path, mode, size, times, force, make_dir] = args else {
        return None;
    };
    let times = match times.split_once(',') {
        Some((read, written)) => Some((read.parse().ok()?, written.parse().ok()?)),
        None => None,
    };
    Some(FileSpec {
        path: path.clone(),
        mode: u32::from_str_radix(mode, 8).ok()?,
        size: size.parse().ok()?,
        times,
        force: force == "1",
        make_dir: make_dir == "1",
        ..FileSpec::default()
    })
}

/// An error as the C library words it.
fn words(error: &io::Error) -> String {
    let text = error.to_string();
    let end = text.find(" (os error ").unwrap_or(text.len());
    text[..end].to_owned()
}

/// Writes standard input to the file that the arguments name, `purr receive`. Nothing of it
/// stays behind unless all of it came.
pub fn receive(args: &[String]) -> i32 {
    // The job that ends closes our input first, and nothing is left behind then.
    if let Ok(waker) = Waker::new() {
        let signals = [libc::SIGTERM, libc::SIGHUP, libc::SIGINT];
        let _ = purr_sys::signal::watch(&signals, waker.as_fd());
        #[expect(
            clippy::mem_forget,
            reason = "keeps the signal-handler wake fd open for the lifetime of purr receive"
        )]
        std::mem::forget(waker);
    }
    let written = accept(args, &mut io::stdin().lock());
    match written {
        Ok(()) => 0,
        Err(e) => {
            eprint!("{}", words(&e));
            1
        }
    }
}

fn accept(args: &[String], content: &mut dyn Read) -> io::Result<()> {
    let invalid = || io::Error::from(io::ErrorKind::InvalidInput);
    if args.len() == 7 {
        let digest = purr_net::layer::parse(&args[6]).ok_or_else(invalid)?;
        let spec = parsed(&args[..6]).ok_or_else(invalid)?;
        if spec.size == u64::MAX {
            return Err(invalid());
        }
        // The ordinary writer reads size + 1 bytes and requires EOF.
        // A checksum error at EOF prevents publication of the temporary.
        write(&spec, &mut purr_net::layer::Checking::new(content, digest))
    } else {
        write(&parsed(args).ok_or_else(invalid)?, content)
    }
}

/// Writes the content beside the file and then puts it in its place, all at once.
fn write(spec: &FileSpec, content: &mut dyn Read) -> io::Result<()> {
    let path = Path::new(&spec.path);
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    if spec.make_dir {
        match DirBuilder::new().mode(0o755).create(dir) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
            _ => {}
        }
    }
    if !spec.force && path.symlink_metadata().is_ok() {
        return Err(Errno::EXIST.into());
    }
    let name = name.to_string_lossy();
    let (temp, file) = beside(dir, &name)?;
    let done = fill(&file, content, spec).and_then(|()| place(&temp, path, spec.force));
    if done.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    done
}

/// Incremental atomic file writer used when an unprivileged shepherd already runs as the
/// exact job owner without mount-view isolation or SHA-256 layer verification.
pub(crate) struct DirectFileWriter {
    spec: FileSpec,
    temp: PathBuf,
    writer: Option<BufWriter<File>>,
    written: u64,
    committed: bool,
}

impl DirectFileWriter {
    /// Validates destination constraints and opens a private temp file beside `spec.path`.
    pub(crate) fn open(spec: FileSpec) -> io::Result<Self> {
        let path = Path::new(&spec.path);
        let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        if spec.make_dir {
            // Match `purr receive`'s `umask 0o077` on newly created `_libs` directories.
            match DirBuilder::new().mode(0o700).create(dir) {
                Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
                _ => {}
            }
        }
        if !spec.force && path.symlink_metadata().is_ok() {
            return Err(Errno::EXIST.into());
        }
        let name = name.to_string_lossy();
        let (temp, file) = beside(dir, &name)?;
        Ok(Self {
            spec,
            temp,
            writer: Some(BufWriter::with_capacity(DIRECT_BUFFER, file)),
            written: 0,
            committed: false,
        })
    }

    /// Appends `data`, aborting and unlinking the temporary file on oversize or I/O failure.
    pub(crate) fn write_chunk(&mut self, data: &[u8]) -> io::Result<()> {
        let next = self
            .written
            .checked_add(data.len() as u64)
            .ok_or_else(|| io::Error::other("the transfer was cut short"))?;
        if next > self.spec.size {
            self.cleanup();
            return Err(io::Error::other("the transfer was cut short"));
        }
        let Some(writer) = self.writer.as_mut() else {
            return Err(io::Error::other("the transfer was cut short"));
        };
        if let Err(err) = writer.write_all(data) {
            self.cleanup();
            return Err(err);
        }
        self.written = next;
        Ok(())
    }

    /// Verifies exact byte length, flushes, restores mode and timestamps, and atomically
    /// places the temporary file at `spec.path`.
    pub(crate) fn finish(mut self) -> io::Result<()> {
        if self.written != self.spec.size {
            self.cleanup();
            return Err(io::Error::other("the transfer was cut short"));
        }
        let Some(mut writer) = self.writer.take() else {
            self.cleanup();
            return Err(io::Error::other("the transfer was cut short"));
        };
        writer.flush()?;
        let file = writer
            .into_inner()
            .map_err(io::IntoInnerError::into_error)?;
        apply_metadata(&file, &self.spec)?;
        drop(file);
        place(&self.temp, Path::new(&self.spec.path), self.spec.force)?;
        self.committed = true;
        Ok(())
    }

    fn cleanup(&mut self) {
        self.writer = None;
        if !self.committed {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort unlink of aborted temp file
            let _ = std::fs::remove_file(&self.temp);
            self.committed = true;
        }
    }
}

impl Drop for DirectFileWriter {
    fn drop(&mut self) {
        self.cleanup();
    }
}

/// A new file next to the one that is to be written.
fn beside(dir: &Path, name: &str) -> io::Result<(PathBuf, File)> {
    let pid = std::process::id();
    let seq = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
    let mut open = OpenOptions::new();
    open.write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    // A name may be as long as names can be: the end of it is enough to tell it by.
    let end = &name[name.floor_char_boundary(name.len().saturating_sub(48))..];
    let mut n = 0;
    loop {
        let temp = dir.join(format!(".{end}.purr-{pid}-{seq}-{n}"));
        match open.open(&temp) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && n < 100 => n += 1,
            opened => return opened.map(|file| (temp, file)),
        }
    }
}

fn apply_metadata(file: &File, spec: &FileSpec) -> io::Result<()> {
    file.set_permissions(std::fs::Permissions::from_mode(spec.mode & 0o7777))?;
    if let Some((read, written)) = spec.times {
        let time = |nanos: i64| Timespec {
            tv_sec: nanos.div_euclid(1_000_000_000),
            tv_nsec: nanos.rem_euclid(1_000_000_000),
        };
        let times = Timestamps {
            last_access: time(read),
            last_modification: time(written),
        };
        rustix::fs::futimens(file, &times)?;
    }
    Ok(())
}

fn fill(mut file: &File, content: &mut dyn Read, spec: &FileSpec) -> io::Result<()> {
    let came = io::copy(&mut content.take(spec.size.saturating_add(1)), &mut file)?;
    if came != spec.size {
        return Err(io::Error::other("the transfer was cut short"));
    }
    apply_metadata(file, spec)
}

/// Puts the new file in place, over what is there only if `force`.
fn place(temp: &Path, path: &Path, force: bool) -> io::Result<()> {
    if force {
        return std::fs::rename(temp, path);
    }
    match rustix::fs::renameat_with(CWD, temp, CWD, path, RenameFlags::NOREPLACE) {
        // Filesystems that cannot do that can link, which never replaces.
        Err(Errno::NOSYS | Errno::INVAL | Errno::OPNOTSUPP) => {
            std::fs::hard_link(temp, path).and_then(|()| std::fs::remove_file(temp))
        }
        done => done.map_err(Into::into),
    }
}

/// Removes what was sent for the time of a job, `purr discard`: each file, and then each
/// directory, named with a `/` at its end, that is empty.
pub fn discard(args: &[String]) -> i32 {
    for path in args {
        let _ = match path.strip_suffix('/') {
            Some(dir) => std::fs::remove_dir(dir),
            None => std::fs::remove_file(path),
        };
    }
    0
}

#[cfg(test)]
mod direct_writer_tests {
    use std::os::unix::fs::MetadataExt;

    use super::*;

    fn dir_entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn direct_writer_commits_atomically_and_cleans_up_on_abort_or_bad_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bin");
        let spec = FileSpec {
            path: path.display().to_string(),
            mode: 0o751,
            size: 11,
            times: Some((1_000_000_000, 2_000_000_000)),
            force: false,
            make_dir: false,
            ..FileSpec::default()
        };

        let mut writer = DirectFileWriter::open(spec.clone()).unwrap();
        writer.write_chunk(b"hello ").unwrap();
        writer.write_chunk(b"world").unwrap();
        writer.finish().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"hello world");
        assert_eq!(path.metadata().unwrap().mode() & 0o7777, 0o751);
        assert_eq!(path.metadata().unwrap().mtime(), 2);

        // Non-force refuses existing destination.
        let err = DirectFileWriter::open(spec.clone()).err().unwrap();
        assert_eq!(words(&err), "File exists");

        // Short write leaves destination untouched and removes temp file.
        let forced = FileSpec {
            force: true,
            size: 5,
            ..spec
        };
        let mut short = DirectFileWriter::open(forced.clone()).unwrap();
        short.write_chunk(b"ab").unwrap();
        assert!(short.finish().is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"hello world");
        assert_eq!(dir_entries(dir.path()), ["bin"]);

        // Oversize write aborts and removes temp file.
        let mut over = DirectFileWriter::open(forced.clone()).unwrap();
        assert!(over.write_chunk(b"123456").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"hello world");
        assert_eq!(dir_entries(dir.path()), ["bin"]);

        // Drop without finish removes temp file.
        let mut dropped = DirectFileWriter::open(forced).unwrap();
        dropped.write_chunk(b"12").unwrap();
        drop(dropped);
        assert_eq!(std::fs::read(&path).unwrap(), b"hello world");
        assert_eq!(dir_entries(dir.path()), ["bin"]);
    }
}
