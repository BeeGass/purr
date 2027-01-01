//! Bind a volatile commit stream to one directory instance on one boot.
//! A backup carries the marker, never authority to consume the source's stream.

use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::format::{HEAD, Kind, create, frame, random, seal};

const MARKER: &str = "front";
const TAG: u32 = u32::from_le_bytes(*b"PFR1");

/// Identity shared by the runtime commit files and the durable job-number fence.
/// Moving a directory on the same filesystem keeps its identity. Copying it
/// (including a snapshot mounted elsewhere) must not inherit its recovery rights.
///
/// # Errors
/// Returns the directory or boot identity read error instead of guessing the owner.
pub fn runtime_owner(store: &Path) -> io::Result<String> {
    let metadata = fs::metadata(store)?;
    #[cfg(target_os = "linux")]
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    #[cfg(not(target_os = "linux"))]
    let boot = "local";
    if boot.trim().is_empty() {
        return Err(io::Error::other(
            "missing boot identity for runtime recovery",
        ));
    }
    Ok(format!(
        "{}:{}:{}",
        boot.trim(),
        metadata.dev(),
        metadata.ino()
    ))
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Binding {
    owner: String,
    generation: u64,
    directory: Vec<u8>,
}

impl Binding {
    pub(super) fn new(store: &Path, runtime: &Path) -> io::Result<Self> {
        Ok(Self {
            owner: runtime_owner(store)?,
            // Each open owns a distinct pair, even for cloned stores sharing a runtime.
            generation: u64::from_le_bytes(random()?) & !1,
            directory: fs::canonicalize(runtime)?.into_os_string().into_vec(),
        })
    }

    pub(super) fn number(&self, half: usize) -> u64 {
        self.generation | half as u64
    }

    pub(super) fn path(&self, half: usize) -> PathBuf {
        let dir = std::ffi::OsString::from_vec(self.directory.clone());
        Kind::Front.path(Path::new(&dir), self.number(half))
    }

    pub(super) fn publish(&self, store: &Path) -> io::Result<()> {
        let mut data = vec![0; HEAD];
        data.extend(postcard::to_stdvec(self).map_err(io::Error::other)?);
        seal(&mut data, TAG);
        create(&store.join(MARKER), true, |file| file.write_all(&data))
    }

    pub(super) fn read(store: &Path) -> io::Result<Option<Self>> {
        let bytes = match fs::read(store.join(MARKER)) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let invalid = || {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid or unbound runtime marker; recover with its original writer before upgrading",
            )
        };
        let data = frame(&bytes, TAG)
            .filter(|body| body.len() + HEAD == bytes.len())
            .ok_or_else(invalid)?;
        let binding: Self = postcard::from_bytes(data).map_err(|_| invalid())?;
        if binding.generation & 1 != 0 || !binding.directory.starts_with(b"/") {
            return Err(invalid());
        }
        Ok(Some(binding))
    }

    pub(super) fn belongs_to(&self, store: &Path) -> io::Result<bool> {
        Ok(self.owner == runtime_owner(store)?)
    }

    // Remove the pointer first. An interruption after this point can leave an
    // orphan, but never a live pointer to an already removed half.
    pub(super) fn retire(&self, store: &Path) -> io::Result<()> {
        if Self::read(store)?.as_ref() != Some(self) {
            return Err(io::Error::other("runtime log changed before retirement"));
        }
        let marker = store.join(MARKER);
        fs::remove_file(&marker)?;
        if self.belongs_to(store)? {
            for i in 0..2 {
                fs::remove_file(self.path(i))?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::front::{Front, Left};

    #[test]
    fn ownership_is_checked_before_opening_or_removing_either_half() {
        let state = tempfile::tempdir().unwrap();
        let memory = tempfile::tempdir().unwrap();
        let source = Front::open(state.path(), memory.path()).unwrap();
        let mut copied = Binding::read(state.path()).unwrap().unwrap();
        copied.owner = "previous-boot".into();
        copied.publish(state.path()).unwrap();
        assert!(
            source.retire().is_err(),
            "old owner cannot retire the new marker"
        );
        let half = copied.path(0);
        fs::write(&half, b"unrelated").unwrap();
        let left = Left::read(state.path()).unwrap();
        assert!(left.commits.is_empty());
        left.remove().unwrap();
        assert_eq!(fs::read(half).unwrap(), b"unrelated");
        assert!(copied.path(1).exists());
    }

    #[test]
    fn failed_recovery_preserves_evidence() {
        let state = tempfile::tempdir().unwrap();
        let memory = tempfile::tempdir().unwrap();
        let original = Front::open(state.path(), memory.path()).unwrap();
        let marker = state.path().join(MARKER);
        let bytes = fs::read(&marker).unwrap();
        for broken in [b"/path/without/owner".as_slice(), &bytes[1..]] {
            fs::write(&marker, broken).unwrap();
            assert!(Left::read(state.path()).is_err());
        }
        fs::write(&marker, &bytes).unwrap();
        let half = original.binding.path(1);
        fs::write(&half, b"invalid header").unwrap();
        assert!(Left::read(state.path()).is_err());
        fs::remove_file(half).unwrap();
        assert!(Left::read(state.path()).is_err());
        assert!(original.binding.path(0).exists());
        assert_eq!(fs::read(marker).unwrap(), bytes);
    }
}
