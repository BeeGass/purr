//! Waiting, signals and CPU sets, where the safe wrappers do not reach.

use std::io;
use std::mem::MaybeUninit;

/// A child that has been collected, with what it and its collected descendants used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Exited {
    /// Exit code, zero if it was killed by a signal.
    pub code: u8,
    /// The signal that killed it, or zero.
    pub signal: u8,
    /// Largest resident size of any one of these processes, in KB.
    pub max_rss_kb: u64,
    /// User CPU time in microseconds.
    pub user_us: u64,
    /// System CPU time in microseconds.
    pub sys_us: u64,
}

/// The pid of a child that has exited and is not collected yet, without collecting it, so
/// that what `/proc` knows about it can still be read. `None` while all children run.
///
/// # Errors
/// `ECHILD` if there are no children.
pub fn exited_child() -> io::Result<Option<u32>> {
    let mut info = MaybeUninit::<libc::siginfo_t>::zeroed();
    let options = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
    // SAFETY: `info` is valid for writing.
    let rc = unsafe { libc::waitid(libc::P_ALL, 0, info.as_mut_ptr(), options) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: zeroed memory is a valid `siginfo_t`, and the kernel fills it on success.
    let info = unsafe { info.assume_init() };
    // SAFETY: after `waitid` the pid field is the one that is meaningful; it stays zero if
    // nothing has exited.
    let pid = unsafe { info.si_pid() };
    Ok((pid > 0).then_some(pid as u32))
}

/// Collects a child that has exited. `None` if it is still running.
///
/// # Errors
/// Returns an error if `wait4` fails.
pub fn reap(pid: u32) -> io::Result<Option<Exited>> {
    let mut status: libc::c_int = 0;
    let mut usage = MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: both pointers are valid for writing.
    let got = unsafe {
        libc::wait4(
            pid as libc::pid_t,
            &raw mut status,
            libc::WNOHANG,
            usage.as_mut_ptr(),
        )
    };
    match got {
        -1 => Err(io::Error::last_os_error()),
        0 => Ok(None),
        _ => {
            // SAFETY: zeroed memory is a valid `rusage`, and the kernel filled it.
            let usage = unsafe { usage.assume_init() };
            let micros = |t: libc::timeval| (t.tv_sec as u64) * 1_000_000 + t.tv_usec as u64;
            let exited = libc::WIFEXITED(status);
            Ok(Some(Exited {
                code: if exited {
                    libc::WEXITSTATUS(status) as u8
                } else {
                    0
                },
                signal: if exited {
                    0
                } else {
                    libc::WTERMSIG(status) as u8
                },
                max_rss_kb: usage.ru_maxrss as u64,
                user_us: micros(usage.ru_utime),
                sys_us: micros(usage.ru_stime),
            }))
        }
    }
}

/// Sends any signal to a process, or with a negative pid to a process group.
///
/// # Errors
/// Returns `InvalidInput` if `pid` is `0` or `-1`, or the OS error if `kill` fails.
pub fn kill(pid: i32, signal: i32) -> io::Result<()> {
    // Neither everything this user may signal nor the caller's own group is ever meant.
    if pid == 0 || pid == -1 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    // SAFETY: sending a signal touches no memory of ours.
    match unsafe { libc::kill(pid, signal) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// The CPUs this process may run on, in increasing order.
#[must_use]
pub fn affinity() -> Vec<usize> {
    // Larger than any kernel is built for, so that no machine is cut short.
    let mut mask = vec![0_u64; 1024];
    let bytes = mask.len() * size_of::<u64>();
    // SAFETY: the kernel writes at most `bytes` bytes into the mask.
    let got = unsafe { libc::syscall(libc::SYS_sched_getaffinity, 0, bytes, mask.as_mut_ptr()) };
    if got < 0 {
        return Vec::new();
    }
    (0..mask.len() * 64)
        .filter(|i| mask[i / 64] >> (i % 64) & 1 == 1)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn affinity_matches_what_proc_says() {
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let list = status
            .lines()
            .find_map(|l| l.strip_prefix("Cpus_allowed_list:"))
            .unwrap();
        let mut want = Vec::new();
        for range in list.trim().split(',') {
            let (a, b) = range.split_once('-').unwrap_or((range, range));
            want.extend(a.parse::<usize>().unwrap()..=b.parse().unwrap());
        }
        assert_eq!(affinity(), want);
    }

    #[test]
    fn a_broadcast_is_never_sent() {
        for pid in [0, -1] {
            assert_eq!(
                kill(pid, 0).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
    }
}
