//! Node-daemon durable leader-epoch fencing and WAL cursor rejection of deposed primary
//! orders (`T5.1.4.3`).

#![cfg(target_os = "linux")]

use std::io;

use purr_ctld::ha::{EpochCursor, HaWalEnvelope};
use purr_node::LeaderFence;
use tempfile::tempdir;

#[test]
fn durable_node_fence_and_wal_cursor_reject_deposed_leader_across_restart()
-> Result<(), Box<dyn std::error::Error>> {
    let spool = tempdir()?;
    let mut fence = LeaderFence::load(spool.path());
    assert_eq!(fence.observed(), 0);

    // Primary at epoch 1 registers with node; standby promotes to epoch 2 and fences node.
    fence.accept(spool.path(), 1)?;
    fence.accept(spool.path(), 2)?;
    assert_eq!(fence.observed(), 2);

    // Node daemon restarts and reloads durable ha_epoch from spool.
    let mut restarted = LeaderFence::load(spool.path());
    assert_eq!(restarted.observed(), 2);

    // Deposed epoch-1 controller attempts Welcome / Launch / Cancel order -> refused!
    let err = restarted
        .accept(spool.path(), 1)
        .expect_err("stale epoch 1 must be refused");
    assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

    // Replicated WAL cursor independently rejects any late epoch-1 frame.
    let mut cursor = EpochCursor::default();
    cursor.accept(&HaWalEnvelope {
        epoch: 2,
        term_index: 1,
        seq: 42,
        payload: b"promoted-leader-noop".to_vec(),
    })?;
    assert!(
        cursor
            .accept(&HaWalEnvelope {
                epoch: 1,
                term_index: 99,
                seq: 43,
                payload: b"stale-leader-write".to_vec(),
            })
            .is_err()
    );

    // Promoted epoch-2 and future epoch-3 orders continue cleanly.
    restarted.accept(spool.path(), 2)?;
    restarted.accept(spool.path(), 3)?;
    assert_eq!(LeaderFence::load(spool.path()).observed(), 3);
    Ok(())
}
