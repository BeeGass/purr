//! The plain behaviour of the store, one thing at a time.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use purr_core::state::State;
use purr_store::{Store, StoreError};
use tempfile::tempdir;

use crate::world::*;

#[test]
fn news_survives_log_rotation_a_snapshot_and_a_second_restart() {
    let dir = tempdir().expect("a directory");
    let (mut store, _) = open(dir.path(), options(1));
    let mut world = World::new(42, &mut store);
    // Initial records written by an older controller have no projection.
    let first = world.state.applied;
    let mut expected = Vec::new();
    for round in 0..2 {
        for tick in 0..100 {
            world.advance(&mut store);
            store.append_news(&world.pending.events, &world.state, &world.news);
            expected.extend(world.news.iter().cloned());
            world.commit(&mut store);
            if tick == 70 && round == 0 {
                store.maybe_snapshot(&world.state);
            }
        }
        drop(store);
        let (again, state) = open(dir.path(), options(1));
        assert_same(&state, &world.state);
        assert_eq!(again.journal().oldest(), first);
        assert_eq!(again.journal().position(), state.applied);
        assert_ne!(expected, []);
        assert!(again.journal().entries().iter().eq(&expected));
        store = again;
    }
    assert_eq!(files(dir.path(), "snap-", ".bin").len(), 1);
}

#[test]
fn recovers_what_a_controller_did() {
    let dir = tempdir().expect("a directory");
    let (mut store, state) = open(dir.path(), options(3000));
    assert_eq!(state.applied, 0);
    let mut world = World::new(1, &mut store);
    for _ in 0..3 {
        for _ in 0..150 {
            world.step(&mut store);
            store.maybe_snapshot(&world.state);
        }
        drop(store);
        let (again, state) = open(dir.path(), options(3000));
        assert_same(&state, &world.state);
        assert_eq!(
            stored_records(&again).expect("history"),
            records(&world.log)
        );
        assert_blobs(&again, &state, &blobs(&world.log));
        assert_eq!(again.durable(), world.log.len() as u64);
        store = again;
    }
    // Enough happened for snapshots to have replaced the log more than once.
    assert_eq!(files(dir.path(), "snap-", ".bin").len(), 1);
    assert_eq!(files(dir.path(), "wal-", ".log").len(), 1);
    assert!(records(&world.log).len() > 20);
}

#[test]
fn a_commit_is_announced_once_it_is_durable() {
    let dir = tempdir().expect("a directory");
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&calls);
    let notify = move || {
        seen.fetch_add(1, Ordering::SeqCst);
    };
    let (mut store, _) = Store::open(dir.path(), options(1 << 20), notify).expect("opens");
    assert_eq!(store.commit(), 0, "nothing to commit");
    let id = store.put_blob(b"first");
    assert_eq!(store.blob(id).expect("before the commit"), b"first");
    let ticket = store.commit();
    assert_eq!(ticket, 1);
    wait(&store, ticket);
    assert_eq!(store.blob(id).expect("after the commit"), b"first");
    let [batches, bytes, _] = store.stats();
    assert_eq!(batches, 1);
    assert!(bytes > 5, "{bytes}");
    drop(store);
    assert!(calls.load(Ordering::SeqCst) >= 1);
}

/// As by a child of whoever had the store before, until it runs its own program.
#[test]
fn a_lock_that_is_held_for_a_moment_longer_is_waited_for() {
    let dir = tempdir().expect("a directory");
    drop(open(dir.path(), options(1)));
    let lock = fs::File::open(dir.path().join("lock")).expect("the lock");
    lock.lock().expect("nobody has it");
    let holder = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(100));
        drop(lock);
    });
    drop(open(dir.path(), options(1)));
    holder.join().expect("it let go");
}

