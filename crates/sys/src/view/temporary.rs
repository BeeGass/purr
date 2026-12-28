//! A single job-private tmpfs. The bind mounts share one size limit and
//! disappear with the namespace. No job data is written to the underlying base.

use rustix::fs::{
    AtFlags, Dir, FileType, Mode, OFlags, SeekFrom, StatVfsMountFlags, fstat, open, openat, seek,
    statat, unlinkat,
};
use rustix::io::Errno;
use rustix::mount::{MountFlags, MountPropagationFlags, UnmountFlags};
use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::spawn::Identity;

const WIPE_CHUNK: usize = 64 * 1024;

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

    /// Opt-in, best-effort overwrite, truncate, and unlink of all entries inside
    /// `self.base` before unmounting a job-private tmpfs scratch directory.
    ///
    /// Returns the number of allocated data bytes overwritten with zeroes.
    ///
    /// **Security boundary:** this helper does **not** guarantee physical RAM
    /// erasure. It cannot protect against cold-boot attacks, DMA, rowhammer,
    /// swap or zswap copies, copy-on-write snapshots, kernel page-cache or slab
    /// copies, or CPU/hardware caches. Default teardown remains a fast unmount
    /// without calling this helper.
    ///
    /// # Errors
    /// Returns an error if `self.base` cannot be opened safely or if wiping or
    /// unlinking any entry fails.
    pub fn wipe_scratch(&self) -> io::Result<u64> {
        Self::wipe_dir(self.base)
    }

    /// Opt-in, best-effort overwrite, truncate, and unlink of all entries
    /// directly inside `dir` (leaving `dir` itself empty for unmount).
    ///
    /// Symlinks, FIFOs, sockets, and device nodes are unlinked without being
    /// followed or opened. Sparse holes are skipped with `SEEK_DATA`/`SEEK_HOLE`
    /// where supported so wiping a sparse tmpfs file does not allocate new RAM.
    ///
    /// Returns the number of allocated data bytes overwritten with zeroes.
    ///
    /// **Security boundary:** this helper does **not** guarantee physical RAM
    /// erasure against cold-boot attacks, DMA, rowhammer, swap/zswap, COW
    /// snapshots, kernel slab/page copies, or hardware caches.
    ///
    /// # Errors
    /// Returns an error if `dir` cannot be opened safely (including symlinks) or
    /// if inspecting, overwriting, truncating, or unlinking an entry fails.
    pub fn wipe_dir(dir: &Path) -> io::Result<u64> {
        let fd = open(
            dir,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        wipe_dir_fd(fd)
    }
}

fn wipe_dir_fd(fd: OwnedFd) -> io::Result<u64> {
    let dir = File::from(fd);
    let mut names = Vec::new();
    for entry in Dir::read_from(&dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if name.to_bytes() != b"." && name.to_bytes() != b".." {
            names.push(name.to_owned());
        }
    }
    let mut wiped = 0_u64;
    for name in names {
        let stat = statat(&dir, &name, AtFlags::SYMLINK_NOFOLLOW)?;
        match FileType::from_raw_mode(stat.st_mode) {
            FileType::Directory => {
                let child = openat(
                    &dir,
                    &name,
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                )?;
                wiped = wiped.saturating_add(wipe_dir_fd(child)?);
                unlinkat(&dir, &name, AtFlags::REMOVEDIR)?;
            }
            FileType::RegularFile => {
                match openat(
                    &dir,
                    &name,
                    OFlags::RDWR | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                    Mode::empty(),
                ) {
                    Ok(child) => {
                        let opened = fstat(&child)?;
                        if FileType::from_raw_mode(opened.st_mode).is_file() {
                            wiped =
                                wiped.saturating_add(wipe_file(File::from(child), opened.st_size)?);
                        }
                    }
                    Err(Errno::ACCESS) => {
                        // Best-effort: read-only file cannot be opened RDWR without chmod.
                    }
                    Err(e) => return Err(e.into()),
                }
                unlinkat(&dir, &name, AtFlags::empty())?;
            }
            // exhaustive-ok: external rustix::fs::FileType unlinks links, FIFOs, sockets, and devices without opening
            _ => unlinkat(&dir, &name, AtFlags::empty())?,
        }
    }
    Ok(wiped)
}

