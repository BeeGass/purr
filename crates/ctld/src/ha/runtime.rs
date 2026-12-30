//! Live HA election timer, heartbeat loop, and witness arbiter runtime (`T5.1.3.4`).
//!
//! Drives [`crate::ha::ElectionState`] over local/TCP streams using a deterministic
//! tick interface so tests can simulate leader crash, witness restart, and lease
//! expiry without flaky wall-clock sleeps.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use crate::ha::{ElectionState, HaRole, VoteReply, VoteRequest};

/// Action emitted by one HA cluster node on a timer tick or message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HaAction {
    /// Broadcast vote request to peers and witness.
    BroadcastVote(VoteRequest),
    /// Broadcast leader heartbeat for `epoch`.
    BroadcastHeartbeat {
        /// Leader election epoch.
        epoch: u64,
        /// Leader id.
        leader: String,
    },
    /// Elected Primary ready to serve writes at `epoch`.
    BecameLeader {
        /// Newly elected epoch.
        epoch: u64,
    },
    /// Lost lease or observed higher epoch; stepped down to Standby.
    SteppedDown {
        /// Current observed epoch.
        epoch: u64,
    },
}

/// Timer-driven wrapper around [`ElectionState`].
#[derive(Clone, Debug)]
pub struct ElectionRuntime {
    /// Underlying consensus state.
    pub state: ElectionState,
    heartbeat_every: Duration,
    election_timeout: Duration,
    last_contact: Instant,
    last_heartbeat_sent: Option<Instant>,
}

impl ElectionRuntime {
    /// Create a runtime node with explicit heartbeat and election timeouts.
    #[must_use]
    pub fn new(
        id: impl Into<String>,
        total_voters: usize,
        lease_duration: Duration,
        heartbeat_every: Duration,
        election_timeout: Duration,
        now: Instant,
    ) -> Self {
        Self {
            state: ElectionState::new(id, total_voters, lease_duration),
            heartbeat_every,
            election_timeout,
            last_contact: now,
            last_heartbeat_sent: None,
        }
    }

    /// Advance timers at `now` and emit any required election/heartbeat action.
    pub fn tick(&mut self, now: Instant, last_seq: u64) -> Option<HaAction> {
        match self.state.role {
            HaRole::Leader => {
                if !self.state.holds_lease(now) {
                    let epoch = self.state.epoch;
                    self.state.step_down(epoch, None);
                    self.last_contact = now;
                    return Some(HaAction::SteppedDown { epoch });
                }
                let send = self
                    .last_heartbeat_sent
                    .is_none_or(|t| now.saturating_duration_since(t) >= self.heartbeat_every);
                if send {
                    self.last_heartbeat_sent = Some(now);
                    return Some(HaAction::BroadcastHeartbeat {
                        epoch: self.state.epoch,
                        leader: self.state.id.clone(),
                    });
                }
                None
            }
            HaRole::Standby | HaRole::Candidate => {
                if now.saturating_duration_since(self.last_contact) >= self.election_timeout {
                    self.last_contact = now;
                    return Some(HaAction::BroadcastVote(self.state.start_election(last_seq)));
                }
                None
            }
        }
    }

    /// Process an incoming heartbeat from a leader.
    pub fn on_heartbeat(&mut self, epoch: u64, leader: &str, now: Instant) -> bool {
        let ok = self.state.observe_heartbeat(epoch, leader, now);
        if ok {
            self.last_contact = now;
        }
        ok
    }

    /// Process an incoming vote reply and emit `BecameLeader` on quorum.
    pub fn on_vote_reply(&mut self, reply: &VoteReply, now: Instant) -> Option<HaAction> {
        let before = self.state.role;
        if self.state.observe_vote(reply, now) {
            self.last_heartbeat_sent = Some(now);
            return Some(HaAction::BecameLeader {
                epoch: self.state.epoch,
            });
        }
        if before == HaRole::Leader && self.state.role != HaRole::Leader {
            return Some(HaAction::SteppedDown {
                epoch: self.state.epoch,
            });
        }
        None
    }
}

/// In-memory witness arbiter tracking durable votes per epoch for 2-node HA pairs.
#[derive(Clone, Debug, Default)]
pub struct WitnessArbiter {
    highest_epoch: u64,
    votes: BTreeMap<u64, String>,
}

impl WitnessArbiter {
    /// Decide a candidate's vote request; grants at most one vote per epoch.
    pub fn vote(&mut self, req: &VoteRequest) -> VoteReply {
        if req.epoch < self.highest_epoch {
            return VoteReply {
                epoch: self.highest_epoch,
                granted: false,
                voter: "witness".to_owned(),
            };
        }
        if let Some(winner) = self.votes.get(&req.epoch) {
            return VoteReply {
                epoch: req.epoch,
                granted: winner == &req.candidate,
                voter: "witness".to_owned(),
            };
        }
        self.highest_epoch = req.epoch;
        self.votes.insert(req.epoch, req.candidate.clone());
        VoteReply {
            epoch: req.epoch,
            granted: true,
            voter: "witness".to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_elects_single_leader_and_steps_down_on_lease_loss() {
        let t0 = Instant::now();
        let lease = Duration::from_secs(5);
        let hb = Duration::from_secs(1);
        let timeout = Duration::from_secs(3);

        let mut a = ElectionRuntime::new("a", 3, lease, hb, timeout, t0);
        let mut b = ElectionRuntime::new("b", 3, lease, hb, timeout, t0);
        let mut w = WitnessArbiter::default();

        assert_eq!(a.tick(t0 + Duration::from_secs(1), 10), None);
        let Some(HaAction::BroadcastVote(req)) = a.tick(t0 + timeout, 10) else {
            return assert_eq!(0, 1, "expected election trigger");
        };
        let rep = w.vote(&req);
        assert!(rep.granted);
        assert_eq!(
            a.on_vote_reply(&rep, t0 + timeout),
            Some(HaAction::BecameLeader { epoch: 1 })
        );
        // Competing vote in same epoch refused by witness.
        assert!(
            !w.vote(&VoteRequest {
                epoch: 1,
                candidate: "b".into(),
                last_seq: 10
            })
            .granted
        );
        // Heartbeat keeps b as standby.
        assert!(b.on_heartbeat(1, "a", t0 + timeout + hb));
        assert_eq!(b.tick(t0 + timeout + hb + Duration::from_secs(1), 10), None);

        // Lease expires without renewal -> a steps down.
        assert_eq!(
            a.tick(t0 + timeout + lease, 10),
            Some(HaAction::SteppedDown { epoch: 1 })
        );
    }
}
