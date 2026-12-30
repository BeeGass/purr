//! Best-effort `FS_NOCOW_FL` configuration for write-ahead logs and append-heavy store files.
//!
//! On Linux copy-on-write filesystems such as `btrfs`, setting `FS_NOCOW_FL` on a directory or
//! on a brand-new `0`-byte file avoids per-commit extent fragmentation and `CoW` metadata
//! amplification. Filesystems and descriptors that do not support the flag return `Ok(false)`
//! so store creation continues unaffected.

use std::fs::File;
use std::io;
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
#[cfg(target_os = "linux")]
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// Linux inode attribute flag disabling copy-on-write (`FS_NOCOW_FL`).
#[cfg(target_os = "linux")]
const FS_NOCOW_FL: libc::c_uint = 0x0080_0000;

/// Linux `_IOC_READ` direction bits (`arch/powerpc` uses `2 << 29`, generic uses `2 << 30`).
#[cfg(all(
    target_os = "linux",
    any(target_arch = "powerpc", target_arch = "powerpc64")
))]
const IOC_READ_BITS: libc::c_ulong = 2 << 29;

/// Linux `_IOC_READ` direction bits (`<asm-generic/ioctl.h>`).
#[cfg(all(
    target_os = "linux",
    not(any(target_arch = "powerpc", target_arch = "powerpc64"))
))]
const IOC_READ_BITS: libc::c_ulong = 2 << 30;

/// Linux `_IOC_WRITE` direction bits (`arch/powerpc` uses `4 << 29`, generic uses `1 << 30`).
#[cfg(all(
    target_os = "linux",
    any(target_arch = "powerpc", target_arch = "powerpc64")
))]
const IOC_WRITE_BITS: libc::c_ulong = 4 << 29;

/// Linux `_IOC_WRITE` direction bits (`<asm-generic/ioctl.h>`).
#[cfg(all(
    target_os = "linux",
    not(any(target_arch = "powerpc", target_arch = "powerpc64"))
))]
const IOC_WRITE_BITS: libc::c_ulong = 1 << 30;

/// Linux `_IOR('f', 1, long)` (`FS_IOC_GETFLAGS`), computed from `sizeof(c_long)`.
#[cfg(target_os = "linux")]
const FS_IOC_GETFLAGS: libc::c_ulong =
    IOC_READ_BITS | ((size_of::<libc::c_long>() as libc::c_ulong) << 16) | (0x66 << 8) | 1;

/// Linux `_IOW('f', 2, long)` (`FS_IOC_SETFLAGS`), computed from `sizeof(c_long)`.
#[cfg(target_os = "linux")]
const FS_IOC_SETFLAGS: libc::c_ulong =
    IOC_WRITE_BITS | ((size_of::<libc::c_long>() as libc::c_ulong) << 16) | (0x66 << 8) | 2;

#[cfg(all(
    target_os = "linux",
    target_pointer_width = "64",
    not(any(target_arch = "powerpc", target_arch = "powerpc64"))
))]
const _: () = {
    assert!(FS_IOC_GETFLAGS == 0x8008_6601);
    assert!(FS_IOC_SETFLAGS == 0x4008_6602);
};

#[cfg(all(
    target_os = "linux",
    target_pointer_width = "64",
    any(target_arch = "powerpc", target_arch = "powerpc64")
))]
const _: () = {
    assert!(FS_IOC_GETFLAGS == 0x4008_6601);
    assert!(FS_IOC_SETFLAGS == 0x8008_6602);
};

#[cfg(all(
    target_os = "linux",
    target_pointer_width = "32",
    not(any(target_arch = "powerpc", target_arch = "powerpc64"))
))]
const _: () = {
    assert!(FS_IOC_GETFLAGS == 0x8004_6601);
    assert!(FS_IOC_SETFLAGS == 0x4004_6602);
};

/// Returns `true` for errors indicating that the filesystem, mount, or descriptor does not
/// support modifying inode flags.
#[cfg(target_os = "linux")]
fn is_unsupported_flags_error(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(
            libc::ENOTTY
                | libc::EOPNOTSUPP
                | libc::ENOSYS
                | libc::EINVAL
                | libc::EACCES
                | libc::EPERM
                | libc::EROFS
                | libc::EBADF
        )
    )
}

