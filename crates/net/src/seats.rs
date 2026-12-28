//! Who may have how many connections. Every user of a machine can connect to a daemon's
//! sockets, so no single one may take them all, and some are kept for root and the daemons of
//! the nodes.

use std::collections::HashMap;

use rustix::process::{Resource, getrlimit, setrlimit};

/// Descriptors for everything else: files, hooks, readers.
const OTHERS: usize = 64;

/// One user may have one in this many, and as many are kept for the trusted.
const SHARE: usize = 4;

/// The most descriptors that are asked for. macOS refuses a request for more than its
/// `OPEN_MAX`.
const MOST: u64 = if cfg!(target_os = "macos") {
    10_240
} else {
    65_536
};

/// Raises the number of descriptors that this process can have open at once, and returns it.
#[must_use]
pub fn more_descriptors() -> usize {
    let mut limit = getrlimit(Resource::Nofile);
    let want = limit.maximum.unwrap_or(u64::MAX).min(MOST);
    if limit.current.is_some_and(|c| c < want) {
        limit.current = Some(want);
        // Without it fewer clients can be served at once, which is all.
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort RLIMIT_NOFILE raise; actual limit is re-read on the next line
        let _ = setrlimit(Resource::Nofile, limit);
    }
    getrlimit(Resource::Nofile).current.unwrap_or(want) as usize
}

/// The connections of a daemon, by user.
#[derive(Debug)]
pub struct Seats {
    most: usize,
    taken: usize,
    by_user: HashMap<u32, usize>,
}

impl Seats {
    /// For a process that may spend this many descriptors on connections and a few other
    /// things.
    #[must_use]
    pub fn new(descriptors: usize) -> Self {
        Self {
            most: descriptors.saturating_sub(OTHERS).max(SHARE),
            taken: 0,
            by_user: HashMap::new(),
        }
    }

    /// Notes a connection of a user, unless there is none left for them.
    pub fn take(&mut self, uid: u32, trusted: bool) -> bool {
        let share = self.most / SHARE;
        let mine = self.by_user.get(&uid).copied().unwrap_or(0);
        let left = self.most.saturating_sub(self.taken);
        let room = if trusted {
            left > 0
        } else {
            mine < share && left > share
        };
        if room {
            self.taken += 1;
            self.by_user.insert(uid, mine + 1);
        }
        room
    }

    /// A connection of a user that was noted is over.
    pub fn free(&mut self, uid: u32) {
        if let Some(n) = self.by_user.get_mut(&uid) {
            self.taken -= 1;
            *n -= 1;
            if *n == 0 {
                self.by_user.remove(&uid);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nobody_can_keep_the_others_out() {
        let mut seats = Seats::new(OTHERS + 100);
        let taken = |seats: &mut Seats, uid, trusted| {
            (0..1000).take_while(|_| seats.take(uid, trusted)).count()
        };
        assert_eq!(taken(&mut seats, 1000, false), 25);
        assert_eq!(taken(&mut seats, 1001, false), 25);
        assert_eq!(taken(&mut seats, 1002, false), 25);
        assert_eq!(taken(&mut seats, 1003, false), 0, "the rest is kept");
        assert_eq!(taken(&mut seats, 0, true), 25);
        seats.free(1001);
        assert_eq!(taken(&mut seats, 1001, false), 0);
        assert_eq!(taken(&mut seats, 0, true), 1);
        for _ in 0..26 {
            seats.free(0);
        }
        assert_eq!(taken(&mut seats, 1001, false), 1);
        seats.free(7);
        assert_eq!((seats.taken, seats.by_user.len()), (75, 3));
    }

    #[test]
    fn there_is_always_a_seat() {
        assert!(Seats::new(0).take(0, true));
    }
}
