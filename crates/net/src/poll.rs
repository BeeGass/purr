//! Waiting for many things at once. Linux does that with epoll and an eventfd, macOS with a
//! kqueue and a pipe.

#[cfg(target_os = "linux")]
mod epoll;
#[cfg(target_os = "macos")]
mod kqueue;

#[cfg(target_os = "linux")]
pub use epoll::{Poller, Waker};
#[cfg(target_os = "macos")]
pub use kqueue::{Poller, Waker};

/// What happened to a watched descriptor.
// GUARDRAIL-ALLOW(DA-SECRET-DEBUG): owner=API-AUDIT reason=token is a u64 poller registration id, not a secret
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ready {
    /// The number it was registered with.
    pub token: u64,
    /// There is something to read, or the other side has gone.
    pub readable: bool,
    /// There is room to write.
    pub writable: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    /// What the poller has to tell, as (token, readable, writable).
    fn seen(poller: &Poller) -> Vec<(u64, bool, bool)> {
        let mut ready = Vec::new();
        let wait = Some(Duration::from_millis(20));
        poller.wait(wait, &mut ready).unwrap();
        let mut seen: Vec<_> = ready
            .iter()
            .map(|r| (r.token, r.readable, r.writable))
            .collect();
        seen.sort_unstable();
        seen
    }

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
        assert!(poller.remove(&b).is_err(), "it was not watched");
    }

    #[test]
    fn writing_is_watched_when_it_is_asked_for() {
        let poller = Poller::new().unwrap();
        let (mut a, mut b) = UnixStream::pair().unwrap();
        poller.add(&a, 1, false).unwrap();
        assert_eq!(seen(&poller), []);
        poller.set_write(&a, 1, true).unwrap();
        assert_eq!(seen(&poller), [(1, false, true)]);
        b.write_all(b"x").unwrap();
        assert_eq!(seen(&poller), [(1, true, true)], "told of once");
        poller.set_write(&a, 1, false).unwrap();
        assert_eq!(seen(&poller), [(1, true, false)]);
        poller.change(&a, 1, (true, false), (false, false)).unwrap();
        a.write_all(b"x").unwrap();
        drop(b);
        assert_eq!(seen(&poller), [], "nothing is watched");
        poller.change(&a, 2, (false, false), (true, false)).unwrap();
        assert_eq!(seen(&poller), [(2, true, false)]);
    }

    #[test]
    fn a_side_that_has_gone_is_told_also_to_who_only_writes() {
        let poller = Poller::new().unwrap();
        let (a, b) = UnixStream::pair().unwrap();
        poller.change(&a, 1, (false, false), (false, true)).unwrap();
        assert_eq!(seen(&poller), [(1, false, true)]);
        drop(b);
        assert_eq!(seen(&poller), [(1, true, true)]);
    }

    #[test]
    fn a_descriptor_that_is_closed_is_forgotten() {
        let poller = Poller::new().unwrap();
        let (mut a, b) = UnixStream::pair().unwrap();
        poller.add(&b, 1, false).unwrap();
        a.write_all(b"x").unwrap();
        drop(b);
        assert_eq!(seen(&poller), []);
    }

    #[test]
    fn what_is_written_to_a_waker_wakes_until_it_is_cleared() {
        let poller = Poller::new().unwrap();
        let waker = Waker::new().unwrap();
        poller.add(&waker, 3, false).unwrap();
        // As a signal handler does, more than once.
        for _ in 0..20 {
            rustix::io::write(waker.writer(), &1_u64.to_ne_bytes()).unwrap();
        }
        waker.wake();
        assert_eq!(seen(&poller), [(3, true, false)]);
        waker.clear();
        assert_eq!(seen(&poller), []);
    }
}
