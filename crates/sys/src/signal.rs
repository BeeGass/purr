//! Signals as wake-ups for an event loop.
//!
//! A handler, unlike a blocked signal mask, is reset in a program that is executed, so the
//! jobs a daemon starts receive signals as usual.

use std::io;
use std::os::fd::{BorrowedFd, IntoRawFd};
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};

static ARRIVED: AtomicU64 = AtomicU64::new(0);
static WAKE: AtomicI32 = AtomicI32::new(-1);

extern "C" fn note(signal: libc::c_int) {
    ARRIVED.fetch_or(1 << (signal & 63), Ordering::SeqCst);
    let fd = WAKE.load(Ordering::SeqCst);
    let one = 1_u64;
    // SAFETY: returns the address of this thread's errno, which is always valid.
    let errno = unsafe { libc::__errno_location() };
    // SAFETY: the address is valid for reading.
    let saved = unsafe { *errno };
    // SAFETY: write is async-signal-safe and reads eight valid bytes. It can only fail when a
    // wake-up is pending already.
    unsafe { libc::write(fd, (&raw const one).cast(), size_of::<u64>()) };
    // SAFETY: the interrupted code must find its errno as it left it.
    unsafe { *errno = saved };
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

/// The signals that arrived since the last call, with bit `n` set for signal `n`.
pub fn take() -> u64 {
    ARRIVED.swap(0, Ordering::SeqCst)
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
}
