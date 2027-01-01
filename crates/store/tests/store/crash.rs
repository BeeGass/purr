//! Whatever instant the process or the machine stops at, recovery gives the state after some
//! prefix of the commits that holds everything reported durable, with history and blobs to
//! match. Damage that is no torn write is reported, never papered over.

use std::fs;
use std::io;
use std::path::Path;

use purr_core::event::{Event, NameKind};
use purr_store::{Commits, Store, StoreError};
use tempfile::tempdir;

use crate::world::*;

/// Size of a file header.
const HEADER: u64 = 24;

/// Steps the world `count` times, waiting now and then only after several commits, and
/// notes the length of the newest log and the commits in it whenever it waited.
fn run(world: &mut World, store: &mut Store, dir: &Path, count: u32) -> Vec<(u64, usize)> {
    let mut durable = Vec::new();
    for i in 0..count {
        for _ in 0..if i % 8 == 0 { 4 } else { 1 } {
            world.step(store);
        }
        wait(store, world.log.len() as u64);
        durable.push((used(&newest(dir, "wal-", ".log")), world.log.len()));
    }
    durable
}

#[test]
fn a_log_cut_at_any_byte_gives_a_prefix() {
    if !quietly("crash::a_log_cut_at_any_byte_gives_a_prefix") {
        return;
    }
    let dir = tempdir().expect("a directory");
    let (mut store, _) = open(dir.path(), options(u64::MAX));
    let mut world = World::new(7, &mut store);
    let durable = run(&mut world, &mut store, dir.path(), 30);
    drop(store);
    let log = newest(dir.path(), "wal-", ".log");
    let full = used(&log);
    cut(&log, full);
    for at in HEADER..=full {
        let crash = tempdir().expect("a directory");
        copy(dir.path(), crash.path());
        let log = newest(crash.path(), "wal-", ".log");
        cut(&log, at);
        if at % 2 == 0 {
            // It had been filled with zeros before it was written.
            cut(&log, full + 100);
        }
        // The history is not synced with each commit, so it may have lost any amount too.
        for history in files(crash.path(), "history-", ".log") {
            cut(&history, len(&history) * at / full);
            if at % 3 == 0 {
                // Nor is its name, before a snapshot has it.
                fs::remove_file(&history).expect("removes");
            }
        }
        let waited = durable.iter().rev().find(|(len, _)| *len <= at);
        assert_prefix(crash.path(), &world.log, waited.map_or(0, |d| d.1));
        if at % 61 == 0 {
            goes_on(crash.path());
        }
    }
}

/// What the log had not been given yet is in two files in memory. Wherever the log ends, they make
/// it whole again, unless it has gone on without them.
#[test]
fn what_was_kept_in_memory_completes_the_log() {
    if !quietly("crash::what_was_kept_in_memory_completes_the_log") {
        return;
    }
    let base = tempdir().expect("a directory");
    let (dir, memory) = (base.path().join("state"), base.path().join("memory"));
    fs::create_dir(&memory).expect("a directory");
    let early = |dir: &Path| {
        let commits = Commits {
            front: Some(&memory),
            ..Commits::default()
        };
        Store::open_as(dir, options(u64::MAX), false, None, commits, || ()).expect("opens")
    };
    let (mut store, _) = early(&dir);
    let mut world = World::new(11, &mut store);
    let whole = run(&mut world, &mut store, &dir, 60);
    assert_eq!(store.written(), world.log.len() as u64);
    let kept: Vec<_> = files(&memory, "front-", ".log")
        .into_iter()
        .map(|path| (fs::read(&path).expect("read"), path))
        .collect();
    assert_eq!(kept.len(), 2);
    let marker = dir.join("front");
    let binding = fs::read(&marker).unwrap();
    drop(store);
    assert!(!marker.exists(), "clean shutdown retired the stream");
    let baseline = tempdir().expect("a directory");
    copy(&dir, baseline.path());
    let restore_disk = |at| {
        // A process restart reuses the directory inode. Rewind the contents in place.
        for file in fs::read_dir(&dir).unwrap() {
            fs::remove_file(file.unwrap().path()).unwrap();
        }
        copy(baseline.path(), &dir);
        cut(&newest(&dir, "wal-", ".log"), at);
    };
    let restore_memory = || {
        for (content, path) in &kept {
            fs::write(path, content).expect("written");
        }
        fs::write(&marker, &binding).unwrap();
    };
    let end = whole.last().expect("some").0;
    for (i, (at, _)) in whole.iter().enumerate() {
        for at in [*at, at - 7] {
            restore_disk(at);
            restore_memory();
            if i % 2 == 0 {
                cut(&newest(&dir, "wal-", ".log"), end + 100);
            }
            assert_prefix(&dir, &world.log, world.log.len());
            assert_eq!(
                files(&memory, "front-", ".log"),
                [] as [std::path::PathBuf; 0]
            );
            goes_on(&dir);

            // An older writer has gone on without the runtime files.
            restore_disk(at);
            goes_on(&dir);
            let (store, before) = open(&dir, options(u64::MAX));
            drop(store);
            restore_memory();
            let (store, after) = open(&dir, options(u64::MAX));
            drop(store);
            assert!(
                before.jobs.iter().eq(after.jobs.iter()),
                "{at}: nothing is mixed in"
            );
        }
    }
}

