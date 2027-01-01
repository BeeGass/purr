//! An unavailable or replaced store must never satisfy a new quorum wait.

use super::*;

use crate::lean;

const WAL: &str = "wal-000000000001.log";

#[test]
fn replication_preserves_reserved_ids_before_replay_and_keeps_runtime_files_local()
-> Result<(), Box<dyn std::error::Error>> {
    let source = tempdir()?;
    let standby = tempdir()?;
    // Drive the scan manually, independent of the bridge's background source.
    let idle = tempdir()?;
    let (primary, _peer) = start_bridge_pair(
        idle.path(),
        standby.path(),
        b"quorum-scan-test-key-00000000001",
        25,
        HaSyncMode::Quorum,
    )?;
    let stop = AtomicBool::new(false);
    let mut cache = ReplicatorCache::new();
    let mut scan =
        || scan_and_replicate_once(&primary.node, source.path(), &mut cache, true, &stop);
    let ids = source.path().join("ids");
    let copy = standby.path().join("ids");
    let owner = purr_store::runtime_owner(source.path())?;
    assert_ne!(owner, purr_store::runtime_owner(standby.path())?);
    fs::write(&ids, [])?;
    fs::write(source.path().join(WAL), b"header")?;
    fs::write(source.path().join("snap-1.bin"), b"snapshot")?;
    let local = ["ids.tmp", "front", "front-000000000001.log"];
    for name in local {
        fs::write(source.path().join(name), b"local")?;
    }
    assert!(
        !scan(),
        "a missing reservation value cannot confirm the WAL"
    );
    assert!(!standby.path().join(WAL).exists());
    assert!(!standby.path().join("snap-1.bin").exists());

    let first = format!("{owner} 7 1007 fast\n");
    let raised = format!("{owner} 7 2007 fast\n");
    fs::write(&ids, &first)?;
    assert!(scan());
    let old = File::open(&copy)?;
    fs::write(&ids, &raised)?;
    assert!(scan());
    assert_eq!(io::read_to_string(old)?, first, "replaced atomically");
    assert_eq!(fs::read_to_string(&copy)?, raised);
    assert_eq!(fs::read(standby.path().join(WAL))?, b"header");
    for name in local {
        assert!(!standby.path().join(name).exists());
    }

    let frame = StoreSyncFrame {
        flags: FLAG_ATOMIC_SINGLE,
        file_name: "ids".into(),
        offset: 0,
        file_len: first.len() as u64,
        data: first.into_bytes(),
    };
    let mut encoded = frame.encode()?;
    encoded[4] = FLAG_POSITIONAL;
    assert!(apply_store_sync_frame(standby.path(), &encoded).is_err());
    assert_eq!(fs::read_to_string(copy)?, raised);
    Ok(())
}

#[test]
fn accounting_contract_quorum_scans() -> io::Result<()> {
    let generations = [0, 1, 2, u64::MAX - 1, u64::MAX];
    let mut cases = Vec::new();
    for previous in generations {
        for target in generations {
            for complete in [false, true] {
                let state = ReplicatorState::new();
                state.lock_sync().replicated_gen = previous;
                state.finish_scan(target, complete);
                let confirmed = state.lock_sync().replicated_gen;
                assert!(confirmed >= previous);
                if !complete {
                    assert_eq!(confirmed, previous);
                }
                cases.push((
                    format!("scan-generation {previous} {target} {}", u8::from(complete)),
                    confirmed.to_string(),
                ));
            }
        }
    }
    assert_eq!(cases.len(), 50);
    lean::compare(&cases)
}

#[test]
fn a_later_notification_needs_its_own_successful_scan() {
    let state = ReplicatorState::new();
    state.running.store(true, Ordering::Release);
    state.notify_commit();
    let first = state.take_target_gen();
    let next = state.notify_commit();
    state.finish_scan(first, true);
    assert_eq!(state.lock_sync().replicated_gen, first);
    state.finish_scan(next, false);
    assert_eq!(state.lock_sync().replicated_gen, first);
    state.finish_scan(next, true);
    assert_eq!(state.lock_sync().replicated_gen, next);
    state.lock_sync().dirty_gen = u64::MAX;
    state.finish_scan(u64::MAX, true);
    assert!(!state.wait_quorum_replicated(Duration::ZERO));
}

