//! Stage-1 exhaustive BFS, permutation, non-canonical restore, and wire-framing
//! conformance tests for HA election, replication quorum, read replicas, redirects,
//! and bounded serialization in `purr-ctld`, `purr-store`, and `purr-net`.

use std::collections::{BTreeSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use purr_core::event::{Event, NameKind};
use purr_core::ids::{JobId, PartIdx};
use purr_core::spec::JobSpec;
use purr_core::state::State;
use purr_core::time::{Span, Time};
use purr_ctld::ha::{ElectionState, HaRole, VoteReply, VoteRequest};
use purr_ctld::ha_runtime::{ElectionRuntime, HaAction, WitnessArbiter};
use purr_ctld::replica::{ReadReplica, ReplicaError};
use purr_net::ha_rpc::{HaRpc, HaRpcError, MAX_SNAPSHOT_CHUNK, decode_frame, encode_frame};
use purr_net::retry::{DEFAULT_MAX_HOPS, Redirect, RedirectError, RedirectTracker};
use purr_net::{
    ControlOperation, Hello, Role, WireError, encode, encode_raw, encode_raw_within, encode_within,
    to_vec,
};
use purr_store::ha::{EpochCursor, HaWalEnvelope, HaWalError, QuorumTracker};

const MAX_ELECTION_EPOCH: u64 = 3;
const WITNESS_ID: usize = 2;
const NODE_IDS: [&str; 2] = ["ctl-a", "ctl-b"];
const VOTER_NAMES: [&str; 3] = ["ctl-a", "ctl-b", "witness"];
const LEASE_DURATION: Duration = Duration::from_secs(5);
const HEARTBEAT_EVERY: Duration = Duration::from_secs(1);
const ELECTION_TIMEOUT: Duration = Duration::from_secs(3);

/// Bit index for `(epoch in 1..=3, node in 0..=1)`.
const fn req_bit(epoch: u64, node: usize) -> u8 {
    1_u8 << (((epoch - 1) * 2) as usize + node)
}

/// Bit index for `(epoch in 1..=3, voter in 0..=2, cand in 0..=1, granted in 0..=1)` (`36` bits).
const fn reply_bit(epoch: u64, voter: usize, cand: usize, granted: bool) -> u64 {
    let idx = (((epoch - 1) as usize * 3 + voter) * 2 + cand) * 2
        + if granted { 1_usize } else { 0_usize };
    1_u64 << idx
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct NodeKey {
    epoch: u64,
    role: u8,
    leader: u8,
    voted_for: u8,
    votes_mask: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ElectionBfsKey {
    nodes: [NodeKey; 2],
    witness_epoch: u64,
    witness_votes: [u8; 3],
    pending_witness_reqs: u8,
    pending_peer_reqs: u8,
    pending_replies: u64,
    pending_hbs: u8,
    leader_hist: [u8; 3],
}

#[derive(Clone, Debug)]
struct ElectionWorld {
    nodes: [ElectionRuntime; 2],
    clocks: [Instant; 2],
    voted_for: [u8; 2],
    votes_mask: [u8; 2],
    witness: WitnessArbiter,
    witness_epoch: u64,
    witness_votes: [u8; 3],
    pending_witness_reqs: u8,
    pending_peer_reqs: u8,
    pending_replies: u64,
    pending_hbs: u8,
    seen_hbs: u8,
    seen_replies: u64,
    seen_witness_reqs: u8,
    seen_peer_reqs: u8,
    leader_hist: [u8; 3],
}

fn role_tag(role: HaRole) -> u8 {
    match role {
        HaRole::Standby => 0,
        HaRole::Candidate => 1,
        HaRole::Leader => 2,
    }
}

fn leader_tag(name: Option<&str>) -> u8 {
    match name {
        Some("ctl-a") => 1,
        Some("ctl-b") => 2,
        _ => 0,
    }
}

impl ElectionWorld {
    fn new(t0: Instant) -> Self {
        let a = ElectionRuntime::new(
            NODE_IDS[0],
            3,
            LEASE_DURATION,
            HEARTBEAT_EVERY,
            ELECTION_TIMEOUT,
            t0,
        );
        let b = ElectionRuntime::new(
            NODE_IDS[1],
            3,
            LEASE_DURATION,
            HEARTBEAT_EVERY,
            ELECTION_TIMEOUT,
            t0,
        );
        Self {
            nodes: [a, b],
            clocks: [t0, t0],
            voted_for: [0, 0],
            votes_mask: [0, 0],
            witness: WitnessArbiter::default(),
            witness_epoch: 0,
            witness_votes: [0; 3],
            pending_witness_reqs: 0,
            pending_peer_reqs: 0,
            pending_replies: 0,
            pending_hbs: 0,
            seen_hbs: 0,
            seen_replies: 0,
            seen_witness_reqs: 0,
            seen_peer_reqs: 0,
            leader_hist: [0; 3],
        }
    }

    fn key(&self) -> ElectionBfsKey {
        let node_key = |idx: usize| NodeKey {
            epoch: self.nodes[idx].state.epoch,
            role: role_tag(self.nodes[idx].state.role),
            leader: leader_tag(self.nodes[idx].state.leader.as_deref()),
            voted_for: self.voted_for[idx],
            votes_mask: self.votes_mask[idx],
        };
        ElectionBfsKey {
            nodes: [node_key(0), node_key(1)],
            witness_epoch: self.witness_epoch,
            witness_votes: self.witness_votes,
            pending_witness_reqs: self.pending_witness_reqs,
            pending_peer_reqs: self.pending_peer_reqs,
            pending_replies: self.pending_replies,
            pending_hbs: self.pending_hbs,
            leader_hist: self.leader_hist,
        }
    }

    /// Remove messages that are strictly stale relative to their destination's epoch
    /// (stale delivery refusal is verified exhaustively on clones in every reachable state).
    fn prune_stale(&mut self) {
        for ep in 1..=MAX_ELECTION_EPOCH {
            for cand in 0..2_usize {
                let bit = req_bit(ep, cand);
                if ep < self.witness_epoch {
                    self.pending_witness_reqs &= !bit;
                }
                if ep < self.nodes[1 - cand].state.epoch {
                    self.pending_peer_reqs &= !bit;
                }
                if ep < self.nodes[1 - cand].state.epoch {
                    self.pending_hbs &= !bit;
                }
                for voter in 0..3_usize {
                    for granted in [false, true] {
                        let rbit = reply_bit(ep, voter, cand, granted);
                        if ep < self.nodes[cand].state.epoch {
                            self.pending_replies &= !rbit;
                        }
                    }
                }
            }
        }
    }

    fn record_leader(&mut self, epoch: u64, node: usize) {
        let slot = (epoch - 1) as usize;
        let tag = (node + 1) as u8;
        if self.leader_hist[slot] != 0 {
            assert_eq!(
                self.leader_hist[slot], tag,
                "SingleLeaderPerEpoch violated at epoch {epoch}: {} vs {tag}",
                self.leader_hist[slot]
            );
        } else {
            self.leader_hist[slot] = tag;
        }
    }
}

#[derive(Default)]
struct ElectionCounters {
    states: usize,
    epoch1_leader_a: usize,
    epoch1_leader_b: usize,
    failover_to_epoch2: usize,
    failover_to_epoch3: usize,
    split_vote_refused_by_witness: usize,
    stale_req_refused_by_witness: usize,
    stale_heartbeat_rejected: usize,
    stale_reply_ignored: usize,
    lease_expiry_stepdown: usize,
    stale_envelope_rejected: usize,
    higher_epoch_stepdown: usize,
}

fn check_election_invariants(world: &ElectionWorld, counters: &mut ElectionCounters) {
    // At most one leader in any epoch simultaneously.
    if world.nodes[0].state.role == HaRole::Leader && world.nodes[1].state.role == HaRole::Leader {
        assert_ne!(
            world.nodes[0].state.epoch, world.nodes[1].state.epoch,
            "dual simultaneous leaders in epoch {}",
            world.nodes[0].state.epoch
        );
    }

    for idx in 0..2 {
        let st = &world.nodes[idx].state;
        if st.role == HaRole::Leader {
            assert_eq!(st.redirect_target(), None);
            assert_eq!(world.leader_hist[(st.epoch - 1) as usize], (idx + 1) as u8);

            // Leader envelope acceptance + duplicate/stale rejection check on EpochCursor.
            let mut cursor = EpochCursor::default();
            let env = HaWalEnvelope {
                epoch: st.epoch,
                term_index: 1,
                seq: st.epoch,
                payload: b"commit".to_vec(),
            };
            assert_eq!(cursor.accept(&env), Ok(()));
            assert_eq!(
                cursor.accept(&env),
                Err(HaWalError::NonMonotonic {
                    got: (st.epoch, 1),
                    prev: (st.epoch, 1),
                })
            );
            let stale_env = HaWalEnvelope {
                epoch: st.epoch - 1,
                term_index: 99,
                seq: 99,
                payload: b"stale".to_vec(),
            };
            assert_eq!(
                cursor.accept(&stale_env),
                Err(HaWalError::StaleEpoch {
                    got: st.epoch - 1,
                    observed: st.epoch,
                })
            );
            counters.stale_envelope_rejected += 1;
        } else {
            assert_ne!(st.redirect_target(), Some(NODE_IDS[idx]));
        }

        // Probe every previously sent stale heartbeat on a clone: must fail closed.
        for ep in 1..=MAX_ELECTION_EPOCH {
            for (sender, &sender_id) in NODE_IDS.iter().enumerate() {
                if world.seen_hbs & req_bit(ep, sender) != 0 && ep < st.epoch {
                    let mut probe = world.nodes[idx].clone();
                    let before_role = probe.state.role;
                    let before_epoch = probe.state.epoch;
                    let accepted = probe.on_heartbeat(ep, sender_id, world.clocks[idx]);
                    assert!(
                        !accepted,
                        "stale heartbeat {ep} accepted at epoch {before_epoch}"
                    );
                    assert_eq!(probe.state.role, before_role);
                    assert_eq!(probe.state.epoch, before_epoch);
                    counters.stale_heartbeat_rejected += 1;
                }
            }
        }

        // Probe stale vote replies on a clone: must never promote or regress epoch.
        for ep in 1..=MAX_ELECTION_EPOCH {
            if ep < st.epoch {
                for (voter, &voter_name) in VOTER_NAMES.iter().enumerate() {
                    for granted in [false, true] {
                        if world.seen_replies & reply_bit(ep, voter, idx, granted) != 0 {
                            let mut probe = world.nodes[idx].clone();
                            let reply = VoteReply {
                                epoch: ep,
                                granted,
                                voter: voter_name.to_owned(),
                            };
                            assert_eq!(probe.on_vote_reply(&reply, world.clocks[idx]), None);
                            assert_eq!(probe.state.epoch, st.epoch);
                            assert_eq!(probe.state.role, st.role);
                            counters.stale_reply_ignored += 1;
                        }
                    }
                }
            }
        }
    }

    // Probe stale witness vote requests on a clone: must always refuse.
    for ep in 1..=MAX_ELECTION_EPOCH {
        if ep < world.witness_epoch {
            for (cand, &cand_id) in NODE_IDS.iter().enumerate() {
                if world.seen_witness_reqs & req_bit(ep, cand) != 0 {
                    let mut witness_probe = world.witness.clone();
                    let rep = witness_probe.vote(&VoteRequest {
                        epoch: ep,
                        candidate: cand_id.to_owned(),
                        last_seq: 10,
                    });
                    assert!(!rep.granted);
                    assert_eq!(rep.epoch, world.witness_epoch);
                    counters.stale_req_refused_by_witness += 1;
                }
            }
        }
    }

    if world.leader_hist[0] == 1 {
        counters.epoch1_leader_a += 1;
    }
    if world.leader_hist[0] == 2 {
        counters.epoch1_leader_b += 1;
    }
    if world.leader_hist[0] != 0
        && world.leader_hist[1] != 0
        && world.leader_hist[0] != world.leader_hist[1]
    {
        counters.failover_to_epoch2 += 1;
    }
    if world.leader_hist[2] != 0 {
        counters.failover_to_epoch3 += 1;
    }
}

#[test]
fn ha_election_witness_cursor_exhaustive_bfs() -> Result<(), Box<dyn std::error::Error>> {
    // Standalone lagging-log refusal check on ElectionState::handle_vote.
    let mut voter = ElectionState::new("ctl-b", 3, LEASE_DURATION);
    let lagging = VoteRequest {
        epoch: 1,
        candidate: "ctl-a".to_owned(),
        last_seq: 9,
    };
    assert!(!voter.handle_vote(&lagging, 10).granted);

    let t0 = Instant::now();
    let initial = ElectionWorld::new(t0);
    let mut queue = VecDeque::new();
    let mut visited = BTreeSet::new();
    visited.insert(initial.key());
    queue.push_back(initial);

    let mut counters = ElectionCounters::default();
    let state_limit = 60_000_usize;

    while let Some(world) = queue.pop_front() {
        counters.states += 1;
        if counters.states > state_limit {
            return Err(format!(
                "election BFS exceeded {state_limit} states (queued={}, visited={})",
                queue.len(),
                visited.len()
            )
            .into());
        }
        check_election_invariants(&world, &mut counters);

        // 1. Election timeout starts an election up to MAX_ELECTION_EPOCH.
        //    Skip restarting a new election while this same node already has a request pending
        //    for its current epoch to prevent redundant un-delivered retry fan-out while still
        //    exploring competing elections and delayed cross-epoch messages.
        for idx in 0..2 {
            let st = &world.nodes[idx].state;
            let next_epoch = st.epoch + 1;
            let busy_with_own_req = st.epoch > 0
                && (world.pending_witness_reqs & req_bit(st.epoch, idx) != 0
                    || world.pending_peer_reqs & req_bit(st.epoch, idx) != 0);
            if st.role != HaRole::Leader && next_epoch <= MAX_ELECTION_EPOCH && !busy_with_own_req {
                let mut next = world.clone();
                next.clocks[idx] += ELECTION_TIMEOUT;
                let action = next.nodes[idx].tick(next.clocks[idx], 10);
                let Some(HaAction::BroadcastVote(req)) = action else {
                    return Err("expected BroadcastVote on election timeout".into());
                };
                let bit = req_bit(req.epoch, idx);
                next.voted_for[idx] = (idx + 1) as u8;
                next.votes_mask[idx] = 1_u8 << idx;
                next.pending_witness_reqs |= bit;
                next.seen_witness_reqs |= bit;
                next.pending_peer_reqs |= bit;
                next.seen_peer_reqs |= bit;
                next.prune_stale();
                if visited.insert(next.key()) {
                    queue.push_back(next);
                }
            }
        }

        // 2. Deliver queued vote request to witness arbiter.
        for ep in 1..=MAX_ELECTION_EPOCH {
            for (cand, &cand_id) in NODE_IDS.iter().enumerate() {
                let bit = req_bit(ep, cand);
                if world.pending_witness_reqs & bit == 0 {
                    continue;
                }
                let mut next = world.clone();
                next.pending_witness_reqs &= !bit;
                let req = VoteRequest {
                    epoch: ep,
                    candidate: cand_id.to_owned(),
                    last_seq: 10,
                };
                let reply = next.witness.vote(&req);
                assert_eq!(reply.voter, "witness");
                let slot = (ep - 1) as usize;
                let cand_tag = (cand + 1) as u8;
                let expected_granted = if ep < next.witness_epoch {
                    false
                } else if next.witness_votes[slot] != 0 {
                    next.witness_votes[slot] == cand_tag
                } else {
                    next.witness_epoch = ep;
                    next.witness_votes[slot] = cand_tag;
                    true
                };
                assert_eq!(reply.granted, expected_granted);
                if !reply.granted && ep == next.witness_epoch {
                    counters.split_vote_refused_by_witness += 1;
                }
                let rbit = reply_bit(reply.epoch, WITNESS_ID, cand, reply.granted);
                next.pending_replies |= rbit;
                next.seen_replies |= rbit;
                next.prune_stale();
                if visited.insert(next.key()) {
                    queue.push_back(next);
                }
            }
        }

        // 3. Deliver queued vote request to peer controller.
        for ep in 1..=MAX_ELECTION_EPOCH {
            for (cand, &cand_id) in NODE_IDS.iter().enumerate() {
                let bit = req_bit(ep, cand);
                if world.pending_peer_reqs & bit == 0 {
                    continue;
                }
                let peer = 1 - cand;
                let mut next = world.clone();
                next.pending_peer_reqs &= !bit;
                let req = VoteRequest {
                    epoch: ep,
                    candidate: cand_id.to_owned(),
                    last_seq: 10,
                };
                if ep > next.nodes[peer].state.epoch {
                    next.voted_for[peer] = 0;
                    next.votes_mask[peer] = 0;
                }
                let reply = next.nodes[peer].state.handle_vote(&req, 10);
                if reply.granted {
                    next.voted_for[peer] = (cand + 1) as u8;
                }
                let rbit = reply_bit(reply.epoch, peer, cand, reply.granted);
                next.pending_replies |= rbit;
                next.seen_replies |= rbit;
                next.prune_stale();
                if visited.insert(next.key()) {
                    queue.push_back(next);
                }
            }
        }

        // 4. Deliver queued vote reply to candidate (in arbitrary order).
        for ep in 1..=MAX_ELECTION_EPOCH {
            for (voter_id, &voter_name) in VOTER_NAMES.iter().enumerate() {
                for cand in 0..2_usize {
                    for granted in [false, true] {
                        let rbit = reply_bit(ep, voter_id, cand, granted);
                        if world.pending_replies & rbit == 0 {
                            continue;
                        }
                        let mut next = world.clone();
                        next.pending_replies &= !rbit;
                        let before_epoch = next.nodes[cand].state.epoch;
                        let before_role = next.nodes[cand].state.role;
                        let reply = VoteReply {
                            epoch: ep,
                            granted,
                            voter: voter_name.to_owned(),
                        };
                        let action = next.nodes[cand].on_vote_reply(&reply, next.clocks[cand]);
                        if ep > before_epoch {
                            next.voted_for[cand] = 0;
                            next.votes_mask[cand] = 0;
                            if before_role == HaRole::Leader {
                                counters.higher_epoch_stepdown += 1;
                            }
                        } else if ep == before_epoch && before_role == HaRole::Candidate && granted
                        {
                            next.votes_mask[cand] |= 1_u8 << voter_id;
                        }
                        if let Some(HaAction::BecameLeader { epoch }) = action {
                            assert_eq!(epoch, next.nodes[cand].state.epoch);
                            next.record_leader(epoch, cand);
                        }
                        next.prune_stale();
                        if visited.insert(next.key()) {
                            queue.push_back(next);
                        }
                    }
                }
            }
        }

        // 5. Leader broadcasts heartbeat or loses its lease.
        for idx in 0..2 {
            if world.nodes[idx].state.role == HaRole::Leader {
                let ep = world.nodes[idx].state.epoch;
                let hbit = req_bit(ep, idx);
                if world.seen_hbs & hbit == 0 {
                    let mut next = world.clone();
                    next.clocks[idx] += HEARTBEAT_EVERY;
                    let action = next.nodes[idx].tick(next.clocks[idx], 10);
                    assert_eq!(
                        action,
                        Some(HaAction::BroadcastHeartbeat {
                            epoch: ep,
                            leader: NODE_IDS[idx].to_owned(),
                        })
                    );
                    next.pending_hbs |= hbit;
                    next.seen_hbs |= hbit;
                    next.prune_stale();
                    if visited.insert(next.key()) {
                        queue.push_back(next);
                    }
                }

                let mut expired = world.clone();
                expired.clocks[idx] += LEASE_DURATION;
                assert_eq!(
                    expired.nodes[idx].tick(expired.clocks[idx], 10),
                    Some(HaAction::SteppedDown { epoch: ep })
                );
                expired.votes_mask[idx] = 0;
                counters.lease_expiry_stepdown += 1;
                expired.prune_stale();
                if visited.insert(expired.key()) {
                    queue.push_back(expired);
                }
            }
        }

        // 6. Deliver queued heartbeat to the other controller.
        for ep in 1..=MAX_ELECTION_EPOCH {
            for (leader, &leader_id) in NODE_IDS.iter().enumerate() {
                let hbit = req_bit(ep, leader);
                if world.pending_hbs & hbit == 0 {
                    continue;
                }
                let target = 1 - leader;
                let mut next = world.clone();
                next.pending_hbs &= !hbit;
                let before_epoch = next.nodes[target].state.epoch;
                let before_role = next.nodes[target].state.role;
                let accepted = next.nodes[target].on_heartbeat(ep, leader_id, next.clocks[target]);
                if ep < before_epoch {
                    assert!(!accepted);
                } else if accepted && ep > before_epoch {
                    next.voted_for[target] = 0;
                    next.votes_mask[target] = 0;
                    if before_role == HaRole::Leader {
                        counters.higher_epoch_stepdown += 1;
                    }
                }
                next.prune_stale();
                if visited.insert(next.key()) {
                    queue.push_back(next);
                }
            }
        }
    }

    assert!(counters.states > 500);
    assert!(counters.epoch1_leader_a > 0);
    assert!(counters.epoch1_leader_b > 0);
    assert!(counters.failover_to_epoch2 > 0);
    assert!(counters.failover_to_epoch3 > 0);
    assert!(counters.split_vote_refused_by_witness > 0);
    assert!(counters.stale_req_refused_by_witness > 0);
    assert!(counters.stale_heartbeat_rejected > 0);
    assert!(counters.stale_reply_ignored > 0);
    assert!(counters.lease_expiry_stepdown > 0);
    assert!(counters.stale_envelope_rejected > 0);
    assert!(counters.higher_epoch_stepdown > 0);
    eprintln!(
        "BFS ha_election: states={} ep2_failover={} ep3_failover={} witness_refused={} \
         stale_req_refused={} stale_hb_rej={} lease_stepdown={}",
        counters.states,
        counters.failover_to_epoch2,
        counters.failover_to_epoch3,
        counters.split_vote_refused_by_witness,
        counters.stale_req_refused_by_witness,
        counters.stale_heartbeat_rejected,
        counters.lease_expiry_stepdown
    );
    Ok(())
}

#[test]
fn quorum_tracker_and_truncation_floor_exhaustive_bfs() {
    let voters = ["ctl-a", "ctl-b", "ctl-c"];
    let initial = ([None::<u64>; 3], 0_u64);
    let mut queue = VecDeque::new();
    let mut visited = BTreeSet::new();
    visited.insert(initial);
    queue.push_back(initial);

    let mut reachable = 0_usize;
    let mut saw_lagging_floor = 0_usize;
    let mut saw_full_catchup = 0_usize;
    let mut saw_commit_advance = 0_usize;

    while let Some((acks, snap_seq)) = queue.pop_front() {
        reachable += 1;
        let mut tracker = QuorumTracker::new(3);
        tracker.note_snapshot(snap_seq);
        let mut recorded_vals = Vec::new();
        for (idx, maybe_ack) in acks.iter().enumerate() {
            if let Some(seq) = *maybe_ack {
                tracker.record_ack(voters[idx], seq);
                recorded_vals.push(seq);
            }
        }

        let floor = tracker.truncation_floor();
        assert!(floor <= snap_seq);
        for &ack in &recorded_vals {
            assert!(
                floor <= ack,
                "truncation_floor {floor} exceeded standby ack {ack}"
            );
        }
        let expected_floor = recorded_vals
            .iter()
            .copied()
            .min()
            .unwrap_or(0)
            .min(snap_seq);
        assert_eq!(floor, expected_floor);
        if floor < snap_seq && !recorded_vals.is_empty() {
            saw_lagging_floor += 1;
        }
        if recorded_vals.len() == 3 && floor == snap_seq && snap_seq > 0 {
            saw_full_catchup += 1;
        }

        let committed = tracker.committed_seq();
        if committed > 0 {
            let matching = recorded_vals.iter().filter(|&&s| s >= committed).count();
            assert!(matching >= 2, "committed {committed} lacked majority");
        }

        // Regressing an ack must never lower committed_seq or truncation_floor.
        for (idx, maybe_ack) in acks.iter().enumerate() {
            if let Some(seq) = *maybe_ack
                && seq > 0
            {
                let mut regressed = tracker.clone();
                regressed.record_ack(voters[idx], seq - 1);
                assert_eq!(regressed.committed_seq(), committed);
                assert_eq!(regressed.truncation_floor(), floor);
            }
        }

        for idx in 0..3 {
            let start = acks[idx].map_or(0, |s| s + 1);
            for next_seq in start..=3 {
                let mut next_acks = acks;
                next_acks[idx] = Some(next_seq);
                let mut next_tracker = tracker.clone();
                next_tracker.record_ack(voters[idx], next_seq);
                assert!(next_tracker.committed_seq() >= committed);
                if next_tracker.committed_seq() > committed {
                    saw_commit_advance += 1;
                }
                if visited.insert((next_acks, snap_seq)) {
                    queue.push_back((next_acks, snap_seq));
                }
            }
        }
        for next_snap in (snap_seq + 1)..=3 {
            if visited.insert((acks, next_snap)) {
                queue.push_back((acks, next_snap));
            }
        }
    }

    // All envelopes round-trip and reject bit flips.
    for ep in 1..=3_u64 {
        let env = HaWalEnvelope {
            epoch: ep,
            term_index: 1,
            seq: ep,
            payload: vec![ep as u8; 12],
        };
        let mut wire = env.encode();
        assert_eq!(HaWalEnvelope::decode(&wire), Ok(env));
        if let Some(last) = wire.last_mut() {
            *last ^= 0x04;
        }
        assert_eq!(HaWalEnvelope::decode(&wire), Err(HaWalError::BadChecksum));
        assert_eq!(
            HaWalEnvelope::decode(&wire[..8]),
            Err(HaWalError::Truncated)
        );
    }

    assert_eq!(reachable, 500);
    assert!(saw_lagging_floor > 0);
    assert!(saw_full_catchup > 0);
    assert!(saw_commit_advance > 0);
    eprintln!(
        "BFS quorum_tracker: states={reachable} lagging_floor={saw_lagging_floor} \
         full_catchup={saw_full_catchup} commit_advance={saw_commit_advance}"
    );
}

fn state_with_job_ids(ids: &[u32]) -> Result<State, Box<dyn std::error::Error>> {
    let mut state = State::default();
    state.apply(&Event::Named(NameKind::Partition, vec!["batch".to_owned()]))?;
    let spec = Arc::new(JobSpec {
        name: "replica-check".to_owned(),
        ..JobSpec::default()
    });
    for &id in ids {
        state.apply(&Event::Submitted {
            first: JobId(id),
            spec: Arc::clone(&spec),
            tasks: vec![id],
            parts: vec![PartIdx(0)],
            limit: Span::from_mins(5),
            priority: 1_000,
            at: Time::from_secs(100),
        })?;
    }
    Ok(state)
}

fn collect_permutations(buf: &mut [u64], start: usize, out: &mut Vec<Vec<u64>>) {
    if start == buf.len() {
        out.push(buf.to_vec());
        return;
    }
    for idx in start..buf.len() {
        buf.swap(start, idx);
        collect_permutations(buf, start + 1, out);
        buf.swap(start, idx);
    }
}

#[test]
fn read_replica_all_permutations_and_non_canonical() -> Result<(), Box<dyn std::error::Error>> {
    let mut snapshots = Vec::with_capacity(5);
    for count in 1..=5_u32 {
        let ids: Vec<u32> = (1..=count).collect();
        snapshots.push(Arc::new(state_with_job_ids(&ids)?));
    }

    let mut perms = Vec::new();
    let mut seqs = [1_u64, 2, 3, 4, 5];
    collect_permutations(&mut seqs, 0, &mut perms);
    assert_eq!(perms.len(), 120);

    for perm in perms {
        let mut replica = ReadReplica::default();
        assert_eq!(replica.job_count(0), Err(ReplicaError::NotReady));
        let mut served = 0_u64;
        let mut rejected = 1_u64;
        let mut high = 0_u64;

        for seq in perm {
            let expected_accept = seq > high;
            assert_eq!(
                replica.publish(seq, Arc::clone(&snapshots[(seq - 1) as usize])),
                expected_accept
            );
            high = high.max(seq);
            assert_eq!(replica.seq(), Some(high));

            for min_seq in 0..=6_u64 {
                if min_seq <= high {
                    assert_eq!(replica.job_count(min_seq), Ok((high, high as usize)));
                    assert_eq!(
                        replica.has_job(min_seq, JobId(high as u32)),
                        Ok((high, true))
                    );
                    assert_eq!(
                        replica.has_job(min_seq, JobId(high as u32 + 1)),
                        Ok((high, false))
                    );
                    served += 3;
                } else {
                    assert_eq!(
                        replica.job_count(min_seq),
                        Err(ReplicaError::Stale {
                            min_seq,
                            have_seq: high,
                        })
                    );
                    rejected += 1;
                }
            }
        }
        assert_eq!(replica.stats(), (served, rejected));
    }

    // Non-canonical pre-populated snapshot at seq=100 stepped 5 times without re-encoding.
    let mut replica = ReadReplica::default();
    let non_canon = Arc::new(state_with_job_ids(&[7, 42])?);
    let smaller = Arc::new(state_with_job_ids(&[1])?);
    let advanced = Arc::new(state_with_job_ids(&[7, 42, 99])?);
    assert!(replica.publish(100, non_canon));
    assert!(!replica.publish(50, Arc::clone(&smaller)));
    assert_eq!(
        replica.job_count(101),
        Err(ReplicaError::Stale {
            min_seq: 101,
            have_seq: 100,
        })
    );
    assert_eq!(replica.has_job(100, JobId(42)), Ok((100, true)));
    assert!(!replica.publish(100, smaller));
    assert!(replica.publish(105, advanced));
    assert_eq!(replica.job_count(101)?, (105, 3));
    Ok(())
}

#[test]
fn redirect_tracker_exhaustive_bfs_and_max_hops() -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(DEFAULT_MAX_HOPS, 5);
    let addrs = ["ctl-0", "ctl-1", "ctl-2", "ctl-3"];
    let mut reachable_traces = 0_usize;

    for max_hops in 1..=3_usize {
        let init_tracker = RedirectTracker::new(addrs[0], max_hops);
        let init_visited = BTreeSet::from([0_u8]);
        let mut queue = VecDeque::new();
        queue.push_back((init_tracker, 0_u64, init_visited, Duration::ZERO));

        while let Some((tracker, obs_epoch, seen, prev_delay)) = queue.pop_front() {
            reachable_traces += 1;
            assert!(tracker.hops() <= max_hops);

            // Empty and whitespace targets always fail closed.
            for empty in ["", "   "] {
                let mut probe = tracker.clone();
                assert_eq!(
                    probe.follow(&Redirect {
                        epoch: obs_epoch,
                        leader_addr: empty.to_owned(),
                    }),
                    Err(RedirectError::EmptyTarget)
                );
                assert_eq!(probe.hops(), tracker.hops());
            }

            for (addr_idx, &addr) in addrs.iter().enumerate() {
                for epoch in 0..=2_u64 {
                    let mut next = tracker.clone();
                    let res = next.follow(&Redirect {
                        epoch,
                        leader_addr: addr.to_owned(),
                    });
                    if epoch < obs_epoch {
                        assert_eq!(
                            res,
                            Err(RedirectError::StaleEpoch {
                                got: epoch,
                                observed: obs_epoch,
                            })
                        );
                    } else if seen.contains(&(addr_idx as u8)) {
                        assert_eq!(res, Err(RedirectError::LoopDetected(addr.to_owned())));
                    } else if tracker.hops() >= max_hops {
                        assert_eq!(res, Err(RedirectError::TooManyHops(max_hops)));
                    } else {
                        let delay = res?;
                        assert!(delay >= prev_delay);
                        assert!(delay <= Duration::from_secs(1));
                        assert_eq!(next.hops(), tracker.hops() + 1);
                        let mut next_seen = seen.clone();
                        next_seen.insert(addr_idx as u8);
                        queue.push_back((next, epoch, next_seen, delay));
                    }
                }
            }
        }
    }

    // Verify full DEFAULT_MAX_HOPS=5 backoff progression and rejection on hop 6.
    let mut tracker = RedirectTracker::new("ctl-0", DEFAULT_MAX_HOPS);
    let expected_ms = [25_u64, 50, 100, 200, 400];
    for (idx, ms) in expected_ms.iter().enumerate() {
        let delay = tracker.follow(&Redirect {
            epoch: (idx + 1) as u64,
            leader_addr: format!("ctl-{}", idx + 1),
        })?;
        assert_eq!(delay, Duration::from_millis(*ms));
    }
    assert_eq!(
        tracker.follow(&Redirect {
            epoch: 6,
            leader_addr: "ctl-6".to_owned(),
        }),
        Err(RedirectError::TooManyHops(DEFAULT_MAX_HOPS))
    );
    eprintln!("BFS redirect_tracker: explored_states={reachable_traces}");
    Ok(())
}

struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    const fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

fn check_bounded_wire_encoding<T: serde::Serialize>(
    msg: &T,
    prefix: &[u8],
    exhaustive_bounds: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let raw = to_vec(msg)?;
    let mut raw_via_append = prefix.to_vec();
    encode_raw(msg, &mut raw_via_append)?;
    assert_eq!(&raw_via_append[..prefix.len()], prefix);
    assert_eq!(&raw_via_append[prefix.len()..], raw.as_slice());

    let mut framed = Vec::new();
    encode(msg, &mut framed);
    let len_header = u32::try_from(raw.len())?.to_le_bytes();
    assert_eq!(&framed[..4], &len_header);
    assert_eq!(&framed[4..], raw.as_slice());

    // Exact bound and slack bound succeed and append identical bytes.
    for most in [raw.len(), raw.len().saturating_add(7)] {
        let mut buf = prefix.to_vec();
        encode_raw_within(msg, &mut buf, most)?;
        assert_eq!(&buf[..prefix.len()], prefix);
        assert_eq!(&buf[prefix.len()..], raw.as_slice());

        let mut framed_buf = prefix.to_vec();
        assert!(encode_within(msg, &mut framed_buf, most));
        assert_eq!(&framed_buf[..prefix.len()], prefix);
        assert_eq!(&framed_buf[prefix.len()..], framed.as_slice());
    }

    // Any bound strictly smaller than raw.len() fails and preserves prefix byte-for-byte.
    let short_bounds: Vec<usize> = if exhaustive_bounds {
        (0..raw.len()).collect()
    } else if raw.is_empty() {
        Vec::new()
    } else {
        vec![0, 1, raw.len() / 2, raw.len() - 1]
    };
    for most in short_bounds {
        let mut buf = prefix.to_vec();
        assert_eq!(
            encode_raw_within(msg, &mut buf, most),
            Err(WireError::TooLong(most))
        );
        assert_eq!(buf.as_slice(), prefix);

        let mut framed_buf = prefix.to_vec();
        assert!(!encode_within(msg, &mut framed_buf, most));
        assert_eq!(framed_buf.as_slice(), prefix);
    }
    Ok(())
}

#[test]
fn wire_encode_raw_within_prefix_safety_and_ha_rpc() -> Result<(), Box<dyn std::error::Error>> {
    let prefix = b"\xDE\xAD\xBE\xEFpurr-prefix";

    // Canonical postcard wire layout verification (LEB128 varint + length-prefixed UTF-8/bytes).
    let simple = (0x01_u32, "hi".to_owned(), vec![0xAA_u8, 0xBB_u8]);
    assert_eq!(
        to_vec(&simple)?,
        vec![0x01, 0x02, b'h', b'i', 0x02, 0xAA, 0xBB]
    );
    let varint = (128_u32, String::new(), Vec::<u8>::new());
    assert_eq!(to_vec(&varint)?, vec![0x80, 0x01, 0x00, 0x00]);

    check_bounded_wire_encoding(
        &Hello {
            protocol: 4,
            role: Role::Client,
        },
        prefix,
        true,
    )?;
    check_bounded_wire_encoding(&ControlOperation::Reconfigure, prefix, true)?;
    check_bounded_wire_encoding(
        &HaRpc::AppendAck {
            epoch: 3,
            follower: "ctl-b".to_owned(),
            matched_seq: 42,
            success: true,
        },
        prefix,
        true,
    )?;
    check_bounded_wire_encoding(
        &HaRpc::AppendEntries {
            epoch: 2,
            term_index: 9,
            seq: 100,
            leader_commit: 98,
            payload: vec![0x55_u8; 4_096],
        },
        prefix,
        false,
    )?;
    for size in [0_usize, 1, 127, 128, 255, 256] {
        let payload = (size as u32, "payload".to_owned(), vec![0x42_u8; size]);
        check_bounded_wire_encoding(&payload, prefix, size <= 128)?;
    }

    // 500 deterministic pseudo-random payloads checking prefix preservation and exact bytes.
    let mut rng = SplitMix64::new(0x00C0_FFEE_5EED_2026);
    for case_idx in 0..500_u32 {
        let len = (rng.next_u64() as usize) % 257;
        let bytes: Vec<u8> = (0..len).map(|_| rng.next_u64() as u8).collect();
        let msg = (case_idx, bytes);
        check_bounded_wire_encoding(&msg, prefix, len <= 32)?;
    }

    // Authenticated HA RPC frame negative checks.
    let key = b"ha-conformance-secret-0123456789";
    let snapshot = HaRpc::InstallSnapshot {
        epoch: 3,
        snapshot_seq: 77,
        offset: 0,
        done: true,
        data: vec![0xCC_u8; 64],
    };
    let mut frame = Vec::new();
    encode_frame(&snapshot, key, &mut frame)?;
    assert_eq!(decode_frame(&frame, key), Ok(snapshot));
    assert_eq!(
        decode_frame(&frame, b"wrong-secret"),
        Err(HaRpcError::Unauthorized)
    );
    let mut bad_magic = frame.clone();
    bad_magic[0] ^= 0x01;
    assert_eq!(decode_frame(&bad_magic, key), Err(HaRpcError::BadMagic));
    assert_eq!(decode_frame(&frame[..12], key), Err(HaRpcError::Truncated));
    let oversized = HaRpc::InstallSnapshot {
        epoch: 3,
        snapshot_seq: 77,
        offset: 0,
        done: true,
        data: vec![0_u8; MAX_SNAPSHOT_CHUNK + 1],
    };
    assert!(matches!(
        encode_frame(&oversized, key, &mut frame),
        Err(HaRpcError::TooLarge(_))
    ));
    Ok(())
}
