//! Leader election, lease tracking, and 2-node witness arbiter (`T5.1.3.1`).
//!
//! Matches `proof/tla/HaFailover.tla`: strict majority quorum prevents dual leaders,
//! higher epochs force immediate step-down, and a witness breaks 2-node ties.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

pub mod daemon_bridge;
pub mod runtime;
pub mod service;
pub use daemon_bridge::{
    BridgeError, DaemonHaBridge, DaemonHaConfig, STORE_SYNC_MAGIC, StoreSyncFrame,
    apply_store_sync_frame, is_ha_enabled, is_replicable_store_file,
};
pub use purr_store::ha::{EpochCursor, HaWalEnvelope, HaWalError, QuorumTracker};
pub use service::{
    ClientHaRequest, ClientHaResponse, CommittedEntry, HaClusterRuntime, HaNodeConfig,
    HaReplicaNode, HaSocketHandle, PeerEndpoint, WriteRejected,
};

/// Role of a controller node in an HA cluster.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HaRole {
    /// Follows the current leader and serves read-only redirects.
    Standby,
    /// Seeks quorum votes for `epoch`.
    Candidate,
    /// Holds leadership for `epoch` while its lease remains valid.
    Leader,
}

/// Request sent by a candidate during election.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoteRequest {
    /// Candidate election epoch.
    pub epoch: u64,
    /// Candidate identifier.
    pub candidate: String,
    /// Candidate's last durable log sequence.
    pub last_seq: u64,
}

/// Response from a voter or witness arbiter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoteReply {
    /// Voter's epoch after handling the request.
    pub epoch: u64,
    /// Whether the vote was granted.
    pub granted: bool,
    /// Voter identifier.
    pub voter: String,
}

/// In-memory election state machine for one controller (or witness).
#[derive(Clone, Debug)]
pub struct ElectionState {
    /// Unique identifier of this controller.
    pub id: String,
    /// Total voting members (including witness if configured).
    pub total_voters: usize,
    /// Current monotonic epoch.
    pub epoch: u64,
    /// Current role.
    pub role: HaRole,
    /// Known leader id for redirects.
    pub leader: Option<String>,
    /// Candidate voted for in `epoch`, if any.
    voted_for: Option<String>,
    /// Votes collected while `Candidate` in `epoch`.
    votes: BTreeSet<String>,
    /// Lease duration renewed on quorum heartbeats.
    lease_duration: Duration,
    /// Instant at which the current leader lease expires.
    lease_until: Option<Instant>,
}

impl ElectionState {
    /// Create a standby node in an HA group of `total_voters` members.
    #[must_use]
    pub fn new(id: impl Into<String>, total_voters: usize, lease_duration: Duration) -> Self {
        Self {
            id: id.into(),
            total_voters: total_voters.max(1),
            epoch: 0,
            role: HaRole::Standby,
            leader: None,
            voted_for: None,
            votes: BTreeSet::new(),
            lease_duration,
            lease_until: None,
        }
    }

    /// Strict majority count required to elect a leader or hold a quorum.
    #[must_use]
    pub const fn quorum(&self) -> usize {
        self.total_voters / 2 + 1
    }

    /// Start a new election, advancing `epoch` and self-voting.
    pub fn start_election(&mut self, last_seq: u64) -> VoteRequest {
        self.epoch = self.epoch.saturating_add(1);
        self.role = HaRole::Candidate;
        self.leader = None;
        self.voted_for = Some(self.id.clone());
        self.votes.clear();
        self.votes.insert(self.id.clone());
        self.lease_until = None;
        VoteRequest {
            epoch: self.epoch,
            candidate: self.id.clone(),
            last_seq,
        }
    }

    /// Decide a vote request, refusing stale epochs or lagging logs.
    pub fn handle_vote(&mut self, req: &VoteRequest, my_last_seq: u64) -> VoteReply {
        if req.epoch < self.epoch {
            return VoteReply {
                epoch: self.epoch,
                granted: false,
                voter: self.id.clone(),
            };
        }
        if req.epoch > self.epoch {
            self.epoch = req.epoch;
            self.role = HaRole::Standby;
            self.leader = None;
            self.voted_for = None;
            self.votes.clear();
            self.lease_until = None;
        }
        let log_ok = req.last_seq >= my_last_seq;
        let can_vote = self
            .voted_for
            .as_deref()
            .is_none_or(|who| who == req.candidate);
        let granted = log_ok && can_vote;
        if granted {
            self.voted_for = Some(req.candidate.clone());
        }
        VoteReply {
            epoch: self.epoch,
            granted,
            voter: self.id.clone(),
        }
    }

