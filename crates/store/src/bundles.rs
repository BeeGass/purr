//! The scripts and environments of jobs that were submitted with `--bundle`, kept as long as
//! their records, so that `purr rerun` can submit them again. Other blobs go once no job in
//! memory needs them.
//!
//! There is one file for each distinct content, named by its blob id, so the jobs of an array
//! or of a sweep share theirs. A file holds the CRC-32C of the content and then the content.
//! Environments hold secrets: only the controller's user may read the directory.

use std::fs::{self, DirBuilder, File};
use std::io::{self, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use purr_core::ids::BlobId;

use crate::blobs::Place;
use crate::format::note;

/// Where they are, inside the directory of the store.
const DIR: &str = "bundles";

/// Reads and keeps them. Cheap to clone; reading needs nothing else of the store.
#[derive(Clone, Debug)]
pub struct Bundles {
    dir: PathBuf,
}

impl Bundles {
    pub(crate) fn new(store: &Path) -> Self {
        Self {
            dir: store.join(DIR),
        }
    }

    fn path(&self, id: BlobId) -> PathBuf {
        let name = format!("{:032x}", u128::from_be_bytes(id.0));
        self.dir.join(name)
    }

    /// The content of a blob that was kept; `None` if it was not.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if reading the bundle file fails for a reason other
    /// than `NotFound`, or `InvalidData` if the file is truncated or fails its
    /// CRC-32C check.
    pub fn read(&self, id: BlobId) -> io::Result<Option<Vec<u8>>> {
        let path = self.path(id);
        let mut file = match fs::read(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let damaged = || {
            let what = format!("{} is damaged", path.display());
            io::Error::new(io::ErrorKind::InvalidData, what)
        };
        let content = file.split_off(4.min(file.len()));
        let crc = <[u8; 4]>::try_from(file).map_err(|_| damaged())?;
        if u32::from_le_bytes(crc) != crc32c::crc32c(&content) {
            return Err(damaged());
        }
        Ok(Some(content))
    }

    /// Keeps a blob, or notes that it is still wanted: it then lasts as long again.
    pub(crate) fn keep(&self, id: BlobId, content: &[u8], sync: bool) -> io::Result<()> {
        let path = self.path(id);
        if let Ok(file) = File::options().append(true).open(&path) {
            return file.set_modified(SystemTime::now());
        }
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.dir)?;
        let new = path.with_extension("new");
        let mut file = File::options()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&new)?;
        file.write_all(&crc32c::crc32c(content).to_le_bytes())?;
        file.write_all(content)?;
        if sync {
            file.sync_data()?;
        }
        fs::rename(&new, &path)?;
        if sync {
            File::open(&self.dir)?.sync_all()?;
        }
        Ok(())
    }

    /// Keeps the blob that is at this place. A failure costs only that its jobs cannot be
    /// submitted again.
    pub(crate) fn keep_place(&self, id: BlobId, place: Option<&Place>, sync: bool) {
        let Some(place) = place else {
            return;
        };
        let kept = place
            .read()
            .and_then(|content| self.keep(id, &content, sync));
        if let Err(e) = kept {
            note(format_args!("a script or environment is not kept: {e}"));
        }
    }

    /// Removes what has not been wanted since `cutoff`, in milliseconds since 1970: the
    /// records of the jobs that used it are forgotten.
    pub(crate) fn forget(&self, cutoff: i64) {
        let Ok(cutoff) = u64::try_from(cutoff) else {
            return;
        };
        let cutoff = UNIX_EPOCH + Duration::from_millis(cutoff);
        for entry in fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            let old = entry
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|at| at < cutoff);
            if old
                && let Err(e) = fs::remove_file(entry.path())
                && e.kind() != io::ErrorKind::NotFound
            {
                note(format_args!("{}: {e}", entry.path().display()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_kept_is_read_back_until_it_is_old() {
        let dir = tempfile::tempdir().expect("a directory");
        let bundles = Bundles::new(dir.path());
        let id = BlobId([7; 16]);
        assert_eq!(bundles.read(id).expect("read"), None);
        bundles.keep(id, b"#!/bin/sh\n", false).expect("kept");
        bundles.keep(id, b"#!/bin/sh\n", true).expect("kept again");
        let read = bundles.read(id).expect("read");
        assert_eq!(read.as_deref(), Some(&b"#!/bin/sh\n"[..]));
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("after 1970");
        let now = i64::try_from(now.as_millis()).expect("soon enough");
        bundles.forget(now - 60_000);
        assert!(bundles.read(id).expect("read").is_some());
        bundles.forget(i64::MIN);
        assert!(bundles.read(id).expect("read").is_some());
        bundles.forget(now + 60_000);
        assert_eq!(bundles.read(id).expect("read"), None);
    }

    #[test]
    fn a_damaged_file_is_not_taken_for_its_content() {
        let dir = tempfile::tempdir().expect("a directory");
        let bundles = Bundles::new(dir.path());
        let id = BlobId([1; 16]);
        bundles.keep(id, b"environment", false).expect("kept");
        let path = bundles.path(id);
        let mut bytes = fs::read(&path).expect("there");
        *bytes.last_mut().expect("not empty") ^= 1;
        fs::write(&path, &bytes).expect("written");
        assert!(bundles.read(id).is_err());
        fs::write(&path, b"ab").expect("written");
        assert!(bundles.read(id).is_err());
    }
}
