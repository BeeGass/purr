//! Offline history is independent of the active store and its repair policy.

use crate::world::*;
use purr_store::{Store, timeline::Timeline};
use std::fs;
use tempfile::tempdir;

const PRIVATE: &[u8] = b"script-body-that-is-not-an-event";

#[test]
fn retired_events_preserve_the_state_without_copying_input_blobs() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let (mut store, _) = Store::open_with_events(root, options(1), true, || ()).unwrap();
    let mut world = World::new(127, &mut store);
    store.put_blob(PRIVATE);
    for i in 0..100 {
        world.advance(&mut store);
        store.append_news(&world.pending.events, &world.state, &world.news);
        world.commit(&mut store);
        if i == 63 {
            store.maybe_snapshot(&world.state);
        }
    }
    drop(store);
    let archived = newest(&root.join("events"), "wal-", ".log");
    let bytes = fs::read(&archived).unwrap();
    assert!(!bytes.windows(PRIVATE.len()).any(|w| w == PRIVATE));
    let trace = Timeline::read(root).unwrap();
    let mut state = trace.initial;
    assert_eq!(state.applied, 0);
    let mut next = 1;
    let mut stamped = false;
    for group in trace.batches {
        assert_eq!(group.first, next);
        next = group.last + 1;
        for (at, event) in group.events {
            stamped |= at.is_some();
            state.apply(&event).unwrap();
        }
    }
    assert!(stamped);
    assert_same(&state, &world.state);
    let short = &bytes[..bytes.len() - 1];
    fs::write(&archived, short).unwrap();
    assert!(Timeline::read(root).is_err());
    assert_eq!(fs::read(&archived).unwrap(), short);
    // Archives never participate in normal controller recovery.
    let (_store, recovered) = open(root, options(1));
    assert_same(&recovered, &world.state);
}

#[test]
fn enabling_after_a_cut_preserves_the_preceding_state_once() {
    let dir = tempdir().unwrap();
    let (mut store, _) = open(dir.path(), options(1));
    let mut world = World::new(143, &mut store);
    for _ in 0..100 {
        world.step(&mut store);
    }
    store.maybe_snapshot(&world.state);
    drop(store);
    assert!(!dir.path().join("events").exists());
    let first = world.state.applied;
    for _ in 0..2 {
        let (mut store, _) = Store::open_with_events(dir.path(), options(1), true, || ()).unwrap();
        for _ in 0..200 {
            world.step(&mut store);
        }
        store.maybe_snapshot(&world.state);
    }
    let archive = dir.path().join("events");
    assert_eq!(files(&archive, "snap-", ".bin").len(), 1);
    let trace = Timeline::read(dir.path()).unwrap();
    assert_eq!(trace.initial.applied, first);
    let mut state = trace.initial;
    for (_, event) in trace.batches.into_iter().flat_map(|b| b.events) {
        state.apply(&event).unwrap();
    }
    assert_same(&state, &world.state);
    let logs = files(&archive, "wal-", ".log");
    assert_eq!(logs.len(), 2);
    fs::rename(&logs[1], archive.join("omitted")).unwrap();
    assert!(Timeline::read(dir.path()).is_err());
}
