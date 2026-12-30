//! What Linux and macOS each do in their own way, behind one name.

use std::io;
use std::os::fd::OwnedFd;
use std::path::PathBuf;

use rustix::process::Pid;

/// Fills `bytes` with random bytes from the kernel.
///
/// # Errors
/// Returns an error if `getrandom` fails.
#[cfg(target_os = "linux")]
pub fn random(bytes: &mut [u8]) -> io::Result<()> {
    let mut have = 0;
    while have < bytes.len() {
        let flags = rustix::rand::GetRandomFlags::empty();
        have += rustix::rand::getrandom(&mut bytes[have..], flags)?;
    }
    Ok(())
}

/// Fills `bytes` with random bytes from the kernel.
///
/// # Errors
/// Returns an error if `getentropy` fails.
#[cfg(target_os = "macos")]
pub fn random(bytes: &mut [u8]) -> io::Result<()> {
    // It hands out no more than this at once.
    for part in bytes.chunks_mut(256) {
        // SAFETY: `part` is valid for writing as many bytes as are asked for.
        if unsafe { libc::getentropy(part.as_mut_ptr().cast(), part.len()) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// A file without a name, which holds what is written to it for as long as it is open. It is
/// in memory.
///
/// # Errors
/// Returns an error if `memfd_create` fails.
#[cfg(target_os = "linux")]
pub fn scratch_file(name: &str) -> io::Result<OwnedFd> {
    Ok(rustix::fs::memfd_create(
        name,
        rustix::fs::MemfdFlags::CLOEXEC,
    )?)
}

/// A file without a name, which holds what is written to it for as long as it is open. It is
/// made in `$TMPDIR` and loses its name at once.
///
/// # Errors
/// Returns an error if generating a random name, creating the temporary file,
/// or unlinking it fails.
#[cfg(target_os = "macos")]
pub fn scratch_file(name: &str) -> io::Result<OwnedFd> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut tag = [0; 8];
    random(&mut tag)?;
    let tag = u64::from_ne_bytes(tag);
    let path = std::env::temp_dir().join(format!("purr-{name}-{tag:016x}"));
    let mut options = std::fs::File::options();
    options.read(true).write(true).create_new(true).mode(0o600);
    let file = options.open(&path)?;
    std::fs::remove_file(&path)?;
    Ok(file.into())
}

/// This program, to be started again: the very one that runs, also after another has been
/// installed in its place.
#[cfg(target_os = "linux")]
#[must_use]
pub fn this_program() -> PathBuf {
    "/proc/self/exe".into()
}

/// This program, to be started again.
#[cfg(target_os = "macos")]
#[must_use]
pub fn this_program() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|_| "purr".into())
}

/// A path under which an open descriptor of this process can be read.
#[must_use]
pub fn descriptor_path(fd: u32) -> String {
    let dir = if cfg!(target_os = "macos") {
        "/dev/fd"
    } else {
        "/proc/self/fd"
    };
    format!("{dir}/{fd}")
}

/// A descriptor for a process, which need not be a child, that becomes readable when it has
/// ended. It is only to be polled.
///
/// # Errors
/// Returns an error if `pidfd_open` fails.
#[cfg(target_os = "linux")]
pub fn process_end(pid: Pid) -> io::Result<OwnedFd> {
    let flags = rustix::process::PidfdFlags::empty();
    Ok(rustix::process::pidfd_open(pid, flags)?)
}

