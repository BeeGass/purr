//! End-to-end live TCP 3-node HA failover, causal replica read, and epoch fencing test.

#![cfg(target_os = "linux")]

use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use purr_cli::read_route::{HaClientPool, PoolError};
use purr_ctld::ha::{
    ClientHaResponse, HaNodeConfig, HaReplicaNode, HaRole, HaSocketHandle, PeerEndpoint,
    service::{ERR_UNAUTHORIZED, HaPromotionPolicy, decode_client_response},
};
use purr_net::ha_rpc::{HA_RPC_MAGIC, HaRpc, encode_frame};
use purr_node::LeaderFence;
use tempfile::tempdir;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn spawn_three_node_cluster(
    key: &[u8],
) -> io::Result<(HaSocketHandle, HaSocketHandle, HaSocketHandle)> {
    let l1 = TcpListener::bind("127.0.0.1:0")?;
    let l2 = TcpListener::bind("127.0.0.1:0")?;
    let l3 = TcpListener::bind("127.0.0.1:0")?;
    let a1 = l1.local_addr()?.to_string();
    let a2 = l2.local_addr()?.to_string();
    let a3 = l3.local_addr()?.to_string();

    let c1 = HaReplicaNode::start_with_listener(
        HaNodeConfig {
            id: "c1".into(),
            bind_addr: a1.clone(),
            peers: vec![
                PeerEndpoint {
                    id: "c2".into(),
                    addr: a2.clone(),
                },
                PeerEndpoint {
                    id: "c3".into(),
                    addr: a3.clone(),
                },
            ],
            mac_key: key.to_vec(),
            lease_ms: 5_000,
            heartbeat_ms: 100,
            read_wait_ms: 300,
            initial_leader: true,
            promotion_policy: HaPromotionPolicy::FollowerOnly,
            total_voters: 3,
        },
        l1,
    )?;
    let c2 = HaReplicaNode::start_with_listener(
        HaNodeConfig {
            id: "c2".into(),
            bind_addr: a2.clone(),
            peers: vec![
                PeerEndpoint {
                    id: "c1".into(),
                    addr: a1.clone(),
                },
                PeerEndpoint {
                    id: "c3".into(),
                    addr: a3.clone(),
                },
            ],
            mac_key: key.to_vec(),
            lease_ms: 5_000,
            heartbeat_ms: 100,
            read_wait_ms: 300,
            initial_leader: false,
            promotion_policy: HaPromotionPolicy::Manual,
            total_voters: 3,
        },
        l2,
    )?;
    let c3 = HaReplicaNode::start_with_listener(
        HaNodeConfig {
            id: "c3".into(),
            bind_addr: a3,
            peers: vec![
                PeerEndpoint {
                    id: "c1".into(),
                    addr: a1,
                },
                PeerEndpoint {
                    id: "c2".into(),
                    addr: a2,
                },
            ],
            mac_key: key.to_vec(),
            lease_ms: 5_000,
            heartbeat_ms: 100,
            read_wait_ms: 300,
            initial_leader: false,
            promotion_policy: HaPromotionPolicy::FollowerOnly,
            total_voters: 3,
        },
        l3,
    )?;
    Ok((c1, c2, c3))
}

fn send_raw_peer_frame(addr: &str, frame: &[u8]) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let mut stream = TcpStream::connect_timeout(&addr.parse()?, Duration::from_secs(1))?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    stream.write_all(frame)?;
    stream.flush()?;

    let mut head = [0_u8; 8];
    stream.read_exact(&mut head)?;
    let len_bytes: [u8; 4] = head[4..8].try_into()?;
    let body_len = u32::from_le_bytes(len_bytes) as usize;
    let header_len: usize = if head[..4] == HA_RPC_MAGIC { 40 } else { 8 };
    let total = header_len
        .checked_add(body_len)
        .ok_or("frame length overflow")?;
    let mut out = Vec::with_capacity(total.min(16 << 20));
    out.extend_from_slice(&head);
    out.resize(total, 0);
    stream.read_exact(&mut out[8..])?;
    Ok(out)
}

