//! One serialized equipment transaction per node. This register is outside
//! job directories so a report confirmation cannot erase the proof needed
//! by a later memory-release query. The controller keeps a node fenced until
//! it has durably accepted the matching response in the same spool epoch.

use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use purr_core::ids::Run;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{MANAGED, Saved, lock, saved, spool};

// Couple enrollment to the existing epoch inode. Losing the hardware
// journal with its run directories cannot make this look like a fresh spool.
const ANCHOR: &str = "user.purr.hardware-enrolled-v1";
const REGISTER: &str = "hardware-clearance-v1";

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Stage {
    Idle,
    /// The daemon may have dispatched the launch. No hardware writes yet.
    Offered(Run),
    /// The supervisor has a synced intent and may mutate hardware.
    Owned(Run, String),
    /// The baseline was checked under the lock before retiring this owner.
    Restored(Run, String),
    /// The offered launch was withdrawn under the lock before activation.
    Withdrawn(Run),
}

#[derive(Serialize, Deserialize)]
struct Register {
    epoch: [u8; 16],
    stage: Stage,
    /// A controller grant that never reached local admission. Keep this
    /// separately so a delayed check cannot replace a restoration receipt.
    undelivered: Option<Run>,
}

fn invalid() -> io::Error {
    io::Error::other("missing or inconsistent hardware clearance evidence")
}

fn read(dir: &Path, name: &str) -> io::Result<Option<Vec<u8>>> {
    let file = match File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(dir.join(name))
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let info = file.metadata()?;
    // The spool epoch is a public identity. Ownership records are private.
    let forbidden = if name == "epoch" { 0o022 } else { 0o077 };
    if !info.is_file()
        || info.uid() != rustix::process::geteuid().as_raw()
        || info.mode() & forbidden != 0
        || info.nlink() != 1
        || info.len() > 4096
    {
        return Err(invalid());
    }
    let mut bytes = Vec::new();
    file.take(4097).read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}

fn persist(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    let path = dir.join(name);
    spool::write(&path, bytes)?;
    spool::sync_dir(dir)
}

fn epoch(dir: &Path) -> io::Result<[u8; 16]> {
    read(dir, "epoch")?
        .ok_or_else(invalid)?
        .try_into()
        .map_err(|_| invalid())
}

impl Register {
    fn read(dir: &Path) -> io::Result<Option<Self>> {
        let record = read(dir, REGISTER)?;
        let mut marker = [0_u8; 16];
        let anchor = match rustix::fs::lgetxattr(dir.join("epoch"), ANCHOR, &mut marker[..]) {
            Ok(16) => Some(marker),
            Ok(_) => return Err(invalid()),
            Err(rustix::io::Errno::NODATA | rustix::io::Errno::OPNOTSUPP) => None,
            Err(e) => return Err(e.into()),
        };
        let (anchor, record) = match (anchor, record) {
            (None, None) => return Ok(None),
            (Some(anchor), Some(record)) => (anchor, record),
            _ => return Err(invalid()),
        };
        let (digest, payload) = record.split_first_chunk::<32>().ok_or_else(invalid)?;
        if Sha256::digest(payload).as_slice() != digest {
            return Err(invalid());
        }
        let (state, tail) = postcard::take_from_bytes::<Self>(payload).map_err(|_| invalid())?;
        if !tail.is_empty() || anchor != state.epoch || state.epoch != epoch(dir)? {
            return Err(invalid());
        }
        Ok(Some(state))
    }

    fn get(dir: &Path) -> io::Result<Self> {
        Self::read(dir)?.ok_or_else(invalid)
    }

    fn save(&self, dir: &Path) -> io::Result<()> {
        let payload = postcard::to_stdvec(self).map_err(io::Error::other)?;
        let mut bytes = Sha256::digest(&payload).to_vec();
        bytes.extend_from_slice(&payload);
        persist(dir, REGISTER, &bytes)
    }

    fn terminal(&self, run: Run) -> bool {
        matches!(self.stage, Stage::Restored(r, _) | Stage::Withdrawn(r) if r == run)
            || self.undelivered == Some(run)
    }

    fn pending(&self) -> Option<Run> {
        match self.stage {
            Stage::Offered(run) | Stage::Owned(run, _) => Some(run),
            Stage::Idle | Stage::Restored(..) | Stage::Withdrawn(_) => None,
        }
    }
}

