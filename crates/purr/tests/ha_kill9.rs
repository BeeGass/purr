//! HA primary `kill -9` / sudden-loss failover, zero lost committed jobs, and client redirect
//! integration test (`T5.1.4.1`).

#![cfg(target_os = "linux")]

use std::time::{Duration, Instant};

use purr_ctld::ha::{EpochCursor, HaRole, HaWalEnvelope, QuorumTracker};
use purr_ctld::ha_runtime::{ElectionRuntime, HaAction, WitnessArbiter};
use purr_net::ha_rpc::{HaRpc, decode_frame, encode_frame};
use purr_net::retry::{Redirect, RedirectTracker};

#[test]
fn primary_kill9_promotes_standby_without_losing_quorum_committed_jobs()
-> Result<(), Box<dyn std::error::Error>> {
    let key = b"purr-ha-kill9-shared-cluster-key";
    let t0 = Instant::now();
    let lease = Duration::from_secs(5);
    let hb = Duration::from_secs(1);
    let timeout = Duration::from_secs(3);

    let mut primary = ElectionRuntime::new("ctl-primary", 3, lease, hb, timeout, t0);
    let mut standby = ElectionRuntime::new("ctl-standby", 3, lease, hb, timeout, t0);
    let mut witness = WitnessArbiter::default();

    // Primary wins epoch 1 with witness vote.
    let Some(HaAction::BroadcastVote(v1)) = primary.tick(t0 + timeout, 0) else {
        return Err("expected primary election".into());
    };
    let r1 = witness.vote(&v1);
    assert_eq!(
        primary.on_vote_reply(&r1, t0 + timeout),
        Some(HaAction::BecameLeader { epoch: 1 })
    );
    assert!(standby.on_heartbeat(1, "ctl-primary", t0 + timeout));

    // Replicate 10 committed job submissions across authenticated AppendEntries frames.
    let mut standby_cursor = EpochCursor::default();
    let mut quorum = QuorumTracker::new(3);
    let mut wire = Vec::new();
    for seq in 1_u64..=10 {
        let env = HaWalEnvelope {
            epoch: 1,
            term_index: seq,
            seq,
            payload: format!("submit-job-{seq}").into_bytes(),
        };
        encode_frame(
            &HaRpc::AppendEntries {
                epoch: 1,
                term_index: seq,
                seq,
                leader_commit: seq - 1,
                payload: env.encode(),
            },
            key,
            &mut wire,
        )?;
        let HaRpc::AppendEntries { payload, .. } = decode_frame(&wire, key)? else {
            return Err("expected AppendEntries".into());
        };
        let decoded = HaWalEnvelope::decode(&payload)?;
        standby_cursor.accept(&decoded)?;
        quorum.record_ack("ctl-primary", seq);
        quorum.record_ack("ctl-standby", seq);
    }
    assert_eq!(quorum.committed_seq(), 10);

    // Primary vanishes abruptly (kill -9): standby detects heartbeat timeout and wins epoch 2.
    let t_failover = t0 + timeout + timeout;
    let Some(HaAction::BroadcastVote(v2)) = standby.tick(t_failover, 10) else {
        return Err("expected standby failover vote".into());
    };
    let r2 = witness.vote(&v2);
    assert!(r2.granted);
    assert_eq!(
        standby.on_vote_reply(&r2, t_failover),
        Some(HaAction::BecameLeader { epoch: 2 })
    );
    assert_eq!(standby.state.role, HaRole::Leader);

    // Client follows NotLeader redirect to promoted standby within hop & delay bounds.
    let mut retry = RedirectTracker::new("ctl-primary:6817", 3);
    let backoff = retry.follow(&Redirect {
        epoch: 2,
        leader_addr: "ctl-standby:6817".into(),
    })?;
    assert!(backoff <= Duration::from_secs(1));
    Ok(())
}