/// A descriptor for a process, which need not be a child, that becomes readable when it has
/// ended. It is only to be polled.
///
/// # Errors
/// Returns an error if creating the kqueue or registering exit watching fails.
#[cfg(target_os = "macos")]
pub fn process_end(pid: Pid) -> io::Result<OwnedFd> {
    use rustix::io::Errno;
    use std::os::fd::AsFd;
    let queue = crate::kqueue::new()?;
    match crate::kqueue::watch_exit(queue.as_fd(), pid) {
        Ok(()) => Ok(queue),
        // Darwin `EVFILT_PROC` returns `ESRCH` when an unwaited child has already entered
        // `P_LEXIT` / `SZOMB` before `kevent` attaches; return a pre-signaled pipe descriptor
        // so callers still drain output and reap the child via `waitpid`.
        Err(err) if Errno::from_io_error(&err) == Some(Errno::SRCH) && child_unwaited(pid) => {
            already_ended_fd()
        }
        Err(err) => Err(err),
    }
}

#[cfg(target_os = "macos")]
fn child_unwaited(pid: Pid) -> bool {
    let Ok(raw_pid) = libc::id_t::try_from(pid.as_raw_nonzero().get()) else {
        return false;
    };
    // SAFETY: `siginfo_t` is a plain C pod struct valid when all-zero initialized.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: `info` points to writable `siginfo_t` storage, and `WNOHANG | WNOWAIT` probes
    // whether `raw_pid` is an unwaited child without blocking or reaping it.
    let rc = unsafe {
        libc::waitid(
            libc::P_PID,
            raw_pid,
            &raw mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    rc == 0
}

#[cfg(target_os = "macos")]
fn already_ended_fd() -> io::Result<OwnedFd> {
    use rustix::io::{FdFlags, fcntl_setfd, write};
    let (rx, tx) = rustix::pipe::pipe()?;
    fcntl_setfd(&rx, FdFlags::CLOEXEC)?;
    if write(&tx, &[0])? == 0 {
        return Err(io::Error::from(io::ErrorKind::WriteZero));
    }
    drop(tx);
    Ok(rx)
}

/// Tells systemd how the process is doing, if it asked to be told: `READY=1`, `STOPPING=1`.
#[cfg(target_os = "linux")]
pub fn sd_notify(state: &str) {
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::{SocketAddr, UnixDatagram};
    let Some(path) = std::env::var_os("NOTIFY_SOCKET") else {
        return;
    };
    let send = || {
        let address = match path.as_encoded_bytes().strip_prefix(b"@") {
            Some(name) => SocketAddr::from_abstract_name(name)?,
            None => SocketAddr::from_pathname(&path)?,
        };
        UnixDatagram::unbound()?.send_to_addr(state.as_bytes(), &address)
    };
    // There is no one to tell if this fails.
    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=sd_notify is best-effort; there is no recipient to report failure to
    let _ = send();
}

/// Reclaims cold, clean read-only file-backed ELF pages of `/proc/self/exe` once daemon
/// startup initialization is complete using Linux 5.4+ non-destructive `MADV_PAGEOUT`.
///
/// Unlike `MADV_DONTNEED`, `MADV_PAGEOUT` never discards relocated `GNU_RELRO` (`r--p`) `CoW`
/// pages; clean `.text`/`.rodata` pages are reclaimed and repopulate on demand from the
/// executable file, while dirty `RELRO` pages preserve their runtime ASLR fixups.
#[cfg(target_os = "linux")]
pub fn release_cold_startup_pages() {
    const MADV_PAGEOUT: libc::c_int = 21;

    let Ok(exe) = std::fs::read_link("/proc/self/exe") else {
        return;
    };
    let Some(exe_str) = exe.to_str() else {
        return;
    };
    let Ok(maps) = std::fs::read_to_string("/proc/self/maps") else {
        return;
    };
    for line in maps.lines() {
        let mut fields = line.split_whitespace();
        let (Some(range), Some(perms), Some(_offset), Some(_dev), Some(inode)) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        ) else {
            continue;
        };
        if inode == "0" || !matches!(perms, "r--p" | "r-xp") {
            continue;
        }
        let Some(pathname) = fields.next() else {
            continue;
        };
        if pathname != exe_str || fields.next().is_some() {
            continue;
        }
        let Some((start_hex, end_hex)) = range.split_once('-') else {
            continue;
        };
        let (Ok(start), Ok(end)) = (
            usize::from_str_radix(start_hex, 16),
            usize::from_str_radix(end_hex, 16),
        ) else {
            continue;
        };
        if start >= end || (start & 0xfff) != 0 || (end & 0xfff) != 0 {
            continue;
        }
        // SAFETY: `MADV_PAGEOUT` is a non-destructive Linux kernel paging hint that never alters
        // virtual address validity or modifies bytes of any mapping (including relocated
        // `GNU_RELRO` CoW pages); kernels older than 5.4 simply return `EINVAL`.
        let _ = unsafe { libc::madvise(start as *mut libc::c_void, end - start, MADV_PAGEOUT) };
    }
}

/// No-op on macOS where `/proc/self/maps` does not exist.
#[cfg(target_os = "macos")]
pub fn release_cold_startup_pages() {}

/// macOS has no systemd, so nobody asks to be told.
#[cfg(target_os = "macos")]
pub fn sd_notify(_: &str) {}

#[cfg(test)]
mod tests {
    use std::io::{Read, Seek, Write};
    use std::os::fd::AsRawFd;
    use std::time::Duration;

    use rustix::event::{PollFd, PollFlags, Timespec, poll};

    use super::*;

    #[test]
    fn random_bytes_fill_more_than_one_call_gives() {
        let (mut a, mut b) = ([0; 600], [0; 600]);
        random(&mut a).unwrap();
        random(&mut b).unwrap();
        assert_ne!(a, b);
        let filled = |part: &[u8]| part.iter().any(|&byte| byte != 0);
        assert!(a.chunks(256).all(filled), "a part was left out");
    }

    #[test]
    fn a_scratch_file_keeps_what_is_written_and_has_a_path() {
        let mut file = std::fs::File::from(scratch_file("test").unwrap());
        file.write_all(b"kept").unwrap();
        file.rewind().unwrap();
        let mut text = String::new();
        file.read_to_string(&mut text).unwrap();
        assert_eq!(text, "kept");
        file.rewind().unwrap();
        let path = descriptor_path(file.as_raw_fd() as u32);
        assert_eq!(std::fs::read_to_string(path).unwrap(), "kept");
    }

    #[test]
    fn the_end_of_a_process_is_seen() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let end = process_end(Pid::from_child(&child)).unwrap();
        let over = |wait: Duration| {
            let wait = Timespec::try_from(wait).unwrap();
            let mut fds = [PollFd::new(&end, PollFlags::IN)];
            poll(&mut fds, Some(&wait)).unwrap() == 1
        };
        assert!(!over(Duration::ZERO));
        child.kill().unwrap();
        assert!(over(Duration::from_secs(10)));
        child.wait().unwrap();
    }

    #[test]
    fn the_end_of_an_already_exited_child_is_seen() {
        let mut child = std::process::Command::new("sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(50));
        let end = process_end(Pid::from_child(&child)).unwrap();
        let wait = Timespec::try_from(Duration::ZERO).unwrap();
        let mut fds = [PollFd::new(&end, PollFlags::IN)];
        assert_eq!(poll(&mut fds, Some(&wait)).unwrap(), 1);
        child.wait().unwrap();
    }

    #[test]
    fn release_cold_startup_pages_preserves_rodata_bytes() {
        static RODATA_CANARY: [u8; 32] = *b"purr-rodata-canary-preserved-ok!";
        let dyn_obj: Box<dyn std::fmt::Display> = Box::new("relro-vtable-canary");
        assert_eq!(dyn_obj.to_string(), "relro-vtable-canary");
        assert_eq!(&RODATA_CANARY, b"purr-rodata-canary-preserved-ok!");
        release_cold_startup_pages();
        assert_eq!(&RODATA_CANARY, b"purr-rodata-canary-preserved-ok!");
        assert_eq!(dyn_obj.to_string(), "relro-vtable-canary");
    }
}
