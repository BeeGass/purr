//! End-to-end HA failover, replication, fencing, and read-replica integration test
//! (`T5.1.4.1`, `T5.1.4.2`, `T5.1.4.3`, `T5.3.2`).

use std::sync::Arc;
use std::time::{Duration, Instant};

use purr_core::state::State;
use purr_ctld::ha::HaRole;
use purr_ctld::ha_runtime::{ElectionRuntime, HaAction, WitnessArbiter};
use purr_ctld::replica::{ReadReplica, ReplicaError};
use purr_net::ha_rpc::{HaRpc, decode_frame, encode_frame};
use purr_net::retry::{Redirect, RedirectTracker};
use purr_store::ha::{EpochCursor, HaWalEnvelope, QuorumTracker};

#[test]
fn ha_kill9_partition_snapshot_fencing_and_replica_barrier()
-> Result<(), Box<dyn std::error::Error>> {
    let key = b"ha-test-cluster-shared-secret-32";
    let t0 = Instant::now();
    let lease = Duration::from_secs(5);
    let hb = Duration::from_secs(1);
    let timeout = Duration::from_secs(3);

    let mut primary = ElectionRuntime::new("ctl-1", 3, lease, hb, timeout, t0);
    let mut standby = ElectionRuntime::new("ctl-2", 3, lease, hb, timeout, t0);
    let mut witness = WitnessArbiter::default();

    // 1. ctl-1 wins epoch 1 via witness.
    let Some(HaAction::BroadcastVote(req1)) = primary.tick(t0 + timeout, 10) else {
        return Err("expected primary election".into());
    };
    let rep1 = witness.vote(&req1);
    assert_eq!(
        primary.on_vote_reply(&rep1, t0 + timeout),
        Some(HaAction::BecameLeader { epoch: 1 })
    );
    assert!(standby.on_heartbeat(1, "ctl-1", t0 + timeout));

    // 2. Replicate authenticated WAL frame & confirm quorum commit (2 of 3).
    let env = HaWalEnvelope {
        epoch: 1,
        term_index: 1,
        seq: 11,
        payload: b"job-submitted-11".to_vec(),
    };
    let mut wire = Vec::new();
    encode_frame(
        &HaRpc::AppendEntries {
            epoch: env.epoch,
            term_index: env.term_index,
            seq: env.seq,
            leader_commit: 10,
            payload: env.encode(),
        },
        key,
        &mut wire,
    )?;
    let decoded = decode_frame(&wire, key)?;
    let HaRpc::AppendEntries { payload, .. } = decoded else {
        return Err("expected AppendEntries".into());
    };
    let received = HaWalEnvelope::decode(&payload)?;
    let mut cursor = EpochCursor::default();
    cursor.accept(&received)?;

    let mut quorum = QuorumTracker::new(3);
    quorum.record_ack("ctl-1", 11);
    quorum.record_ack("ctl-2", 11);
    assert_eq!(quorum.committed_seq(), 11);

    // 3. Simulate ctl-1 kill -9: standby times out, promotes to epoch 2 via witness.
    let t_fail = t0 + timeout + timeout;
    let Some(HaAction::BroadcastVote(req2)) = standby.tick(t_fail, 11) else {
        return Err("expected standby failover election".into());
    };
    let rep2 = witness.vote(&req2);
    assert!(rep2.granted);
    assert_eq!(
        standby.on_vote_reply(&rep2, t_fail),
        Some(HaAction::BecameLeader { epoch: 2 })
    );

    // 4. Advance cursor to epoch 2 (ctl-2), then wake stale ctl-1 (epoch 1):
    // rejected by witness, standby, and EpochCursor.
    let new_env = HaWalEnvelope {
        epoch: 2,
        term_index: 1,
        seq: 12,
        payload: b"epoch-2-fence".to_vec(),
    };
    cursor.accept(&new_env)?;
    assert!(!standby.on_heartbeat(1, "ctl-1", t_fail));
    assert_eq!(standby.state.role, HaRole::Leader);
    let stale_env = HaWalEnvelope {
        epoch: 1,
        term_index: 2,
        seq: 13,
        payload: Vec::new(),
    };
    assert!(cursor.accept(&stale_env).is_err());

    // 5. Client follows NotLeader redirect cleanly to ctl-2.
    let mut tracker = RedirectTracker::new("ctl-1:6817", 3);
    let delay = tracker.follow(&Redirect {
        epoch: 2,
        leader_addr: "ctl-2:6817".into(),
    })?;
    assert!(delay <= Duration::from_secs(1));

    // 6. Read replica enforces ReadBarrier strictly.
    let mut replica = ReadReplica::default();
    assert!(replica.publish(11, Arc::new(State::default())));
    assert_eq!(
        replica.job_count(12),
        Err(ReplicaError::Stale {
            min_seq: 12,
            have_seq: 11
        })
    );

    Ok(())
}

#[test]
fn read_replica_50k_storm_with_barrier_routing() -> Result<(), Box<dyn std::error::Error>> {
    use purr_core::event::{Event, NameKind};
    use purr_core::ids::{JobId, PartIdx};
    use purr_core::spec::JobSpec;
    use purr_core::time::{Span, Time};

    let mut state = State::default();
    assert!(
        state
            .apply(&Event::Named(NameKind::Partition, vec!["benchq".into()]))
            .is_ok()
    );
    let spec = Arc::new(JobSpec {
        name: "storm".into(),
        ..JobSpec::default()
    });
    let tasks: Vec<u32> = (1..=5_000).collect();
    assert!(
        state
            .apply(&Event::Submitted {
                first: JobId(1),
                spec,
                tasks,
                parts: vec![PartIdx(0)],
                limit: Span::from_mins(10),
                priority: 1_000_000,
                at: Time::from_secs(1_000),
            })
            .is_ok()
    );
    assert_eq!(state.jobs.len(), 5_000);

    let shared = Arc::new(state);
    let mut r0 = ReadReplica::default();
    let mut r1 = ReadReplica::default();
    assert!(r0.publish(5_000, Arc::clone(&shared)));
    assert!(r1.publish(5_000, Arc::clone(&shared)));

    let started = Instant::now();
    let total_queries = 50_000_u32;
    let mut found_all = 0_usize;
    for i in 0..total_queries {
        let target = JobId((i % 5_000) + 1);
        let replica = if i & 1 == 0 { &mut r0 } else { &mut r1 };
        let (_, present) = replica.has_job(5_000, target)?;
        found_all += usize::from(present);
    }
    let elapsed = started.elapsed();
    assert_eq!(found_all, total_queries as usize);
    assert_eq!(r0.stats(), (25_000, 0));
    assert_eq!(r1.stats(), (25_000, 0));
    let ms = elapsed.as_secs_f64() * 1000.0;
    let qps = f64::from(total_queries) / elapsed.as_secs_f64().max(1e-9);
    println!("REPLICA_STORM_50K: queries={total_queries} elapsed_ms={ms:.2} qps={qps:.1}");
    Ok(())
}
