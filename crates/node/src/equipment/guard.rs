//! Proof of authority shared by the two privileged site-program adapters.
//! Their argv describes a requested change. Only the node's locked, durable
//! intent and the corresponding launch confer permission to make it.

use std::fs::{self, File};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use purr_core::equipment::{Caps, Driver, select};

use super::{Order, Phase, Saved, boot, saved, spool};

pub(super) fn trusted(path: &Path) -> io::Result<()> {
    purr_plugin::trust::check(path, &[], &[]).map_err(io::Error::other)
}

pub(super) fn spool_directory() -> io::Result<PathBuf> {
    let lock = fs::read_link("/proc/self/fd/0")?;
    let bad = || io::Error::other("expected the inherited node hardware lock");
    let parent = lock.parent().ok_or_else(bad)?;
    if lock != parent.join("hardware-lock") || lock.canonicalize()? != lock {
        return Err(bad());
    }
    trusted(&lock)?;
    let inherited = File::from(rustix::io::dup(rustix::stdio::stdin())?);
    if !owns_lock(&lock, &inherited)? {
        return Err(bad());
    }
    Ok(parent.to_owned())
}

fn owns_lock(lock: &Path, inherited: &File) -> io::Result<bool> {
    let file = File::open(lock)?;
    let held = inherited.metadata()?;
    let meta = file.metadata()?;
    // A separate open must conflict and the inherited description must
    // already own the lock. Matching the inode alone is insufficient.
    Ok((meta.dev(), meta.ino()) == (held.dev(), held.ino())
        && matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock))
        && inherited.try_lock().is_ok())
}

pub(super) fn transaction(
    dir: &Path,
    acquiring: bool,
    check_launch: impl FnOnce(&Order) -> io::Result<()>,
) -> io::Result<Saved> {
    let saved = saved(dir)?.ok_or_else(|| io::Error::other("no active hardware generation"))?;
    let baseline = &saved.baseline;
    if !super::clearance::owns(dir, &saved)?
        || saved.boot != boot()?
        || baseline.cpu != 0
        || baseline.gpu != 0
        || baseline.attached != 0
        || baseline.layout != "-"
        || !matches!(saved.profile.driver, Driver::Program(_))
        || saved.profile.caps != Caps::default()
        || saved.profile.peak.is_some()
        || saved.owner.len() != 32
        || !saved.owner.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(io::Error::other("incompatible hardware transaction"));
    }
    if acquiring {
        let order: Order = spool::load(&dir.join(spool::run_name(saved.run)).join(spool::LAUNCH))
            .ok_or_else(|| io::Error::other("no matching managed launch"))?;
        let info = &order.launch.info;
        if saved.phase != Phase::Preparing
            || info.run != saved.run
            || info.alloc.guest
            || select(
                &order.params.hardware,
                &info.partition,
                info.spec.res.hardware_profile(),
            ) != Ok(Some(&saved.profile))
        {
            return Err(io::Error::other(
                "launch and hardware generation do not match",
            ));
        }
        check_launch(&order)?;
    } else if let Phase::Live(group) = &saved.phase {
        let path = group
            .as_ref()
            .ok_or_else(|| io::Error::other("cannot confirm an empty allocation"))?;
        if path.try_exists()?
            && !fs::read_to_string(path.join("cgroup.events"))?
                .lines()
                .any(|line| line == "populated 0")
        {
            return Err(io::Error::other("hardware allocation still populated"));
        }
    }
    Ok(saved)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_lock_holders_open_description_is_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hardware-lock");
        let current = File::create(&path).unwrap();
        assert!(!owns_lock(&path, &current).unwrap());
        current.try_lock().unwrap();
        let independent = File::open(&path).unwrap();
        assert!(!owns_lock(&path, &independent).unwrap());
        let inherited = current.try_clone().unwrap();
        assert!(owns_lock(&path, &inherited).unwrap());
        drop(current);
        assert!(owns_lock(&path, &inherited).unwrap());
        drop(inherited);
        assert!(!owns_lock(&path, &independent).unwrap());
    }
}