#[cfg(target_os = "linux")]
fn get_flags(file: &File) -> io::Result<libc::c_uint> {
    let fd = file.as_raw_fd();
    let mut flags: libc::c_uint = 0;
    #[cfg(target_env = "musl")]
    let req = FS_IOC_GETFLAGS as libc::c_int;
    #[cfg(not(target_env = "musl"))]
    let req = FS_IOC_GETFLAGS;
    // SAFETY: `fd` stays valid for the duration of the `&File` borrow, and `flags` is an
    // initialized `c_uint` matching the `unsigned int *` argument read/written by Linux
    // `FS_IOC_GETFLAGS` (`ioctl_iflags(2)`), even though the ioctl number encodes `long`.
    let rc = unsafe { libc::ioctl(fd, req, &raw mut flags) };
    if rc == 0 {
        Ok(flags)
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "linux")]
fn set_flags(file: &File, flags: libc::c_uint) -> io::Result<()> {
    let fd = file.as_raw_fd();
    let value: libc::c_uint = flags;
    #[cfg(target_env = "musl")]
    let req = FS_IOC_SETFLAGS as libc::c_int;
    #[cfg(not(target_env = "musl"))]
    let req = FS_IOC_SETFLAGS;
    // SAFETY: `fd` stays valid for the duration of the `&File` borrow, and `value` is an
    // initialized `c_uint` matching the `unsigned int *` argument read by Linux
    // `FS_IOC_SETFLAGS` (`ioctl_iflags(2)`), even though the ioctl number encodes `long`.
    let rc = unsafe { libc::ioctl(fd, req, &raw const value) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Reports whether `FS_NOCOW_FL` is currently set on `file`.
///
/// Returns `Ok(false)` on non-Linux targets and when the filesystem or descriptor reports
/// `ENOTTY`, `EOPNOTSUPP`, `ENOSYS`, `EINVAL`, `EACCES`, `EPERM`, `EROFS`, or `EBADF`.
///
/// # Errors
/// Returns an `io::Error` if `FS_IOC_GETFLAGS` fails with an unexpected OS error.
#[cfg(target_os = "linux")]
pub fn has_nocow(file: &File) -> io::Result<bool> {
    match get_flags(file) {
        Ok(flags) => Ok((flags & FS_NOCOW_FL) != 0),
        Err(err) if is_unsupported_flags_error(&err) => Ok(false),
        Err(err) => Err(err),
    }
}

/// Reports whether `FS_NOCOW_FL` is currently set on `file`.
///
/// Always returns `Ok(false)` on non-Linux targets.
///
/// # Errors
/// Never returns an error on non-Linux targets.
#[cfg(not(target_os = "linux"))]
pub fn has_nocow(_file: &File) -> io::Result<bool> {
    Ok(false)
}

/// Enables `FS_NOCOW_FL` on an open file or directory descriptor when supported.
///
/// On `btrfs`, this should be called on a newly created `0`-byte file (before any writes) or
/// on its parent directory so new files inherit the flag. Returns `Ok(true)` if `FS_NOCOW_FL`
/// was already active or was successfully set and read back via [`has_nocow`]. Returns
/// `Ok(false)` when the filesystem or descriptor does not support the flag (`ENOTTY`,
/// `EOPNOTSUPP`, `ENOSYS`, `EINVAL`, `EACCES`, `EPERM`, `EROFS`, or `EBADF`).
///
/// # Errors
/// Returns an `io::Error` if `FS_IOC_GETFLAGS` or `FS_IOC_SETFLAGS` fails with an unexpected
/// OS error.
#[cfg(target_os = "linux")]
pub fn set_nocow_file(file: &File) -> io::Result<bool> {
    let flags = match get_flags(file) {
        Ok(flags) => flags,
        Err(err) if is_unsupported_flags_error(&err) => return Ok(false),
        Err(err) => return Err(err),
    };
    if (flags & FS_NOCOW_FL) != 0 {
        return Ok(true);
    }
    match set_flags(file, flags | FS_NOCOW_FL) {
        Ok(()) => has_nocow(file),
        Err(err) if is_unsupported_flags_error(&err) => Ok(false),
        Err(err) => Err(err),
    }
}

/// Enables `FS_NOCOW_FL` on an open file or directory descriptor when supported.
///
/// Always returns `Ok(false)` on non-Linux targets.
///
/// # Errors
/// Never returns an error on non-Linux targets.
#[cfg(not(target_os = "linux"))]
pub fn set_nocow_file(_file: &File) -> io::Result<bool> {
    Ok(false)
}

/// Enables `FS_NOCOW_FL` on `dir` so subsequently created files can inherit it.
///
/// Opens `dir` with `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`. Returns `Ok(false)` when opening
/// or setting flags reports an unsupported/permission error (`ENOTTY`, `EOPNOTSUPP`, `ENOSYS`,
/// `EINVAL`, `EACCES`, `EPERM`, `EROFS`, or `EBADF`).
///
/// # Errors
/// Returns an `io::Error` if opening `dir` or updating its flags fails with an unexpected OS
/// error (for example `ENOENT`, `ENOTDIR`, or `ELOOP`).
#[cfg(target_os = "linux")]
pub fn set_nocow_dir(dir: &Path) -> io::Result<bool> {
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir)
    {
        Ok(file) => file,
        Err(err) if is_unsupported_flags_error(&err) => return Ok(false),
        Err(err) => return Err(err),
    };
    set_nocow_file(&file)
}

/// Enables `FS_NOCOW_FL` on `dir` so subsequently created files can inherit it.
///
/// Always returns `Ok(false)` on non-Linux targets.
///
/// # Errors
/// Never returns an error on non-Linux targets.
#[cfg(not(target_os = "linux"))]
pub fn set_nocow_dir(_dir: &Path) -> io::Result<bool> {
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn verify_dir_and_file(dir: &Path) -> io::Result<()> {
        let dir_enabled = set_nocow_dir(dir)?;
        let file = File::create(dir.join("wal.log"))?;
        let file_enabled = set_nocow_file(&file)?;
        assert_eq!(has_nocow(&file)?, file_enabled);
        assert_eq!(set_nocow_file(&file)?, file_enabled);
        if dir_enabled {
            assert!(file_enabled);
        }
        Ok(())
    }

    #[test]
    fn nocow_file_and_dir_in_tempdir() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        verify_dir_and_file(dir.path())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn nocow_file_and_dir_in_workspace_dir() -> io::Result<()> {
        let dir = tempfile::tempdir_in(".")?;
        verify_dir_and_file(dir.path())?;
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub)?;
        let sub_enabled = set_nocow_dir(&sub)?;
        let inherited = File::create(sub.join("segment.log"))?;
        assert_eq!(has_nocow(&inherited)?, sub_enabled);
        let nested = sub.join("nested");
        std::fs::create_dir(&nested)?;
        let nested_child = File::create(nested.join("wal.log"))?;
        assert_eq!(has_nocow(&nested_child)?, sub_enabled);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn nocow_returns_false_for_dev_null() -> io::Result<()> {
        let devnull = File::open("/dev/null")?;
        assert!(!set_nocow_file(&devnull)?);
        assert!(!has_nocow(&devnull)?);
        Ok(())
    }
}
