//! A root-only tenant view. A helper creates the namespaces and exits.
//! User processes enter them with a private root, IPC and network stack.

use std::ffi::{CStr, CString};
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use rustix::fs::{Mode, OFlags};
use rustix::io::Errno;
use rustix::mount::{
    MountFlags, MountPropagationFlags, mount, mount_bind, mount_change, mount_remount,
};
use rustix::thread::UnshareFlags;

use super::{Step, View, build, exit, fail, prepare, say};
use crate::spawn::Identity;

#[derive(Debug)]
pub(crate) struct Tenant {
    pub network: OwnedFd,
    pub ipc: OwnedFd,
    pub root: CString,
    pub uid: u32,
}

impl View {
    /// The namespace descriptor is held by the supervisor for this attempt.
    #[must_use]
    pub fn network_path(&self) -> Option<PathBuf> {
        let fd = self.tenant.as_ref()?.network.as_raw_fd();
        Some(PathBuf::from(format!(
            "/proc/{}/fd/{fd}",
            std::process::id()
        )))
    }
}

pub(super) struct Paths {
    image: CString,
    target: CString,
    run: CString,
    files: CString,
    tmp: CString,
    work: CString,
    null: CString,
    uid: u32,
}

impl Paths {
    pub(super) fn opened(&self, network: OwnedFd, ipc: OwnedFd) -> Tenant {
        Tenant {
            network,
            ipc,
            root: self.target.clone(),
            uid: self.uid,
        }
    }
}

/// Bind a trusted root read-only, then provide writable tmpfs for work and
/// temporary files. The only host device mounted into the view is /dev/null.
///
/// # Errors
/// Returns the failing [`Step`] and OS error if the identity or paths are invalid,
/// the caller is not root, `bytes` is zero, or namespace and bind-mount setup fails.
pub fn make_tenant(
    image: &Path,
    target: &Path,
    files: &Path,
    uid: u32,
    bytes: u64,
) -> Result<View, (Step, io::Error)> {
    let path = |p: &Path| {
        CString::new(p.as_os_str().as_bytes()).map_err(|e| (Step::Directory, io::Error::other(e)))
    };
    if uid < 65536
        || uid == u32::MAX
        || !rustix::process::geteuid().is_root()
        || !image.is_absolute()
        || image.parent().is_none()
        || !target.is_absolute()
        || !files.is_absolute()
        || bytes == 0
    {
        return Err((
            Step::Directory,
            io::Error::other("invalid isolated root or identity"),
        ));
    }
    let who = Identity {
        uid,
        gid: uid,
        groups: Vec::new(),
    };
    let mut ready = prepare(c"/", target, bytes, Some(&who)).map_err(|e| (Step::Directory, e))?;
    ready.overlay = false;
    ready.tenant = Some(Paths {
        image: path(image)?,
        target: path(target)?,
        files: path(files)?,
        run: path(&target.join("run"))?,
        tmp: path(&target.join("tmp"))?,
        work: path(&target.join("work"))?,
        null: path(&target.join("dev/null"))?,
        uid,
    });
    build(&ready)
}

// After fork. No heap operations, user code or process-global locks.
pub(super) fn child(paths: &Paths, options: &CStr, to: BorrowedFd<'_>) -> ! {
    let flags = UnshareFlags::NEWNS | UnshareFlags::NEWNET | UnshareFlags::NEWIPC;
    // SAFETY: this helper is the single thread of a newly forked process.
    if let Err(e) = unsafe { rustix::thread::unshare_unsafe(flags) } {
        fail(to, Step::Namespaces, e);
    }
    let install = || -> Result<(), Errno> {
        mount_change(
            c"/",
            MountPropagationFlags::REC | MountPropagationFlags::PRIVATE,
        )?;
        let root = paths.target.as_c_str();
        let safe = MountFlags::NOSUID | MountFlags::NODEV;
        let readonly = MountFlags::BIND | MountFlags::RDONLY | safe;
        mount_bind(paths.image.as_c_str(), root)?;
        mount_remount(root, readonly, c"")?;
        mount_bind(paths.files.as_c_str(), paths.run.as_c_str())?;
        mount_remount(paths.run.as_c_str(), readonly, c"")?;
        mount_bind(c"/dev/null", paths.null.as_c_str())?;
        for path in [&paths.tmp, &paths.work] {
            mount(c"tmpfs", path.as_c_str(), c"tmpfs", safe, options)?;
        }
        Ok(())
    };
    if let Err(e) = install() {
        fail(to, Step::Directory, e);
    }
    let open = |p: &CStr| {
        rustix::fs::open(p, OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty())
            .unwrap_or_else(|e| fail(to, Step::Namespaces, e))
    };
    let mounts = open(c"/proc/self/ns/mnt");
    let net = open(c"/proc/self/ns/net");
    let ipc = open(c"/proc/self/ns/ipc");
    say(
        to,
        [&[0], b"/work"],
        &[mounts.as_fd(), net.as_fd(), ipc.as_fd()],
    );
    exit(0)
}
