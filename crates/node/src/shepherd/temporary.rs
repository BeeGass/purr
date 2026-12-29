//! Verify administrator-selected storage paths before requesting a private namespace.

use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Component, Path, PathBuf};

use purr_core::cluster::PrivateTmp;

/// Only a trusted owner may choose what the daemon mounts over. Build a missing
/// base one component at a time, never following a link or accepting a path
/// that a different user can replace.
fn configured_base(path: &Path, create: bool) -> io::Result<()> {
    let bad = || {
        io::Error::other(format!(
            "unsafe private temporary BasePath {}",
            path.display()
        ))
    };
    let uid = rustix::process::geteuid().as_raw();
    if !path.is_absolute() || path.parent().is_none() {
        return Err(bad());
    }
    let mut current = PathBuf::from("/");
    for part in path.components().skip(1) {
        let Component::Normal(part) = part else {
            return Err(bad());
        };
        current.push(part);
        if create {
            let made = std::fs::DirBuilder::new().mode(0o755).create(&current);
            if let Err(e) = made
                && e.kind() != io::ErrorKind::AlreadyExists
            {
                return Err(e);
            }
        }
        let metadata = std::fs::symlink_metadata(&current)?;
        if !metadata.is_dir()
            || (metadata.uid() != uid && metadata.uid() != 0)
            || metadata.mode() & 0o022 != 0
        {
            return Err(bad());
        }
    }
    Ok(())
}

/// The script, step sockets and overlay scratch space must remain visible after
/// the private mounts are installed. A base of our own is already inside the
/// protected run directory and goes away with its other spool files.
pub(super) fn base(policy: &PrivateTmp, spool: &Path, run_dir: &Path) -> io::Result<PathBuf> {
    let spool = std::fs::canonicalize(spool)?;
    let run_dir = std::fs::canonicalize(run_dir)?;
    let base = policy
        .base
        .as_ref()
        .map_or_else(|| spool.join("view"), PathBuf::from);
    for (target, enabled) in [
        ("/tmp", true),
        ("/dev/shm", policy.shm),
        ("/var/tmp", policy.var_tmp),
    ] {
        if !enabled {
            continue;
        }
        let target = Path::new(target);
        if target != std::fs::canonicalize(target)?
            || base.starts_with(target)
            || target.starts_with(&base)
            || spool.starts_with(target)
            || run_dir.starts_with(target)
        {
            return Err(io::Error::other(format!(
                "private mount {} overlaps a required path or is a symlink",
                target.display()
            )));
        }
    }
    if policy.base.is_some() {
        configured_base(&base, policy.auto_base)?;
    }
    Ok(base)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_configured_base_cannot_follow_a_link_or_use_a_public_directory() {
        for path in ["relative", "/", "/tmp", "/var/../tmp", "/proc/self"] {
            assert!(configured_base(Path::new(path), false).is_err(), "{path}");
        }
    }
}