#[test]
fn one_process_at_a_time_and_only_its_owner_may_read() {
    let base = tempdir().expect("a directory");
    let dir = base.path().join("state/of/controller");
    let (mut store, _) = open(&dir, options(1));
    let other = Store::open(&dir, options(1), || ());
    assert!(matches!(other, Err(StoreError::Locked(_))), "{other:?}");
    let mut world = World::new(2, &mut store);
    for _ in 0..20 {
        world.step(&mut store);
        store.maybe_snapshot(&world.state);
    }
    drop(store);
    assert_eq!(
        fs::metadata(&dir).expect("there").permissions().mode() & 0o777,
        0o700
    );
    let found = files(&dir, "", "");
    assert!(found.len() > 3, "{found:?}");
    for file in found {
        let mode = fs::metadata(&file).expect("there").permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{}", file.display());
    }
    open(&dir, options(1));
}

#[test]
fn a_blob_is_stored_once_and_as_long_as_a_job_needs_it() {
    let dir = tempdir().expect("a directory");
    let (mut store, _) = open(dir.path(), options(1));
    let env = vec![b'e'; 10_000];
    let a = store.put_blob(&env);
    assert_eq!(store.put_blob(&env), a);
    let b = store.put_blob(b"script");
    assert_ne!(a, b);
    let ticket = store.commit();
    wait(&store, ticket);
    assert_eq!(store.put_blob(&env), a);
    assert_eq!(store.commit(), 1, "a known blob adds nothing");
    assert!(store.stats()[1] < 11_000);

    // Just put, so kept even though no job refers to them.
    collect(&mut store, 1);
    drop(store);
    let (mut store, _) = open(dir.path(), options(1));
    assert_eq!(store.blob(a).expect("kept"), env);
    // Put again since the last look, so kept again; the other one goes.
    assert_eq!(store.put_blob(&env), a);
    let c = store.put_blob(b"another");
    collect(&mut store, 2);
    // Forgetting is the snapshot thread's work; closing the store waits for it.
    drop(store);
    let (mut store, _) = open(dir.path(), options(1));
    assert!(store.blob(b).is_err(), "nothing refers to it");
    assert_eq!(store.blob(a).expect("kept"), env);
    assert_eq!(store.blob(c).expect("kept"), b"another");

    // Forgotten and then needed again: written again.
    collect(&mut store, 4);
    drop(store);
    let (mut store, _) = open(dir.path(), options(1));
    let again = store.put_blob(b"script");
    assert_eq!(again, b, "the same content has the same name");
    let ticket = store.commit();
    wait(&store, ticket);
    drop(store);
    let (store, _) = open(dir.path(), options(1));
    assert_eq!(store.blob(again).expect("written again"), b"script");
}

/// Commits and takes a snapshot of a state without jobs. The filler makes the log long
/// enough for one.
fn collect(store: &mut Store, round: usize) {
    store.put_blob(&vec![round as u8; round * 40_000]);
    let ticket = store.commit();
    wait(store, ticket);
    store.maybe_snapshot(&State::default());
}

#[test]
fn a_damaged_blob_costs_the_snapshot_not_the_store() {
    let dir = tempdir().expect("a directory");
    let (mut store, _) = open(dir.path(), options(1));
    let id = store.put_blob(&[b'x'; 1000]);
    let ticket = store.commit();
    wait(&store, ticket);
    // Damage in the middle of the blob, behind the back of the running store.
    let log = newest(dir.path(), "wal-", ".log");
    let mut data = fs::read(&log).expect("reads");
    let middle = used(&log) as usize - 500;
    data[middle] ^= 1;
    fs::write(&log, data).expect("writes");
    let read = store.blob(id);
    assert!(read.is_err(), "{read:?}");
    store.maybe_snapshot(&State::default());
    let fine = store.put_blob(b"fine");
    let ticket = store.commit();
    wait(&store, ticket);
    assert_eq!(store.blob(fine).expect("still works"), b"fine");
    drop(store);
    // Nothing was given up for a snapshot that could not be written, and the next start
    // says where the damage is.
    assert_eq!(
        files(dir.path(), "snap-", "").len(),
        0,
        "not even a half-written one"
    );
    let again = Store::open(dir.path(), options(1), || ());
    assert!(
        matches!(&again, Err(StoreError::Damaged { file, .. }) if *file == log),
        "{again:?}"
    );
}