#[test]
fn incomplete_inventory_or_short_file_is_not_a_completed_scan()
-> Result<(), Box<dyn std::error::Error>> {
    let source = tempdir()?;
    let standby = tempdir()?;
    let (primary, _peer) = start_bridge_pair(
        source.path(),
        standby.path(),
        b"quorum-scan-test-key-00000000001",
        25,
        HaSyncMode::Quorum,
    )?;
    let trial = tempdir()?;
    let stop = AtomicBool::new(false);
    let mut cache = ReplicatorCache::new();
    let scan = |cache: &mut ReplicatorCache| {
        scan_and_replicate_once(&primary.node, trial.path(), cache, true, &stop)
    };
    let wal = trial.path().join(WAL);
    fs::write(trial.path().join("key"), b"test")?;
    assert!(!scan(&mut cache), "a key is not a WAL");
    fs::write(&wal, [])?;
    assert!(!scan(&mut cache), "empty WAL");
    fs::write(&wal, b"header")?;
    fs::create_dir(trial.path().join("snap-1.bin"))?;
    assert!(!scan(&mut cache), "non-file snapshot");
    let missing = trial.path().join("snap-2.bin");
    assert!(!replicate_atomic_file(
        &primary.node,
        "snap-2.bin",
        &missing,
        3,
        &mut cache.sent_atomic,
        &stop
    ));
    assert!(!replicate_positional_file(
        &primary.node,
        WAL,
        &missing,
        3,
        &mut cache,
        false,
        &stop
    ));
    assert!(!replicate_positional_file(
        &primary.node,
        WAL,
        &wal,
        7,
        &mut cache,
        false,
        &stop
    ));
    Ok(())
}

#[test]
fn concurrent_appends_belong_to_the_next_scan() -> Result<(), Box<dyn std::error::Error>> {
    let source = tempdir()?;
    let standby = tempdir()?;
    let (primary, _peer) = start_bridge_pair(
        source.path(),
        standby.path(),
        b"quorum-scan-test-key-00000000001",
        25,
        HaSyncMode::AsyncPush,
    )?;
    let trial = tempdir()?;
    let name = "history-000000000001.log";
    let path = trial.path().join(name);
    fs::write(&path, b"abcdef")?;
    let mut cache = ReplicatorCache::new();
    let stop = AtomicBool::new(false);
    for len in [3, 6] {
        assert!(replicate_positional_file(
            &primary.node,
            name,
            &path,
            len,
            &mut cache,
            false,
            &stop
        ));
        let expected = if len == 3 {
            &b"abc"[..]
        } else {
            &b"abcdef"[..]
        };
        assert_eq!(fs::read(standby.path().join(name))?, expected);
    }
    Ok(())
}

#[test]
fn quorum_wait_requires_the_original_store_and_recovers_after_retry()
-> Result<(), Box<dyn std::error::Error>> {
    let root = tempdir()?;
    let source = root.path().join("source");
    let moved = root.path().join("moved");
    let standby_dir = tempdir()?;
    fs::create_dir(&source)?;
    fs::write(source.join(WAL), b"initial")?;
    let writer = OpenOptions::new().write(true).open(source.join(WAL))?;
    let (primary, _standby) = start_bridge_pair(
        &source,
        standby_dir.path(),
        b"quorum-scan-test-key-00000000001",
        25,
        HaSyncMode::Quorum,
    )?;
    let notify = primary.store_notifier();
    let ready = Duration::from_secs(3);
    let fenced = Duration::from_millis(150);
    assert!(notify.wait_quorum_replicated(ready));
    let copy = standby_dir.path().join(WAL);
    assert_eq!(fs::read(&copy)?, b"initial");
    let confirmed = primary.replicator_state.lock_sync().replicated_gen;

    // The writer still holds the real file open while the scanner uses a path.
    fs::rename(&source, &moved)?;
    writer.write_all_at(b"updated", 0)?;
    writer.sync_data()?;
    assert!(
        !notify.wait_quorum_replicated(fenced),
        "missing directory acknowledged"
    );
    fs::create_dir(&source)?;
    assert!(
        !notify.wait_quorum_replicated(fenced),
        "empty replacement acknowledged"
    );
    fs::write(source.join(WAL), b"initial")?;
    assert!(
        !notify.wait_quorum_replicated(fenced),
        "stale replacement acknowledged"
    );
    assert_eq!(
        primary.replicator_state.lock_sync().replicated_gen,
        confirmed
    );
    assert_eq!(fs::read(&copy)?, b"initial");

    fs::rename(&source, root.path().join("stale"))?;
    fs::rename(&moved, &source)?;
    assert!(notify.wait_quorum_replicated(ready));
    assert_eq!(fs::read(&copy)?, b"updated");
    Ok(())
}
