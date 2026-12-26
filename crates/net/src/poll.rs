//! Waiting for many things at once.

use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, OwnedFd};
use std::sync::Arc;
use std::time::Duration;

use rustix::event::epoll::{self, CreateFlags, EventData, EventFlags};
use rustix::event::{EventfdFlags, Timespec, eventfd};
use rustix::io::Errno;

/// Most events taken from the kernel at once. More are delivered by the next call.
const BATCH: usize = 128;

/// What happened to a watched descriptor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ready {
    /// The number it was registered with.
    pub token: u64,
    /// There is something to read, or the other side has gone.
    pub readable: bool,
    /// There is room to write.
    pub writable: bool,
}

/// A set of watched descriptors.
#[derive(Debug)]
pub struct Poller {
    epoll: OwnedFd,
}

impl Poller {
    /// An empty set.
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            epoll: epoll::create(CreateFlags::CLOEXEC)?,
        })
    }

    fn flags(write: bool) -> EventFlags {
        let read = EventFlags::IN | EventFlags::RDHUP;
        if write { read | EventFlags::OUT } else { read }
    }

    /// Watches a descriptor for reading, and for writing if `write` is set. The descriptor
    /// must be removed, or closed for good, before its token is used again.
    pub fn add(&self, fd: impl AsFd, token: u64, write: bool) -> io::Result<()> {
        let data = EventData::new_u64(token);
        Ok(epoll::add(&self.epoll, fd, data, Self::flags(write))?)
    }

    /// Changes whether a descriptor is watched for writing.
    pub fn set_write(&self, fd: impl AsFd, token: u64, write: bool) -> io::Result<()> {
        let data = EventData::new_u64(token);
        Ok(epoll::modify(&self.epoll, fd, data, Self::flags(write))?)
    }

    /// Changes what a descriptor is watched for, given as (read, write) before and after. One
    /// that is watched for nothing is not reported at all, not even when it is closed.
    pub fn change(
        &self,
        fd: impl AsFd,
        token: u64,
        was: (bool, bool),
        now: (bool, bool),
    ) -> io::Result<()> {
        let mut flags = EventFlags::empty();
        if now.0 {
            flags |= EventFlags::IN | EventFlags::RDHUP;
        }
        if now.1 {
            flags |= EventFlags::OUT;
        }
        let data = EventData::new_u64(token);
        match (was, now) {
            ((false, false), (false, false)) => {}
            (_, (false, false)) => epoll::delete(&self.epoll, fd)?,
            ((false, false), _) => epoll::add(&self.epoll, fd, data, flags)?,
            _ => epoll::modify(&self.epoll, fd, data, flags)?,
        }
        Ok(())
    }

    /// Stops watching a descriptor.
    pub fn remove(&self, fd: impl AsFd) -> io::Result<()> {
        Ok(epoll::delete(&self.epoll, fd)?)
    }

    /// Waits until something happens or the time is up, whichever comes first.
    pub fn wait(&self, timeout: Option<Duration>, out: &mut Vec<Ready>) -> io::Result<()> {
        out.clear();
        let mut space = [MaybeUninit::uninit(); BATCH];
        let timeout = timeout.map(|t| Timespec {
            tv_sec: i64::try_from(t.as_secs()).unwrap_or(i64::MAX),
            tv_nsec: t.subsec_nanos().into(),
        });
        let events = match epoll::wait(&self.epoll, &mut space, timeout.as_ref()) {
            Ok((events, _)) => events,
            Err(Errno::INTR) => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        for e in events {
            let flags = e.flags;
            let gone = EventFlags::HUP | EventFlags::ERR | EventFlags::RDHUP;
            out.push(Ready {
                token: e.data.u64(),
                readable: flags.intersects(EventFlags::IN | gone),
                writable: flags.intersects(EventFlags::OUT),
            });
        }
        Ok(())
    }
}

/// Wakes a poller from another thread.
#[derive(Clone, Debug)]
pub struct Waker(Arc<OwnedFd>);

impl Waker {
    /// A waker to be watched with [`Poller::add`].
    pub fn new() -> io::Result<Self> {
        let flags = EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK;
        Ok(Self(Arc::new(eventfd(0, flags)?)))
    }

    /// Makes the poller return.
    pub fn wake(&self) {
        // The only possible error means that a wake-up is pending already.
        let _ = rustix::io::write(&*self.0, &1_u64.to_ne_bytes());
    }

    /// Forgets past wake-ups. Call it before looking at what caused them.
    pub fn clear(&self) {
        let _ = rustix::io::read(&*self.0, &mut [0_u8; 8]);
    }
}

impl AsFd for Waker {
    fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        self.0.as_fd()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::net::UnixStream;

    #[test]
    fn reports_readers_wakers_and_timeouts() {
        let poller = Poller::new().unwrap();
        let (mut a, b) = UnixStream::pair().unwrap();
        let waker = Waker::new().unwrap();
        poller.add(&b, 1, false).unwrap();
        poller.add(&waker, 2, false).unwrap();
        let mut ready = Vec::new();
        poller
            .wait(Some(Duration::from_millis(1)), &mut ready)
            .unwrap();
        assert_eq!(ready, []);

        let other = waker.clone();
        std::thread::spawn(move || other.wake()).join().unwrap();
        poller.wait(None, &mut ready).unwrap();
        assert_eq!(ready[0].token, 2);
        waker.clear();

        a.write_all(b"x").unwrap();
        poller.wait(None, &mut ready).unwrap();
        assert!(ready.len() == 1 && ready[0].token == 1 && ready[0].readable);
        poller.remove(&b).unwrap();
        poller.wait(Some(Duration::ZERO), &mut ready).unwrap();
        assert_eq!(ready, []);
    }
}
