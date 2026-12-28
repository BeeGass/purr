//! The file of `PURR_OUTCOME`, on the first node of a job: a program writes what it found
//! there as `name=value` lines, and the report takes it to the controller.

use std::fs::File;
use std::io::{self, Read as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

use purr_core::outcome::{self, Entries};
use rustix::process::{Gid, Uid};

use super::{Shepherd, log, reason};
use crate::spool;

impl Shepherd {
    /// Makes the file, writable by the job's owner and nobody else. The directory of the run
    /// keeps them from replacing it with anything.
    pub(super) fn make_outcome_file(&mut self) {
        let path = self.dir.join(spool::OUTCOME);
        let cred = &self.info.spec.cred;
        let made = spool::create(&path, 0o600).and_then(|file| {
            if self.root {
                let (uid, gid) = (Uid::from_raw(cred.uid), Gid::from_raw(cred.gid));
                rustix::fs::fchown(&file, Some(uid), Some(gid))?;
            }
            Ok(())
        });
        match made {
            Ok(()) => self.outcome_file = Some(path),
            Err(e) => log(format!(
                "cannot make the file for the outcome: {}",
                reason(&e)
            )),
        }
    }

    /// What the job wrote there; nothing where there is no file.
    pub(super) fn found(&self) -> Entries {
        let Some(path) = &self.outcome_file else {
            return Entries::new();
        };
        match read(path) {
            Ok(text) => outcome::parse(&text),
            Err(e) => {
                log(format!("cannot read the outcome: {}", reason(&e)));
                Entries::new()
            }
        }
    }
}

/// As much of the file as is read, never through a link and never from anything but a file.
fn read(path: &Path) -> io::Result<String> {
    let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
    let file = File::options()
        .read(true)
        .custom_flags(flags.bits() as i32)
        .open(path)?;
    let mut text = Vec::new();
    if file.metadata()?.is_file() {
        file.take(outcome::FILE as u64).read_to_end(&mut text)?;
    }
    Ok(String::from_utf8_lossy(&text).into_owned())
}
