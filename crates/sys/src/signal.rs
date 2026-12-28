//! Signals as wake-ups for an event loop, and their numbers.
//!
//! A handler, unlike a blocked signal mask, is reset in a program that is executed, so the
//! jobs a daemon starts receive signals as usual.
//!
//! Jobs run on Linux: a number that is sent to a job, or says how one ended, is Linux's. macOS
//! gives some signals other numbers.

use std::io;
use std::os::fd::{BorrowedFd, IntoRawFd};
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};

#[cfg(target_os = "linux")]
use libc::__errno_location as errno_location;
#[cfg(target_os = "macos")]
use libc::__error as errno_location;

static ARRIVED: AtomicU64 = AtomicU64::new(0);
static WAKE: AtomicI32 = AtomicI32::new(-1);

extern "C" fn note(signal: libc::c_int) {
    let mut firewall = crate::AbortOnPanic::armed();
    ARRIVED.fetch_or(1 << (signal & 63), Ordering::SeqCst);
    let fd = WAKE.load(Ordering::SeqCst);
    let one = 1_u64;
    // SAFETY: returns the address of this thread's errno, which is always valid.
    let errno = unsafe { errno_location() };
    // SAFETY: the address is valid for reading.
    let saved = unsafe { *errno };
    // SAFETY: write is async-signal-safe and reads eight valid bytes. It can only fail when a
    // wake-up is pending already.
    unsafe { libc::write(fd, (&raw const one).cast(), size_of::<u64>()) };
    // SAFETY: the interrupted code must find its errno as it left it.
    unsafe { *errno = saved };
    firewall.disarm();
}