/// Of a write into space that is there already, any sectors may reach the disk before a power
/// failure, in any order.
#[test]
fn a_last_write_that_lost_any_sectors_gives_a_prefix() {
    // As much smaller than real ones as these writes are smaller than some.
    const SECTOR: usize = 64;
    if !quietly("crash::a_last_write_that_lost_any_sectors_gives_a_prefix") {
        return;
    }
    let dir = tempdir().expect("a directory");
    let (mut store, _) = open(dir.path(), options(u64::MAX));
    let mut world = World::new(13, &mut store);
    for _ in 0..8 {
        for _ in 0..24 {
            world.step(&mut store);
        }
        wait(&store, world.log.len() as u64);
    }
    drop(store);
    let data = fs::read(newest(dir.path(), "wal-", ".log")).expect("reads");
    let number = |at: usize| u64::from_le_bytes(*data[at..].first_chunk().expect("a number"));
    // Each frame, and the commits before and after it.
    let mut frames = Vec::new();
    let mut at = HEADER as usize;
    while number(at) > 0 {
        let end = at + 16 + number(at) as usize;
        frames.push((
            at..end,
            number(at + 16) as usize - 1,
            number(at + 24) as usize,
        ));
        at = end;
    }
    frames.sort_by_key(|(frame, ..)| std::cmp::Reverse(frame.len()));
    let mut rng = Rng(17);
    for round in 0..300 {
        let (frame, before, after) = &frames[round % 6];
        assert!(frame.len() > 5 * SECTOR, "{frame:?}");
        let mut data = data[..frame.end].to_vec();
        data.resize(frame.end + 3000, 0);
        let mut lost = false;
        for sector in frame.start / SECTOR..=frame.end / SECTOR {
            if rng.below(4) <= round as u64 % 4 {
                // It still has what was there before: the end of the last frame, and zeros.
                let old = &mut data[(sector * SECTOR).max(frame.start)..(sector + 1) * SECTOR];
                lost |= old.iter().any(|b| *b != 0);
                old.fill(0);
            }
        }
        let crash = tempdir().expect("a directory");
        copy(dir.path(), crash.path());
        fs::write(newest(crash.path(), "wal-", ".log"), data).expect("writes");
        for history in files(crash.path(), "history-", ".log") {
            cut(&history, HEADER);
        }
        let from = if lost { *before } else { *after };
        assert_eq!(
            assert_prefix(crash.path(), &world.log[..*after], from),
            from
        );
        goes_on(crash.path());
    }
}

/// What was recovered has to be a place to write on from.
fn goes_on(dir: &Path) {
    let (mut store, before) = open(dir, options(u64::MAX));
    store.append(&Event::Named(NameKind::Gres, vec!["later".into()]));
    let ticket = store.commit();
    wait(&store, ticket);
    drop(store);
    let (_, after) = open(dir, options(u64::MAX));
    assert_eq!(after.applied, before.applied + 1);
    assert_eq!(after.gres_names.last().map(String::as_str), Some("later"));
}

