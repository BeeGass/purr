//! [`Poller`] on a kqueue and [`Waker`] on a pipe, behaving as those of Linux do.

use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::Arc;
use std::time::Duration;

use purr_sys::kqueue::{self, Side};
use rustix::io::{Errno, ioctl_fionbio};

use super::Ready;

/// A set of watched descriptors.
#[derive(Debug)]
pub struct Poller {
    queue: OwnedFd,
}

impl Poller {
    /// An empty set.
    ///
    /// # Errors
    /// Returns an I/O error if creating the kqueue descriptor fails.
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            queue: kqueue::new()?,
        })
    }

    /// Watches a descriptor for reading, and for writing if `write` is set. The descriptor
    /// must be removed, or closed for good, before its token is used again.
    ///
    /// # Errors
    /// Returns an I/O error if registering `fd` with kqueue fails.
    pub fn add(&self, fd: impl AsFd, token: u64, write: bool) -> io::Result<()> {
        self.change(fd, token, (false, false), (true, write))
    }

    /// Changes whether a descriptor is watched for writing.
    ///
    /// # Errors
    /// Returns an I/O error if updating `fd` in kqueue fails.
    pub fn set_write(&self, fd: impl AsFd, token: u64, write: bool) -> io::Result<()> {
        self.change(fd, token, (true, !write), (true, write))
    }

    /// Changes what a descriptor is watched for, given as (read, write) before and after. One
    /// that is watched for nothing is not reported at all, not even when it is closed.
    ///
    /// # Errors
    /// Returns an I/O error if registering or removing `fd` filters fails.
    pub fn change(
        &self,
        fd: impl AsFd,
        token: u64,
        was: (bool, bool),
        now: (bool, bool),
    ) -> io::Result<()> {
        let (queue, fd) = (self.queue.as_fd(), fd.as_fd());
        for (side, was, now) in [(Side::Read, was.0, now.0), (Side::Write, was.1, now.1)] {
            if now {
                kqueue::watch(queue, fd, side, token)?;
            } else if was {
                kqueue::unwatch(queue, fd, side)?;
            }
        }
        Ok(())
    }

    /// Stops watching a descriptor.
    ///
    /// # Errors
    /// Returns `ENOENT` if `fd` was not watched, or any underlying kqueue error.
    pub fn remove(&self, fd: impl AsFd) -> io::Result<()> {
        let (queue, fd) = (self.queue.as_fd(), fd.as_fd());
        let read = kqueue::unwatch(queue, fd, Side::Read)?;
        let write = kqueue::unwatch(queue, fd, Side::Write)?;
        if read || write {
            Ok(())
        } else {
            Err(Errno::NOENT.into())
        }
    }

    /// Waits until something happens or the time is up, whichever comes first.
    ///
    /// # Errors
    /// Returns an I/O error if waiting on the kqueue fails.
    pub fn wait(&self, timeout: Option<Duration>, out: &mut Vec<Ready>) -> io::Result<()> {
        out.clear();
        kqueue::wait(self.queue.as_fd(), timeout, |happened| {
            let writable = happened.side == Side::Write;
            // As epoll tells it: whoever's other side has gone is readable, whatever was asked,
            // and each descriptor is told of once.
            let readable = !writable || happened.gone;
            let token = happened.token;
            match out.iter_mut().find(|ready| ready.token == token) {
                Some(ready) => {
                    ready.readable |= readable;
                    ready.writable |= writable;
                }
                None => out.push(Ready {
                    token,
                    readable,
                    writable,
                }),
            }
        })
    }
}

/// Wakes a poller from another thread. The two ends of a pipe: the poller watches the first.
#[derive(Clone, Debug)]
pub struct Waker(Arc<(OwnedFd, OwnedFd)>);

impl Waker {
    /// A waker to be watched with [`Poller::add`].
    ///
    /// # Errors
    /// Returns an I/O error if creating or configuring the wake pipe fails.
    pub fn new() -> io::Result<Self> {
        let (reader, writer) = io::pipe()?;
        let (reader, writer) = (OwnedFd::from(reader), OwnedFd::from(writer));
        ioctl_fionbio(&reader, true)?;
        ioctl_fionbio(&writer, true)?;
        Ok(Self(Arc::new((reader, writer))))
    }

    /// Makes the poller return.
    pub fn wake(&self) {
        // The only possible error means that a wake-up is pending already.
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=pipe EAGAIN means a wake-up byte is already queued
        let _ = rustix::io::write(&self.0.1, &[1]);
    }

    /// Forgets past wake-ups. Call it before looking at what caused them.
    pub fn clear(&self) {
        let mut read = [0; 64];
        while matches!(rustix::io::read(&self.0.0, &mut read), Ok(1..)) {}
    }

    /// The descriptor that a wake-up is written to, for who can do no more than write, such as
    /// a signal handler.
    #[must_use]
    pub fn writer(&self) -> BorrowedFd<'_> {
        self.0.1.as_fd()
    }
}

impl AsFd for Waker {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.0.as_fd()
    }
}