/// From now on `signals` do not have their default effect: each one is recorded for [`take`],
/// and eight bytes are written to `wake`, an eventfd or a pipe.
pub fn watch(signals: &[i32], wake: BorrowedFd<'_>) -> io::Result<()> {
    // The handler needs a descriptor that stays valid for as long as the process runs.
    WAKE.store(wake.try_clone_to_owned()?.into_raw_fd(), Ordering::SeqCst);
    for &signal in signals {
        // SAFETY: an all-zero `sigaction` is valid: no flags and an empty mask.
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = note as extern "C" fn(libc::c_int) as usize;
        action.sa_flags = libc::SA_RESTART;
        // SAFETY: `action` is initialised and its handler is async-signal-safe.
        let rc = unsafe { libc::sigaction(signal, &raw const action, std::ptr::null_mut()) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// From now on `signals` have no effect on this process, and programs that it starts
/// inherit that.
///
/// # Errors
/// Returns an error if `sigaction` fails for any signal in `signals`.
pub fn ignore(signals: &[i32]) -> io::Result<()> {
    for &signal in signals {
        // SAFETY: an all-zero `sigaction` is valid: no flags and an empty mask.
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = libc::SIG_IGN;
        // SAFETY: `action` is initialised, and ignoring a signal runs no code of ours.
        let rc = unsafe { libc::sigaction(signal, &raw const action, std::ptr::null_mut()) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// The signals that arrived since the last call, with bit `n` set for signal `n`.
#[must_use]
pub fn take() -> u64 {
    ARRIVED.swap(0, Ordering::SeqCst)
}

/// The signals that this process ignores, with bit `n` set for signal `n`.
///
/// # Errors
/// Returns an error if reading `/proc/self/status` fails.
#[cfg(target_os = "linux")]
pub fn ignored() -> io::Result<u64> {
    let status = std::fs::read_to_string("/proc/self/status")?;
    let mask = status.lines().find_map(|l| l.strip_prefix("SigIgn:"));
    let mask = mask.and_then(|mask| u64::from_str_radix(mask.trim(), 16).ok());
    // The kernel counts from the first signal.
    Ok(mask.unwrap_or(0) << 1)
}

/// The signals that this process ignores, with bit `n` set for signal `n`.
///
/// # Errors
/// Returns an error if querying `sigaction` fails for any inspected signal.
#[cfg(target_os = "macos")]
pub fn ignored() -> io::Result<u64> {
    let mut mask = 0;
    // Nobody can ignore these two, and macOS takes the question for a mistake.
    let asked = (1..32).filter(|s| ![libc::SIGKILL, libc::SIGSTOP].contains(s));
    for signal in asked {
        // SAFETY: an all-zero `sigaction` is valid.
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        // SAFETY: nothing is changed, and what is there is written into `action`.
        let rc = unsafe { libc::sigaction(signal, std::ptr::null(), &raw mut action) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        if action.sa_sigaction == libc::SIG_IGN {
            mask |= 1 << signal;
        }
    }
    Ok(mask)
}

/// The signals here by the number that Linux gives each, from one on; zero where macOS does
/// not have it.
#[cfg(target_os = "macos")]
#[rustfmt::skip]
const HERE: [i32; 31] = [
    libc::SIGHUP, libc::SIGINT, libc::SIGQUIT, libc::SIGILL, libc::SIGTRAP, libc::SIGABRT,
    libc::SIGBUS, libc::SIGFPE, libc::SIGKILL, libc::SIGUSR1, libc::SIGSEGV, libc::SIGUSR2,
    libc::SIGPIPE, libc::SIGALRM, libc::SIGTERM, 0, libc::SIGCHLD, libc::SIGCONT, libc::SIGSTOP,
    libc::SIGTSTP, libc::SIGTTIN, libc::SIGTTOU, libc::SIGURG, libc::SIGXCPU, libc::SIGXFSZ,
    libc::SIGVTALRM, libc::SIGPROF, libc::SIGWINCH, libc::SIGIO, 0, libc::SIGSYS,
];

/// The number that Linux gives a signal of this system. One that Linux does not have keeps its
/// number.
#[must_use]
pub fn to_linux(signal: i32) -> i32 {
    #[cfg(target_os = "macos")]
    if let Some(at) = HERE.iter().position(|&here| here == signal && here > 0) {
        return at as i32 + 1;
    }
    signal
}

/// The signal of this system that Linux knows by this number, if it has it.
#[must_use]
pub fn from_linux(signal: i32) -> Option<i32> {
    #[cfg(target_os = "macos")]
    let signal = *HERE.get(usize::try_from(signal).ok()?.checked_sub(1)?)?;
    (signal > 0).then_some(signal)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::fd::AsFd;

    #[test]
    fn a_watched_signal_is_recorded_and_wakes() {
        let (mut reader, writer) = std::io::pipe().unwrap();
        watch(&[libc::SIGUSR1], writer.as_fd()).unwrap();
        // SAFETY: the signal has a handler now.
        assert_eq!(unsafe { libc::raise(libc::SIGUSR1) }, 0);
        assert_eq!(take(), 1 << libc::SIGUSR1);
        let mut count = [0; 8];
        reader.read_exact(&mut count).unwrap();
        assert_eq!(u64::from_ne_bytes(count), 1);
        assert_eq!(take(), 0);
    }

    #[test]
    fn what_is_ignored_is_told_apart() {
        // The standard library ignores this one before anything else runs.
        let ignored = ignored().unwrap();
        assert_ne!(ignored & 1 << libc::SIGPIPE, 0);
        assert_eq!(ignored & 1 << libc::SIGKILL, 0);
    }

    #[test]
    fn the_numbers_of_a_job_are_those_of_linux() {
        for (here, there) in [
            (libc::SIGHUP, 1),
            (libc::SIGINT, 2),
            (libc::SIGBUS, 7),
            (libc::SIGKILL, 9),
            (libc::SIGUSR1, 10),
            (libc::SIGUSR2, 12),
            (libc::SIGTERM, 15),
            (libc::SIGCHLD, 17),
            (libc::SIGCONT, 18),
            (libc::SIGSTOP, 19),
        ] {
            assert_eq!(to_linux(here), there);
            assert_eq!(from_linux(there), Some(here));
        }
        assert_eq!(from_linux(0), None);
    }
}
