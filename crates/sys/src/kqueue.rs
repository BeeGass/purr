//! The queue of events of macOS, as far as purr needs it: which descriptors can be read or
//! written, and when a process ends. Linux has epoll and `pidfd_open` for these.
//!
//! What is watched of a descriptor is forgotten when the descriptor is closed.

use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd};
use std::time::Duration;

use rustix::event::kqueue::{Event, EventFilter, EventFlags, ProcessEvents, kevent, kqueue};
use rustix::io::{Errno, FdFlags, fcntl_setfd};
use rustix::process::Pid;

/// Most events taken at once. More are delivered by the next call.
const BATCH: usize = 128;

/// What a descriptor can be watched for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    /// Something to read, or the other side has gone.
    Read,
    /// Room to write.
    Write,
}

/// One thing that happened.
// GUARDRAIL-ALLOW(DA-SECRET-DEBUG): owner=API-AUDIT reason=token is a u64 kqueue registration id, not a secret
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Happened {
    /// The number that the descriptor was watched with.
    pub token: u64,
    /// Which side of it.
    pub side: Side,
    /// The other side has gone.
    pub gone: bool,
}

/// A new, empty queue, which programs that are started do not get.
///
/// # Errors
/// Returns an error if creating the kqueue descriptor or setting `CLOEXEC` fails.
pub fn new() -> io::Result<OwnedFd> {
    let queue = kqueue()?;
    fcntl_setfd(&queue, FdFlags::CLOEXEC)?;
    Ok(queue)
}

fn change(
    queue: BorrowedFd<'_>,
    filter: EventFilter,
    flags: EventFlags,
    token: u64,
) -> io::Result<()> {
    let change = Event::new(filter, flags, token as usize as *mut _);
    let nothing: &mut [MaybeUninit<Event>] = &mut [];
    // SAFETY: the descriptor in the change is open, and the kernel forgets what it watches of
    // one that is closed, so none is referred to that is gone.
    unsafe { kevent(queue, &[change], nothing, None) }?;
    Ok(())
}

fn filter(fd: BorrowedFd<'_>, side: Side) -> EventFilter {
    match side {
        Side::Read => EventFilter::Read(fd.as_raw_fd()),
        Side::Write => EventFilter::Write(fd.as_raw_fd()),
    }
}

/// Watches one side of a descriptor, with `token` to know it by. Watching it again changes the
/// token.
///
/// # Errors
/// Returns an error if `kevent` rejects the registration.
pub fn watch(queue: BorrowedFd<'_>, fd: BorrowedFd<'_>, side: Side, token: u64) -> io::Result<()> {
    change(queue, filter(fd, side), EventFlags::ADD, token)
}

/// Stops watching one side of a descriptor. False if it was not watched.
///
/// # Errors
/// Returns an error if `kevent` fails with any error other than `ENOENT`.
pub fn unwatch(queue: BorrowedFd<'_>, fd: BorrowedFd<'_>, side: Side) -> io::Result<bool> {
    match change(queue, filter(fd, side), EventFlags::DELETE, 0) {
        Ok(()) => Ok(true),
        Err(e) if e.raw_os_error() == Some(Errno::NOENT.raw_os_error()) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Watches for the end of a process. The queue is then readable from that moment on, and is
/// only to be polled.
pub fn watch_exit(queue: BorrowedFd<'_>, pid: Pid) -> io::Result<()> {
    let filter = EventFilter::Proc {
        pid,
        flags: ProcessEvents::EXIT,
    };
    change(queue, filter, EventFlags::ADD, 0)
}

/// Waits until something happens to a descriptor or the time is up, and tells of each. Ends
/// without a word if a signal arrives.
///
/// # Errors
/// Returns an error if `kevent` fails with any error other than `EINTR`.
pub fn wait(
    queue: BorrowedFd<'_>,
    timeout: Option<Duration>,
    mut tell: impl FnMut(Happened),
) -> io::Result<()> {
    let mut space = [const { MaybeUninit::uninit() }; BATCH];
    // SAFETY: nothing is changed, so no descriptor is referred to.
    let events = match unsafe { kevent(queue, &[], &mut space, timeout) } {
        Ok((events, _)) => events,
        Err(Errno::INTR) => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    for event in events {
        let side = match event.filter() {
            EventFilter::Write(_) => Side::Write,
            _ => Side::Read, // exhaustive-ok: rustix::event::kqueue::EventFilter is an external enum with OS-specific filters
        };
        tell(Happened {
            token: event.udata() as usize as u64,
            side,
            gone: event.flags().contains(EventFlags::EOF),
        });
    }
    Ok(())
}