#[test]
fn a_crash_while_a_snapshot_is_written_loses_nothing() {
    if !quietly("crash::a_crash_while_a_snapshot_is_written_loses_nothing") {
        return;
    }
    let dir = tempdir().expect("a directory");
    let dir = dir.path();
    // A store that has had a snapshot before, with history in more than one segment.
    let (mut store, _) = open(dir, options(4096));
    let mut world = World::new(3, &mut store);
    run(&mut world, &mut store, dir, 30);
    store.maybe_snapshot(&world.state);
    drop(store);
    let (mut store, _) = open(dir, options(4096));
    run(&mut world, &mut store, dir, 30);
    let before = tempdir().expect("a directory");
    copy(dir, before.path());
    let log = newest(before.path(), "wal-", ".log");
    cut(&log, used(&log));
    store.maybe_snapshot(&world.state);
    let cut_at = world.log.len();
    run(&mut world, &mut store, dir, 6);
    drop(store);
    let snapshot = newest(dir, "snap-", ".bin");
    let segment = newest(dir, "wal-", ".log");
    cut(&segment, used(&segment));
    assert!(!before.path().join(snapshot.file_name().unwrap()).exists());

    let mut rng = Rng(5);
    // The directory as it was, plus the new segment and whatever history had reached disk.
    let mut crashed = |finish: &dyn Fn(&Path), from: usize| {
        let crash = tempdir().expect("a directory");
        copy(before.path(), crash.path());
        fs::copy(&segment, crash.path().join(segment.file_name().unwrap())).expect("a copy");
        for history in files(dir, "history-", "") {
            let to = crash.path().join(history.file_name().unwrap());
            let synced = if to.exists() { len(&to) } else { 0 };
            fs::copy(&history, &to).expect("a copy");
            cut(&to, synced + rng.below(len(&history) - synced + 1));
        }
        finish(crash.path());
        assert_prefix(crash.path(), &world.log, from);
    };
    let all = world.log.len();
    let new_segment = |crash: &Path| crash.join(segment.file_name().unwrap());
    // Writing the new segment.
    for at in HEADER..=len(&segment) {
        crashed(&|c| cut(&new_segment(c), at), cut_at);
    }
    // Writing the snapshot beside its final name, which the next start removes.
    for part in 0..8 {
        crashed(
            &|c| {
                let tmp = c.join(format!("{}.tmp", snapshot.file_name().unwrap().display()));
                fs::copy(&snapshot, &tmp).expect("a copy");
                cut(&tmp, len(&snapshot) * part / 8);
            },
            all,
        );
    }
    // Renamed into place, and the old files removed one by one.
    let old: Vec<_> = files(before.path(), "wal-", ".log")
        .into_iter()
        .chain(files(before.path(), "snap-", ".bin"))
        .collect();
    assert_eq!(old.len(), 2);
    for removed in 0..4 {
        crashed(
            &|c| {
                fs::copy(&snapshot, c.join(snapshot.file_name().unwrap())).expect("a copy");
                for (i, file) in old.iter().enumerate() {
                    if removed & (1 << i) != 0 {
                        fs::remove_file(c.join(file.file_name().unwrap())).expect("removes");
                    }
                }
            },
            all,
        );
    }
}

#[test]
fn a_flipped_bit_is_reported_or_does_no_harm() {
    if !quietly("crash::a_flipped_bit_is_reported_or_does_no_harm") {
        return;
    }
    let dir = tempdir().expect("a directory");
    let dir = dir.path();
    let (mut store, _) = open(dir, options(4096));
    let mut world = World::new(11, &mut store);
    for _ in 0..150 {
        world.step(&mut store);
        wait(&store, world.log.len() as u64);
        store.maybe_snapshot(&world.state);
    }
    // The snapshot thread is done, and the log after it has a few frames.
    drop(store);
    let (mut store, _) = open(dir, options(u64::MAX));
    let durable = run(&mut world, &mut store, dir, 5);
    drop(store);
    let all_but_last = durable
        .iter()
        .rev()
        .map(|d| d.1)
        .find(|&k| k < world.log.len());
    let last_frame_from = all_but_last.expect("several frames");
    for kind in ["wal-", "snap-", "key"] {
        assert!(
            !files(dir, kind, "").is_empty(),
            "nothing to damage: {kind}"
        );
    }
    assert!(
        !files(dir, "history-", ".idx").is_empty(),
        "no sealed segment to damage"
    );
    let newest_log = newest(dir, "wal-", ".log");
    cut(&newest_log, used(&newest_log) + 50);
    let (all, records) = (replay(&world.log), records(&world.log));
    let put = blobs(&world.log);
    let targets = files(dir, "", "");
    for file in targets.iter().filter(|f| !f.ends_with("lock")) {
        let name = file.file_name().expect("a name");
        for at in (0..len(file)).step_by(3) {
            let crash = tempdir().expect("a directory");
            copy(dir, crash.path());
            let target = crash.path().join(name);
            let mut data = fs::read(&target).expect("reads");
            data[at as usize] ^= 1 << (at % 8);
            fs::write(&target, data).expect("writes");
            let what = format!("{} at {at}", name.display());
            match Store::open(crash.path(), options(u64::MAX), || ()) {
                Err(StoreError::Damaged { file: bad, .. }) => {
                    assert_eq!(bad.file_name(), Some(name), "{what}");
                }
                Err(other) => panic!("{what}: {other}"),
                // Only the last frame of the log may go without a word, as a torn write.
                Ok((store, state)) if state.applied < all.applied => {
                    assert_eq!(file, &newest_log, "{what}");
                    drop(store);
                    assert_prefix(crash.path(), &world.log, last_frame_from);
                }
                Ok((store, state)) => {
                    assert_same(&state, &all);
                    assert_blobs(&store, &state, &put);
                    match stored_records(&store) {
                        Ok(found) => assert_eq!(found, records, "{what}"),
                        Err(e) => {
                            assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{what}: {e}");
                            assert!(name.to_string_lossy().starts_with("history-"), "{what}");
                        }
                    }
                }
            }
        }
    }
}
