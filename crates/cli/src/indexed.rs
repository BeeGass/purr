//! Private logs of the output a step sends to its client. Only the client opens these
//! files, as the caller. Neither a daemon nor the controller needs access to them.

mod format;
mod read;
#[cfg(test)]
mod tests;
mod write;

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use purr_core::ids::Run;
use purr_core::time::Time;
use rustix::fs::OFlags;
use serde::{Deserialize, Serialize};

pub(crate) use read::Selection;
pub(crate) use write::Capture;

/// A job number alone could select the output of a different cluster, a previous attempt
/// or a previous use of the number. The run start is also in the accounting record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Identity {
    cluster: String,
    run: Run,
    started: Time,
}

fn invalid(why: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, why)
}

fn state_home() -> io::Result<PathBuf> {
    let absolute = |name| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    absolute("XDG_STATE_HOME")
        .or_else(|| Some(absolute("HOME")?.join(".local/state")))
        .ok_or_else(|| invalid("set HOME or XDG_STATE_HOME to an absolute path for indexed logs"))
}

fn private(meta: &fs::Metadata, file: bool) -> io::Result<()> {
    let right_kind = if file {
        meta.is_file() && meta.nlink() == 1
    } else {
        meta.is_dir()
    };
    if !right_kind || meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o077 != 0
    {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "the indexed log must be private to its owner",
        ));
    }
    Ok(())
}

impl Identity {
    /// No path from the submitted job is opened. Directory components below the caller's
    /// state directory are checked separately, including on a read.
    fn directory(&self, base: &Path, create: bool) -> io::Result<PathBuf> {
        if matches!(self.cluster.as_str(), "" | "." | "..") || self.cluster.contains('/') {
            return Err(invalid("invalid cluster name for indexed logs"));
        }
        let mut dir = base.join("purr");
        if create {
            DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
        }
        let meta = dir.symlink_metadata()?;
        if !meta.is_dir()
            || meta.uid() != rustix::process::geteuid().as_raw()
            || meta.mode() & 0o022 != 0
        {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "unsafe purr state directory",
            ));
        }
        let run = format!("{}.{}.{}", self.run.job, self.run.attempt, self.started.0);
        for part in ["steps", &self.cluster, &run] {
            dir.push(part);
            if create {
                match DirBuilder::new().mode(0o700).create(&dir) {
                    Ok(()) => {}
                    Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e),
                }
            }
            private(&dir.symlink_metadata()?, false)?;
        }
        Ok(dir)
    }
}

fn open(dir: &Path, step: u32, suffix: &str, create: bool) -> io::Result<File> {
    let path = dir.join(format!("{step}.{suffix}"));
    let mut options = OpenOptions::new();
    let flags = OFlags::NOFOLLOW | OFlags::NONBLOCK;
    options.custom_flags(flags.bits() as i32);
    if create {
        options.write(true).create_new(true).mode(0o600);
    } else {
        private(&path.symlink_metadata()?, true)?;
        options.read(true);
    }
    let file = options.open(path)?;
    private(&file.metadata()?, true)?;
    Ok(file)
}