/// Before the first managed launch, establish a durable negative baseline.
/// Never replace a missing half or adopt a job from a pre-enrollment spool.
pub(crate) fn enroll(dir: &Path, current: [u8; 16]) -> io::Result<()> {
    if let Some(state) = Register::read(dir)? {
        return if current == state.epoch {
            Ok(())
        } else {
            Err(invalid())
        };
    }
    let _guard = lock(dir)?;
    if epoch(dir)? != current || saved(dir)?.is_some() || Register::read(dir)?.is_some() {
        return Err(invalid());
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry
            .file_name()
            .to_str()
            .and_then(spool::parse_run)
            .is_some()
            && entry.path().join(MANAGED).try_exists()?
        {
            return Err(invalid());
        }
    }
    let identity = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir.join("epoch"))?;
    rustix::fs::fsetxattr(&identity, ANCHOR, &current, rustix::fs::XattrFlags::CREATE)?;
    identity.sync_all()?;
    Register {
        epoch: current,
        stage: Stage::Idle,
        undelivered: None,
    }
    .save(dir)
}

/// Startup, launch and reboot all consult the independent register.
pub(super) fn pending(dir: &Path) -> io::Result<Option<Run>> {
    let state = Register::read(dir)?;
    let intent = saved(dir)?;
    match (state.as_ref().map(|s| &s.stage), intent) {
        (Some(Stage::Owned(run, owner) | Stage::Restored(run, owner)), Some(i))
            if *run == i.run && *owner == i.owner =>
        {
            Ok(Some(*run))
        }
        (Some(Stage::Offered(run)), Some(i)) if *run == i.run => Ok(Some(*run)),
        (Some(Stage::Owned(..)), None) | (_, Some(_)) => Err(invalid()),
        (_, None) => Ok(state.and_then(|s| s.pending())),
    }
}

pub(crate) fn available(dir: &Path, run: Run) -> io::Result<()> {
    if saved(dir)?.is_some()
        || Register::read(dir)?.is_some_and(|s| s.pending().is_some() || s.terminal(run))
    {
        return Err(invalid());
    }
    Ok(())
}

/// A failed initial connection can race the supervisor's first payload.
/// Only positive pre-payload evidence justifies a retryable launch error.
pub(crate) fn before_payload(dir: &Path, run: Run) -> bool {
    let Ok(state) = Register::get(dir) else {
        return false;
    };
    match (state.stage, saved(dir)) {
        (Stage::Offered(r), Ok(None)) => r == run,
        (Stage::Owned(r, owner), Ok(Some(intent))) => {
            r == run
                && intent.run == run
                && owner == intent.owner
                && intent.phase == super::Phase::Preparing
        }
        _ => false,
    }
}

pub(crate) fn offer(dir: &Path, run: Run) -> io::Result<()> {
    let _guard = lock(dir)?;
    let mut state = Register::get(dir)?;
    if saved(dir)?.is_some() || state.pending().is_some() || state.terminal(run) {
        return Err(invalid());
    }
    state.stage = Stage::Offered(run);
    state.save(dir)
}

/// Called under the supervisor's lock, with the hardware intent durable.
pub(super) fn activate(dir: &Path, intent: &Saved) -> io::Result<()> {
    let mut state = Register::get(dir)?;
    if state.stage != Stage::Offered(intent.run) || saved(dir)?.as_ref() != Some(intent) {
        return Err(invalid());
    }
    state.stage = Stage::Owned(intent.run, intent.owner.clone());
    state.save(dir)
}

pub(super) fn admitted(dir: &Path, run: Run) -> io::Result<()> {
    if Register::get(dir)?.stage != Stage::Offered(run) {
        return Err(invalid());
    }
    Ok(())
}

pub(super) fn owns(dir: &Path, intent: &Saved) -> io::Result<bool> {
    let state = Register::get(dir)?;
    match state.stage {
        Stage::Owned(run, owner) if run == intent.run && owner == intent.owner => Ok(true),
        Stage::Restored(run, owner) if run == intent.run && owner == intent.owner => Ok(false),
        Stage::Offered(run) if run == intent.run => Ok(false),
        Stage::Idle
        | Stage::Offered(_)
        | Stage::Owned(..)
        | Stage::Restored(..)
        | Stage::Withdrawn(_) => Err(invalid()),
    }
}

/// Called under the same lock after independent, exact baseline readback.
pub(super) fn restored(dir: &Path, intent: &Saved) -> io::Result<()> {
    let mut state = Register::get(dir)?;
    if saved(dir)?.as_ref() != Some(intent)
        || !matches!(&state.stage,
        Stage::Owned(r, o) | Stage::Restored(r, o) if *r == intent.run && *o == intent.owner)
            && state.stage != Stage::Offered(intent.run)
    {
        return Err(invalid());
    }
    state.stage = Stage::Restored(intent.run, intent.owner.clone());
    state.save(dir)
}

