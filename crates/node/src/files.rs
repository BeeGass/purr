//! What a node writes and removes for `sbcast` and `srun --bcast`. The processes that do it
//! are the job's user, as whoever writes a file of theirs has to be: the shepherd starts them
//! and feeds them.

use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::AsFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

use purr_core::step::FileSpec;
use purr_net::poll::Waker;
use rustix::fs::{CWD, RenameFlags, Timespec, Timestamps};
use rustix::io::Errno;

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

/// A new file next to the one that is to be written.
fn beside(dir: &Path, name: &str) -> io::Result<(std::path::PathBuf, File)> {
    let pid = std::process::id();
    let mut open = OpenOptions::new();
    open.write(true).create_new(true).mode(0o600);
    // A name may be as long as names can be: the end of it is enough to tell it by.
    let end = &name[name.floor_char_boundary(name.len().saturating_sub(64))..];
    let mut n = 0;
    loop {
        let temp = dir.join(format!(".{end}.purr-{pid}-{n}"));
        match open.open(&temp) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && n < 100 => n += 1,
            opened => return opened.map(|file| (temp, file)),
        }
    }
}

fn fill(mut file: &File, content: &mut dyn Read, spec: &FileSpec) -> io::Result<()> {
    let came = io::copy(&mut content.take(spec.size.saturating_add(1)), &mut file)?;
    if came != spec.size {
        return Err(io::Error::other("the transfer was cut short"));
    }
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
