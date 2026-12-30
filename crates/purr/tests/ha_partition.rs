//! HA asymmetric network partition, witness split-brain refusal, and snapshot catch-up
//! integration test (`T5.1.4.2`).

#![cfg(target_os = "linux")]

use std::time::{Duration, Instant};

use purr_ctld::ha::{HaRole, QuorumTracker, VoteRequest};
use purr_ctld::ha_runtime::{ElectionRuntime, HaAction, WitnessArbiter};
use purr_net::ha_rpc::{HaRpc, decode_frame, encode_frame};

#[test]
fn partition_prevents_dual_leaders_and_recovers_lagging_standby_via_snapshot()
-> Result<(), Box<dyn std::error::Error>> {
    let key = b"purr-ha-partition-cluster-secret";
    let t0 = Instant::now();
    let lease = Duration::from_secs(5);
    let hb = Duration::from_secs(1);
    let timeout = Duration::from_secs(3);

    let mut a = ElectionRuntime::new("ctl-a", 3, lease, hb, timeout, t0);
    let mut b = ElectionRuntime::new("ctl-b", 3, lease, hb, timeout, t0);
    let mut witness = WitnessArbiter::default();

    // Both partitions attempt epoch-1 election simultaneously: witness grants strictly one vote.
    let Some(HaAction::BroadcastVote(req_a)) = a.tick(t0 + timeout, 50) else {
        return Err("expected a election".into());
    };
    let rep_a = witness.vote(&req_a);
    assert!(rep_a.granted);
    assert_eq!(
        a.on_vote_reply(&rep_a, t0 + timeout),
        Some(HaAction::BecameLeader { epoch: 1 })
    );

    let rep_b = witness.vote(&VoteRequest {
        epoch: 1,
        candidate: "ctl-b".into(),
        last_seq: 50,
    });
    assert!(!rep_b.granted);
    assert_eq!(b.on_vote_reply(&rep_b, t0 + timeout), None);
    assert_ne!(b.state.role, HaRole::Leader);

    // Partition isolates ctl-a from both ctl-b and witness: lease expires -> ctl-a steps down.
    assert_eq!(
        a.tick(t0 + timeout + lease, 50),
        Some(HaAction::SteppedDown { epoch: 1 })
    );
    assert_eq!(a.state.role, HaRole::Standby);

    // Lagging standby catches up via authenticated InstallSnapshot chunk; truncation floor holds.
    let mut quorum = QuorumTracker::new(3);
    quorum.note_snapshot(100);
    quorum.record_ack("ctl-a", 120);
    quorum.record_ack("ctl-b", 85);
    assert_eq!(quorum.truncation_floor(), 85);

    let mut frame = Vec::new();
    encode_frame(
        &HaRpc::InstallSnapshot {
            epoch: 2,
            snapshot_seq: 100,
            offset: 0,
            done: true,
            data: vec![0xAB; 512],
        },
        key,
        &mut frame,
    )?;
    let HaRpc::InstallSnapshot {
        snapshot_seq, done, ..
    } = decode_frame(&frame, key)?
    else {
        return Err("expected InstallSnapshot".into());
    };
    assert!(done);
    quorum.record_ack("ctl-b", snapshot_seq);
    assert_eq!(quorum.truncation_floor(), 100);
    Ok(())
}