#[test]
fn live_three_node_failover_preserves_fifty_writes_and_fences_stale_epoch()
-> Result<(), Box<dyn std::error::Error>> {
    let key = b"purr-live-ha-failover-mac-key-01";
    let (c1, c2, c3) = spawn_three_node_cluster(key)?;
    let a1 = c1.listen_addr().to_owned();
    let a2 = c2.listen_addr().to_owned();
    let a3 = c3.listen_addr().to_owned();

    let spool = tempdir()?;
    let mut fence = LeaderFence::load(spool.path());
    fence.accept(spool.path(), 1)?;

    let mut pool = HaClientPool::new(
        vec![a1.clone(), a2.clone(), a3.clone()],
        vec![a2.clone(), a3.clone()],
    )?
    .with_timeout(Duration::from_secs(2));

    // Commit 50 writes through HaClientPool against Primary c1 (epoch 1).
    let mut expected_payloads = Vec::with_capacity(50);
    for seq in 1_u64..=50 {
        let payload = format!("submit-job-{seq:02}").into_bytes();
        let receipt = pool.submit_write(&payload)?;
        assert_eq!(receipt.epoch, 1);
        assert_eq!(receipt.seq, seq);
        assert_eq!(receipt.leader_addr, a1);
        expected_payloads.push(payload);
    }
    assert_eq!(pool.last_write_seq(), 50);

    // Causal min_seq read-your-writes across both c2 and c3 replicas (round-robin).
    let snap_first = pool.query_read(None)?;
    let snap_second = pool.query_read(None)?;
    assert!(snap_first.served_by_replica);
    assert!(snap_second.served_by_replica);
    assert_ne!(snap_first.endpoint, snap_second.endpoint);
    for snap in [&snap_first, &snap_second] {
        assert_eq!(snap.epoch, 1);
        assert_eq!(snap.applied_seq, 50);
        assert_eq!(snap.entries.len(), 50);
        for (idx, entry) in snap.entries.iter().enumerate() {
            assert_eq!(entry.epoch, 1);
            assert_eq!(entry.seq, (idx as u64) + 1);
            assert_eq!(entry.payload, expected_payloads[idx]);
        }
    }

    // Requesting a future barrier beyond Primary's applied_seq returns Stale.
    assert_eq!(
        pool.query_read(Some(51)),
        Err(PoolError::Stale {
            min_seq: 51,
            applied_seq: 50,
        })
    );

    // Promotion refused before lease expiry.
    let (early_promoted, early_epoch, _) = pool.trigger_promote(&a2, now_ms())?;
    assert!(!early_promoted);
    assert_eq!(early_epoch, 1);

    // Forcefully kill Primary c1 and trigger lease-expiry promotion on c2.
    c1.stop();
    let (promoted, new_epoch, leader_hint) =
        pool.trigger_promote(&a2, now_ms().saturating_add(10_000))?;
    assert!(promoted);
    assert_eq!(new_epoch, 2);
    assert_eq!(leader_hint.as_deref(), Some(a2.as_str()));
    assert_eq!(c2.role(), HaRole::Leader);
    assert_eq!(c2.epoch(), 2);
    assert_eq!(c3.epoch(), 2);
    assert_eq!(c3.leader_addr().as_deref(), Some(a2.as_str()));

    // HaClientPool still points at dead c1; submit_write discovers c2 at epoch 2.
    let post_payload = b"post-failover-job-51".to_vec();
    let post_receipt = pool.submit_write(&post_payload)?;
    assert_eq!(post_receipt.epoch, 2);
    assert_eq!(post_receipt.seq, 51);
    assert_eq!(post_receipt.leader_addr, a2);
    assert_eq!(pool.primary_addr(), a2);
    assert_eq!(pool.observed_epoch(), 2);
    expected_payloads.push(post_payload);

    // Zero lost committed entries across failover.
    let after = pool.query_read(Some(51))?;
    assert_eq!(after.epoch, 2);
    assert_eq!(after.applied_seq, 51);
    assert_eq!(after.entries.len(), 51);
    for (idx, entry) in after.entries.iter().enumerate() {
        let want_epoch = if idx < 50 { 1 } else { 2 };
        assert_eq!(entry.epoch, want_epoch);
        assert_eq!(entry.seq, (idx as u64) + 1);
        assert_eq!(entry.payload, expected_payloads[idx]);
    }

    // LeaderFence advances to epoch 2 and rejects any stale epoch-1 frame from deposed c1.
    fence.accept(spool.path(), post_receipt.epoch)?;
    let mut reloaded_fence = LeaderFence::load(spool.path());
    assert_eq!(reloaded_fence.observed(), 2);
    let stale_err = reloaded_fence
        .accept(spool.path(), 1)
        .err()
        .ok_or("expected stale epoch 1 rejection")?;
    assert_eq!(stale_err.kind(), io::ErrorKind::PermissionDenied);

    // Promoted nodes also reject stale epoch-1 HaRpc AppendEntries over TCP.
    let mut stale_rpc = Vec::new();
    encode_frame(
        &HaRpc::AppendEntries {
            epoch: 1,
            term_index: 99,
            seq: 52,
            leader_commit: 52,
            payload: b"deposed-primary-frame".to_vec(),
        },
        key,
        &mut stale_rpc,
    )?;
    let reply_bytes = send_raw_peer_frame(&a2, &stale_rpc)?;
    let HaRpc::AppendAck {
        epoch,
        matched_seq,
        success,
        ..
    } = purr_net::ha_rpc::decode_frame(&reply_bytes, key)?
    else {
        return Err("expected AppendAck".into());
    };
    assert!(!success);
    assert_eq!(epoch, 2);
    assert_eq!(matched_seq, 51);
    assert_eq!(c2.applied_seq(), 51);
    assert_eq!(c3.applied_seq(), 51);

    c2.stop();
    c3.stop();
    Ok(())
}