/// The daemon holds the hardware lock. A delayed supervisor cannot advance
/// from Offered once it is withdrawn. A lost active intent is never a withdrawal.
pub(super) fn withdraw(dir: &Path, run: Run) -> io::Result<()> {
    let mut state = Register::get(dir)?;
    if state.stage == Stage::Offered(run) && saved(dir)?.is_none() {
        state.stage = Stage::Withdrawn(run);
        return state.save(dir);
    }
    if state.terminal(run) {
        return Ok(());
    }
    Err(invalid())
}

pub(crate) fn confirmed(dir: &Path, run: Run, completed: bool) -> io::Result<()> {
    let state = Register::get(dir)?;
    if saved(dir)?.is_none()
        && (matches!(state.stage, Stage::Restored(r, _) if r == run)
            || !completed && state.stage == Stage::Withdrawn(run))
    {
        return Ok(());
    }
    Err(invalid())
}

/// A same-epoch, ordered controller probe can close an undelivered grant
/// only with an intact register and no evidence of local managed admission.
/// The durable withdrawal precedes the response and fences a late launch.
pub(crate) fn released(dir: &Path, current: [u8; 16], run: Run, managed: bool) -> io::Result<()> {
    let _guard = lock(dir)?;
    let mut state = Register::get(dir)?;
    if state.epoch != current || saved(dir)?.is_some() || state.pending().is_some() {
        return Err(invalid());
    }
    if state.terminal(run) {
        return Ok(());
    }
    if managed || dir.join(spool::run_name(run)).join(MANAGED).try_exists()? {
        return Err(invalid());
    }
    state.undelivered = Some(run);
    state.save(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::equipment::{Phase, driver::Device};
    use purr_core::equipment::{Caps, Driver, Profile};
    use purr_core::ids::JobId;

    const RUN_ONE: Run = Run {
        job: JobId(91),
        attempt: 0,
    };
    const RUN_TWO: Run = Run {
        job: JobId(92),
        attempt: 1,
    };

    fn test_dir() -> Option<(tempfile::TempDir, [u8; 16])> {
        let dir = tempfile::tempdir().unwrap();
        spool::make_dir(dir.path(), 0o700).unwrap();
        let ep = spool::epoch(dir.path()).unwrap();
        let probe = File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(dir.path().join("epoch"))
            .unwrap();
        match rustix::fs::fsetxattr(
            &probe,
            "user.purr.probe",
            b"1",
            rustix::fs::XattrFlags::CREATE,
        ) {
            Ok(()) => {
                rustix::fs::fremovexattr(&probe, "user.purr.probe").unwrap();
                Some((dir, ep))
            }
            Err(rustix::io::Errno::OPNOTSUPP) => {
                println!("skipped: filesystem does not support user xattrs");
                None
            }
            Err(e) => panic!("xattr probe failed: {e}"),
        }
    }

    fn saved_for(run: Run, owner: &str) -> Saved {
        Saved {
            run,
            owner: owner.into(),
            profile: Profile {
                name: "p".into(),
                partition: "main".into(),
                default: true,
                driver: Driver::Sysfs {
                    cpu: Some("/sys/constraint_0_power_limit_uw".into()),
                    gpu: None,
                },
                caps: Caps { cpu: 100, gpu: 0 },
                peak: None,
                layout: None,
                attach_mib: None,
                timeout: 1,
            },
            baseline: Device {
                owner: "-".into(),
                cpu: 120_000_000,
                gpu: 0,
                layout: "-".into(),
                attached: 0,
            },
            phase: Phase::Preparing,
            paths: (None, None),
            boot: "00000000-0000-0000-0000-000000000001".into(),
        }
    }

    #[test]
    fn half_enrolled_anchor_without_register_fails_closed() {
        let Some((dir, ep)) = test_dir() else {
            return;
        };
        let path = dir.path();
        let identity = File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path.join("epoch"))
            .unwrap();
        rustix::fs::fsetxattr(&identity, ANCHOR, &ep, rustix::fs::XattrFlags::CREATE).unwrap();
        assert!(Register::read(path).is_err());
        assert!(enroll(path, ep).is_err());
        assert!(pending(path).is_err());
        assert!(available(path, RUN_ONE).is_err());
        assert!(offer(path, RUN_ONE).is_err());
        assert!(confirmed(path, RUN_ONE, false).is_err());
        assert!(released(path, ep, RUN_ONE, false).is_err());
        assert!(!before_payload(path, RUN_ONE));
    }

    #[test]
    fn half_enrolled_register_without_anchor_and_bad_anchor_fail_closed() {
        let Some((dir, ep)) = test_dir() else {
            return;
        };
        let path = dir.path();
        enroll(path, ep).unwrap();
        let identity = File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path.join("epoch"))
            .unwrap();
        // Stripped xattr: (None, Some(register)).
        rustix::fs::fremovexattr(&identity, ANCHOR).unwrap();
        assert!(Register::read(path).is_err());
        assert!(enroll(path, ep).is_err());
        assert!(offer(path, RUN_ONE).is_err());
        assert!(released(path, ep, RUN_ONE, false).is_err());
        // Wrong length xattr.
        rustix::fs::fsetxattr(&identity, ANCHOR, b"short", rustix::fs::XattrFlags::CREATE).unwrap();
        assert!(Register::read(path).is_err());
        // Mismatched epoch value in xattr.
        let mut wrong = ep;
        wrong[0] ^= 0xff;
        rustix::fs::fsetxattr(&identity, ANCHOR, &wrong, rustix::fs::XattrFlags::REPLACE).unwrap();
        assert!(Register::read(path).is_err());
    }

    #[test]
    fn stage_transitions_offered_owned_restored_withdrawn_and_undelivered() {
        let Some((dir, ep)) = test_dir() else {
            return;
        };
        let path = dir.path();
        enroll(path, ep).unwrap();
        // Idle -> Offered.
        offer(path, RUN_ONE).unwrap();
        assert_eq!(pending(path).unwrap(), Some(RUN_ONE));
        assert!(before_payload(path, RUN_ONE));
        assert!(available(path, RUN_ONE).is_err());
        assert!(available(path, RUN_TWO).is_err());
        assert!(admitted(path, RUN_ONE).is_ok());
        assert!(admitted(path, RUN_TWO).is_err());

        // Offered -> Withdrawn (no intent written).
        withdraw(path, RUN_ONE).unwrap();
        assert_eq!(pending(path).unwrap(), None);
        assert!(!before_payload(path, RUN_ONE));
        assert!(confirmed(path, RUN_ONE, false).is_ok());
        assert!(confirmed(path, RUN_ONE, true).is_err());
        assert!(offer(path, RUN_ONE).is_err());
        // Withdrawn is terminal and idempotent for released/withdraw.
        withdraw(path, RUN_ONE).unwrap();
        released(path, ep, RUN_ONE, false).unwrap();

        // Offered -> Owned -> Restored for RUN_TWO.
        offer(path, RUN_TWO).unwrap();
        let intent = saved_for(RUN_TWO, "owner000000000000000000000000001");
        let bytes = postcard::to_stdvec(&intent).unwrap();
        persist(path, super::super::INTENT, &bytes).unwrap();
        activate(path, &intent).unwrap();
        assert!(owns(path, &intent).unwrap());
        assert_eq!(pending(path).unwrap(), Some(RUN_TWO));
        assert!(withdraw(path, RUN_TWO).is_err());
        assert!(released(path, ep, RUN_TWO, false).is_err());
        assert!(confirmed(path, RUN_TWO, true).is_err());
        // Restored under lock while intent still exists.
        restored(path, &intent).unwrap();
        assert!(!owns(path, &intent).unwrap());
        assert_eq!(pending(path).unwrap(), Some(RUN_TWO));
        assert!(confirmed(path, RUN_TWO, true).is_err());
        // Removing intent completes restoration.
        fs::remove_file(path.join(super::super::INTENT)).unwrap();
        spool::sync_dir(path).unwrap();
        assert_eq!(pending(path).unwrap(), None);
        assert!(confirmed(path, RUN_TWO, true).is_ok());
        assert!(confirmed(path, RUN_TWO, false).is_ok());
        released(path, ep, RUN_TWO, false).unwrap();

        // Undelivered grant sealing on a fresh run.
        let run_three = Run {
            job: JobId(93),
            attempt: 0,
        };
        released(path, ep, run_three, false).unwrap();
        assert!(available(path, run_three).is_err());
        assert!(offer(path, run_three).is_err());
        assert!(confirmed(path, run_three, false).is_err());
        released(path, ep, run_three, false).unwrap();
    }

    #[test]
    fn symlink_and_fifo_register_are_rejected() {
        let Some((dir, ep)) = test_dir() else {
            return;
        };
        let path = dir.path();
        enroll(path, ep).unwrap();
        let reg = path.join(REGISTER);
        let backup = path.join("reg-bak");
        fs::rename(&reg, &backup).unwrap();
        std::os::unix::fs::symlink(&backup, &reg).unwrap();
        assert!(Register::read(path).is_err());
        fs::remove_file(&reg).unwrap();
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &reg,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from_raw_mode(0o600),
            0,
        )
        .unwrap();
        assert!(Register::read(path).is_err());
    }
}