    /// Record an incoming [`VoteReply`]; promotes to `Leader` once quorum is reached.
    pub fn observe_vote(&mut self, reply: &VoteReply, now: Instant) -> bool {
        if reply.epoch > self.epoch {
            self.step_down(reply.epoch, None);
            return false;
        }
        if reply.epoch < self.epoch || self.role != HaRole::Candidate || !reply.granted {
            return false;
        }
        self.votes.insert(reply.voter.clone());
        if self.votes.len() >= self.quorum() {
            self.role = HaRole::Leader;
            self.leader = Some(self.id.clone());
            self.lease_until = Some(now + self.lease_duration);
            return true;
        }
        false
    }

    /// Accept a heartbeat from `leader` at `epoch` (step down on higher epoch).
    pub fn observe_heartbeat(&mut self, epoch: u64, leader: &str, now: Instant) -> bool {
        if epoch < self.epoch {
            return false;
        }
        if epoch == self.epoch && self.role == HaRole::Leader && leader != self.id {
            return false;
        }
        if epoch > self.epoch || self.role != HaRole::Standby {
            self.step_down(epoch, Some(leader.to_owned()));
        } else {
            self.leader = Some(leader.to_owned());
        }
        self.lease_until = Some(now + self.lease_duration);
        true
    }

    /// Force transition to `Standby` at `new_epoch`.
    pub fn step_down(&mut self, new_epoch: u64, leader: Option<String>) {
        if new_epoch > self.epoch {
            self.epoch = new_epoch;
            self.voted_for = None;
        }
        self.role = HaRole::Standby;
        self.leader = leader;
        self.votes.clear();
        self.lease_until = None;
    }

    /// True if this node currently holds an unexpired leader lease.
    #[must_use]
    pub fn holds_lease(&self, now: Instant) -> bool {
        self.role == HaRole::Leader && self.lease_until.is_some_and(|until| now < until)
    }

    /// Redirect target for standby client/node requests (`None` if leader or unknown).
    #[must_use]
    pub fn redirect_target(&self) -> Option<&str> {
        (self.role != HaRole::Leader)
            .then_some(self.leader.as_deref())
            .flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_node_with_witness_prevents_split_brain_and_steps_down() {
        let now = Instant::now();
        let lease = Duration::from_secs(5);
        let mut a = ElectionState::new("ctl-a", 3, lease);
        let mut b = ElectionState::new("ctl-b", 3, lease);
        let mut witness = ElectionState::new("witness", 3, lease);

        // ctl-a wins with witness vote (2 of 3).
        let req_a = a.start_election(10);
        let rep_w = witness.handle_vote(&req_a, 0);
        assert!(rep_w.granted);
        assert!(a.observe_vote(&rep_w, now));
        assert!(a.holds_lease(now));

        // ctl-b starts same-epoch election: witness MUST refuse second vote in epoch 1.
        let req_b_stale = VoteRequest {
            epoch: 1,
            candidate: "ctl-b".into(),
            last_seq: 10,
        };
        assert!(!witness.handle_vote(&req_b_stale, 0).granted);

        // Heartbeat tells ctl-b to redirect to ctl-a.
        assert!(b.observe_heartbeat(1, "ctl-a", now));
        assert_eq!(b.redirect_target(), Some("ctl-a"));

        // Lease expires, ctl-b runs epoch 2 and wins via witness; ctl-a steps down.
        let req_b = b.start_election(10);
        assert!(b.epoch > a.epoch);
        // Set b.epoch = 2 explicitly after heartbeat bumped it to 1.
        let rep_w2 = witness.handle_vote(&req_b, 0);
        assert!(rep_w2.granted);
        assert!(b.observe_vote(&rep_w2, now + lease));
        assert!(b.holds_lease(now + lease));

        assert!(!a.observe_heartbeat(1, "old", now + lease));
        assert!(a.observe_heartbeat(b.epoch, "ctl-b", now + lease));
        assert_eq!(a.role, HaRole::Standby);
        assert_eq!(a.redirect_target(), Some("ctl-b"));
    }
}