#[test]
fn not_leader_redirect_and_unauthorized_peer_rpc_rejected() -> Result<(), Box<dyn std::error::Error>>
{
    let key = b"purr-live-ha-redirect-mac-key-02";
    let (c1, c2, c3) = spawn_three_node_cluster(key)?;
    let a1 = c1.listen_addr().to_owned();
    let a2 = c2.listen_addr().to_owned();
    let a3 = c3.listen_addr().to_owned();

    // Seed cluster so c3 learns c1's leader address via commit heartbeat.
    let mut seed_pool = HaClientPool::new(vec![a1.clone()], vec![a2.clone(), a3.clone()])?;
    let first = seed_pool.submit_write(b"seed-write")?;
    assert_eq!(first.seq, 1);

    // Start a fresh client pointed at ReadReplica c3; it must chase NotLeader -> c1.
    let mut redirected_pool =
        HaClientPool::new(vec![a3, a2.clone(), a1.clone()], vec![a2.clone()])?;
    let second = redirected_pool.submit_write(b"redirected-write")?;
    assert_eq!(second.epoch, 1);
    assert_eq!(second.seq, 2);
    assert_eq!(second.leader_addr, a1);
    assert_eq!(redirected_pool.primary_addr(), a1);

    // Wrong-key HaRpc frame sent to c2 is rejected with ERR_UNAUTHORIZED.
    let mut forged = Vec::new();
    encode_frame(
        &HaRpc::AppendEntries {
            epoch: 5,
            term_index: 1,
            seq: 3,
            leader_commit: 3,
            payload: b"tampered".to_vec(),
        },
        b"wrong-cluster-key",
        &mut forged,
    )?;
    let resp_raw = send_raw_peer_frame(&a2, &forged)?;
    assert!(matches!(
        decode_client_response(&resp_raw)?,
        ClientHaResponse::Error {
            code: ERR_UNAUTHORIZED,
            ..
        }
    ));
    assert_eq!(c2.epoch(), 1);
    assert_eq!(c2.applied_seq(), 2);

    c1.stop();
    c2.stop();
    c3.stop();
    Ok(())
}