fn wipe_file(mut file: File, raw_size: i64) -> io::Result<u64> {
    let size = u64::try_from(raw_size).unwrap_or(0);
    if size == 0 {
        return Ok(0);
    }
    let zeros = vec![0_u8; WIPE_CHUNK];
    let mut wiped = 0_u64;
    let mut offset = 0_u64;
    let mut use_seek_data = true;
    while offset < size {
        let data_start = if use_seek_data {
            match seek(&file, SeekFrom::Data(offset)) {
                Ok(pos) => pos,
                Err(Errno::NXIO) => break,
                Err(Errno::INVAL | Errno::OPNOTSUPP) => {
                    use_seek_data = false;
                    offset
                }
                Err(e) => return Err(e.into()),
            }
        } else {
            offset
        };
        if data_start >= size {
            break;
        }
        let data_end = if use_seek_data {
            match seek(&file, SeekFrom::Hole(data_start)) {
                Ok(pos) => pos.min(size),
                Err(Errno::INVAL | Errno::OPNOTSUPP) => {
                    use_seek_data = false;
                    size
                }
                Err(e) => return Err(e.into()),
            }
        } else {
            size
        };
        seek(&file, SeekFrom::Start(data_start))?;
        let mut cursor = data_start;
        while cursor < data_end {
            let chunk = (data_end - cursor).min(zeros.len() as u64) as usize;
            let mut written = 0_usize;
            while written < chunk {
                let n = file.write(&zeros[written..chunk])?;
                if n == 0 {
                    return Err(io::Error::from(io::ErrorKind::WriteZero));
                }
                written += n;
            }
            cursor = cursor.saturating_add(chunk as u64);
            wiped = wiped.saturating_add(chunk as u64);
        }
        offset = data_end;
    }
    std::hint::black_box(&zeros);
    std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
    file.set_len(0)?;
    Ok(wiped)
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn wipe_dir_handles_nested_files_sparse_files_symlinks_and_readonly() {
        let root = tempfile::tempdir().unwrap();
        let scratch = root.path().join("scratch");
        let outside = root.path().join("outside");
        std::fs::create_dir_all(scratch.join("sub")).unwrap();
        std::fs::write(&outside, b"untouched").unwrap();
        std::fs::write(scratch.join("sub/data"), b"secret-payload").unwrap();
        std::fs::write(scratch.join("empty"), b"").unwrap();
        let sparse = File::create(scratch.join("sparse")).unwrap();
        sparse.set_len(64 << 20).unwrap();
        drop(sparse);
        let ro = scratch.join("readonly");
        std::fs::write(&ro, b"ro").unwrap();
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o400)).unwrap();
        std::os::unix::fs::symlink(&outside, scratch.join("link")).unwrap();
        rustix::fs::mknodat(
            rustix::fs::CWD,
            scratch.join("pipe"),
            FileType::Fifo,
            Mode::from_raw_mode(0o600),
            0,
        )
        .unwrap();

        let tmp = Temporary {
            base: &scratch,
            shm: true,
            var_tmp: false,
        };
        let wiped = tmp.wipe_scratch().unwrap();
        assert!((14..(1 << 20)).contains(&wiped), "wiped {wiped}");
        assert_eq!(std::fs::read_dir(&scratch).unwrap().count(), 0);
        assert_eq!(std::fs::read(&outside).unwrap(), b"untouched");
        let link = root.path().join("scratch-link");
        std::os::unix::fs::symlink(&scratch, &link).unwrap();
        assert!(Temporary::wipe_dir(&link).is_err());
    }
}
