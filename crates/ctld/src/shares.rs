//! What the connections of one user may cost. Every user of a machine can connect, and other
//! clusters' users come through the tunnel, so what one of them can make the controller hold,
//! or do before the others get their turn, is bounded. Root and our own user are not.

use std::collections::HashMap;

/// Bytes that the connections of one user may make us keep between them: what they have sent
/// and we have not taken apart, what we have to tell them and they have not taken, and the
/// questions we have yet to answer. One connection alone is bounded by limits of its own.
const HELD: usize = 256 << 20;

/// A connection that holds no more than this is not closed for what the others of its user
/// hold, so that short questions get through while a large answer is on its way.
const SMALL: usize = 16 << 10;

/// What is taken from one connection, and from one user, in one turn of the loop: a message
/// counts as one, and as one more for every 64 KiB of it.
pub(crate) const TURN: usize = 256;

#[derive(Default)]
pub(crate) struct Shares {
    held: HashMap<u32, usize>,
    taken: HashMap<u32, usize>,
}

impl Shares {
    /// Notes that a connection of a user now makes us keep `now` bytes instead of `before`.
    /// False if that is more than the user may.
    pub(crate) fn hold(&mut self, user: u32, before: usize, now: usize) -> bool {
        let total = self.held.get(&user).copied().unwrap_or(0);
        let total = total.saturating_sub(before).saturating_add(now);
        if total == 0 {
            self.held.remove(&user);
        } else {
            self.held.insert(user, total);
        }
        total <= HELD || total == now || now <= SMALL
    }

    /// True if something more may be taken from this user in this turn.
    pub(crate) fn may_take(&self, user: u32) -> bool {
        self.taken.get(&user).is_none_or(|taken| *taken < TURN)
    }

    pub(crate) fn took(&mut self, user: u32, cost: usize) {
        let taken = self.taken.entry(user).or_default();
        *taken = taken.saturating_add(cost);
    }

    pub(crate) fn new_turn(&mut self) {
        self.taken.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_user_cannot_add_to_what_they_hold_for_ever() {
        let mut shares = Shares::default();
        assert!(shares.hold(1, 0, HELD + 1), "one alone has its own limits");
        assert!(shares.hold(1, 0, SMALL), "a short question");
        assert!(!shares.hold(1, 0, SMALL + 1));
        assert!(shares.hold(2, 0, HELD), "another user");
        // The connections that were refused are closed, and the large one is read.
        assert!(shares.hold(1, SMALL + 1, 0));
        assert!(shares.hold(1, HELD + 1, HELD / 2));
        assert!(shares.hold(1, 0, HELD / 2 - SMALL));
        assert!(!shares.hold(1, 0, SMALL + 1));
        assert!(shares.hold(1, SMALL + 1, 0));
        shares.hold(1, HELD / 2, 0);
        shares.hold(1, HELD / 2 - SMALL, 0);
        shares.hold(1, SMALL, 0);
        assert!(!shares.held.contains_key(&1), "nothing is left over");
    }

    #[test]
    fn a_turn_ends() {
        let mut shares = Shares::default();
        let mut taken = 0;
        while shares.may_take(1) {
            shares.took(1, 1);
            taken += 1;
        }
        assert_eq!(taken, TURN);
        assert!(shares.may_take(2));
        shares.new_turn();
        assert!(shares.may_take(1));
    }
}
