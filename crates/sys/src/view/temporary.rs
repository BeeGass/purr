//! A single job-private tmpfs. The bind mounts share one size limit and
//! disappear with the namespace. No job data is written to the underlying base.

use std::ffi::{CStr, CString};
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use rustix::fs::{Mode, StatVfsMountFlags};
use rustix::io::Errno;
use rustix::mount::{MountFlags, MountPropagationFlags, UnmountFlags};

use crate::spawn::Identity;

/// Temporary filesystems requested by the site. The base is an existing,
/// administrator-controlled directory, used only within the new namespace.
#[derive(Clone, Copy)]
pub struct Temporary<'a> {
    /// Private mount point used while setting up the filesystem.
    pub base: &'a Path,
    /// Give the job a private /dev/shm.
    pub shm: bool,
    /// Give the job a private /var/tmp.
    pub var_tmp: bool,
}

/// Paths prepared before forking. Destinations are never chosen by a job.
pub(super) struct Mounts {
    base: CString,
    dirs: Vec<(CString, &'static CStr)>,
}

impl Temporary<'_> {
    pub(super) fn prepare(&self) -> io::Result<Mounts> {
        let name =
            |path: &Path| CString::new(path.as_os_str().as_bytes()).map_err(io::Error::other);
        let mut dirs = Vec::new();
        for (enabled, leaf, target) in [
            (true, "tmp", c"/tmp"),
            (self.shm, "shm", c"/dev/shm"),
            (self.var_tmp, "var-tmp", c"/var/tmp"),
        ] {
            if enabled {
                dirs.push((name(&self.base.join(leaf))?, target));
            }
        }
        Ok(Mounts {
            base: name(self.base)?,
            dirs,
        })
    }
}

impl Mounts {
    /// Runs after the fork, in a private mount namespace. On any error the
    /// child exits, tearing down every mount made up to that point.
    pub(super) fn install(&self, options: &CStr, owner: Option<&Identity>) -> Result<(), Errno> {
        use rustix::mount::{mount, mount_bind, mount_change, mount_remount, unmount};
        let private = MountPropagationFlags::REC | MountPropagationFlags::PRIVATE;
        mount_change(c"/", private)?;
        let flags = MountFlags::NOSUID | MountFlags::NODEV;
        mount(c"tmpfs", self.base.as_c_str(), c"tmpfs", flags, options)?;
        for (path, target) in &self.dirs {
            let dir = path.as_c_str();
            let mode = Mode::from_raw_mode(0o700);
            rustix::fs::mkdir(dir, mode)?;
            rustix::fs::chmod(dir, mode)?;
            if let Some(owner) = owner {
                let uid = rustix::process::Uid::from_raw(owner.uid);
                let gid = rustix::process::Gid::from_raw(owner.gid);
                rustix::fs::chown(dir, Some(uid), Some(gid))?;
            }
            let original = rustix::fs::statvfs(*target)?;
            mount_bind(dir, *target)?;
            if original.f_flag.contains(StatVfsMountFlags::NOEXEC) {
                mount_remount(*target, MountFlags::BIND | flags | MountFlags::NOEXEC, c"")?;
            }
        }
        // Restore the ordinary view of the base. The bind mounts alone keep
        // the tmpfs alive. There is no host directory of job files to delete.
        unmount(self.base.as_c_str(), UnmountFlags::empty())
    }
}
