//! Tests of the index, of forgetting old records and of index files.

use std::fs;
use std::io::Write;
use std::path::Path;

use purr_core::bits::BitSet;
use purr_core::ids::JobId;
use purr_core::job::{Exit, JobState, NodeEnd, Reason, Tail, Usage};
use purr_core::spec::{Cred, JobSpec};
use purr_core::state::State;
use purr_core::time::{Span, Time};

use super::append::oldest_named;
use super::index::{Segment, read_index, write_index};
use super::*;
use crate::format::{HEADER, VERSION, create, encode, header, seal};
use crate::{Options, Store};

fn job(id: u32, scope: Option<&str>, end: i64) -> Job {
    Job {
        id: JobId(id),
        array: None,
        spec: Arc::new(JobSpec {
            name: "job".into(),
            scope: scope.map(Into::into),
            cred: Cred {
                uid: 1000,
                gid: 1000,
                groups: Vec::new(),
            },
            ..JobSpec::default()
        }),
        parts: vec![PartIdx(0)],
        state: JobState::Completed,
        ending: None,
        reason: Reason::None,
        note: None,
        hold: None,
        priority: 1,
        priority_fixed: false,
        submit: Time(end - 1000),
        eligible: Time(end - 1000),
        start: Some(Time(end - 500)),
        end: Some(Time(end)),
        limit: Span::from_secs(600),
        uncut: None,
        attempt: 0,
        launch_failures: 0,
        alloc: None,
        active: BitSet::new(),
        exit: Exit::default(),
        cancelled_by: None,
        usage: Usage::default(),
        steps: Vec::new(),
        tail: None,
        machines: Vec::new(),
        node_end: NodeEnd::Ended,
        suspended: None,
        suspended_for: Span(0),
        work: None,
        trace: None,
        accrual: None,
        suspend_cause: None,
        resumed_at: None,
    }
}

fn open(dir: &Path, snapshot_after: u64) -> Store {
    let options = Options {
        sync: false,
        snapshot_after,
    };
    Store::open(dir, options, || {}).expect("store").0
}

/// Commits the records and waits until they are written.
fn add(store: &mut Store, jobs: &[Job]) {
    for job in jobs {
        store.append_history(job);
    }
    let ticket = store.commit();
    while store.durable() < ticket {
        std::thread::yield_now();
    }
}

fn ids(found: &[Arc<Job>]) -> Vec<u32> {
    found.iter().map(|job| job.id.0).collect()
}

fn scoped(scope: &str) -> HistoryFilter {
    HistoryFilter {
        scope: Some(scope.into()),
        ..HistoryFilter::default()
    }
}

/// Spoils the first record of the first segment, so that to read its block fails.
fn damage_the_first_block(dir: &Path) {
    let path = Kind::History.path(dir, 1);
    let mut bytes = fs::read(&path).expect("segment");
    bytes[HEADER + HEAD + 1] ^= 0xff;
    fs::write(&path, bytes).expect("segment");
}

#[test]
fn a_question_for_a_scope_reads_only_the_blocks_that_hold_it() {
    let dir = tempfile::tempdir().expect("dir");
    let mut store = open(dir.path(), 1 << 30);
    // The second block holds jobs of two scopes.
    let scope = |id| match id {
        id if id <= BLOCK => "sweep/a",
        id if id % 2 == 0 => "sweep/b",
        _ => "other",
    };
    let jobs: Vec<Job> = (1..=2 * BLOCK)
        .map(|id| job(id, Some(scope(id)), 5000))
        .collect();
    add(&mut store, &jobs);
    damage_the_first_block(dir.path());

    let (history, names) = (store.history(), Names::default());
    let found = history.query(&scoped("sweep/b"), &names).expect("found");
    let even = (BLOCK + 1..=2 * BLOCK).filter(|id| id % 2 == 0);
    assert_eq!(ids(&found), even.collect::<Vec<_>>());
    // No block holds a job of a scope with a name that only begins like this.
    let found = history.query(&scoped("swee"), &names).expect("found");
    assert_eq!(found, Vec::new());
    // The damaged block is read for these, as it holds them.
    assert!(history.query(&scoped("sweep/a"), &names).is_err());
    assert!(history.query(&scoped("sweep"), &names).is_err());
}

#[test]
fn no_more_is_held_than_asked_for() {
    let dir = tempfile::tempdir().expect("dir");
    let mut store = open(dir.path(), 1 << 30);
    let jobs: Vec<Job> = (1..=10)
        .map(|id| Job {
            tail: Some(Arc::new(Tail {
                text: vec![b'x'; 1000],
                bytes: 1000,
            })),
            ..job(id, None, 5000)
        })
        .collect();
    add(&mut store, &jobs);
    let (history, names) = (store.history(), Names::default());
    let all = HistoryFilter::default();
    let within = |most, tails| {
        let found = history.query_within(&all, &names, most, tails);
        found.expect("read").map(|found| ids(&found))
    };
    assert_eq!(within(10, false), None);
    // The ends of the outputs do not fit, the records without them do.
    assert_eq!(within(5000, true), None);
    assert_eq!(within(5000, false), Some((1..=10).collect()));
    let found = history.query_within(&all, &names, 5000, false);
    let found = found.expect("read").expect("fits");
    assert!(found.iter().all(|job| job.tail.is_none()));
    assert_eq!(within(20_000, true), Some((1..=10).collect()));
}

#[test]
fn forgotten_records_leave_the_answers_and_then_the_disk() {
    let dir = tempfile::tempdir().expect("dir");
    // Snapshots and segments are as small as can be.
    let mut store = open(dir.path(), 1);
    let long_ago = 5000;
    for round in 0..10 {
        let jobs: Vec<Job> = (1..=20)
            .map(|n| job(round * 20 + n, None, long_ago))
            .collect();
        add(&mut store, &jobs);
    }
    let segment = |number| Kind::History.path(dir.path(), number);
    let newest = (1..1000).take_while(|&n| segment(n).exists()).last();
    let newest = newest.expect("segments");
    assert!(newest > 2, "{newest}");
    store.maybe_snapshot(&State::default());
    while oldest_named(dir.path()).is_none_or(|named| named < newest) {
        std::thread::yield_now();
    }

    let history = store.history();
    let names = Names::default();
    let all = HistoryFilter::default();
    assert_eq!(history.query(&all, &names).expect("all").len(), 200);
    history.keep_for(Some(Duration::from_secs(3600)));
    assert_eq!(history.query(&all, &names).expect("none"), Vec::new());
    // With the next commit the segments go, but for the one the snapshot names.
    add(&mut store, &[job(201, None, now())]);
    for number in 1..newest {
        assert!(!segment(number).exists(), "segment {number}");
        assert!(!Kind::Index.path(dir.path(), number).exists(), "{number}");
    }
    assert!(segment(newest).exists());
    // Its records are old too, so what comes now does not go in with them.
    assert!(segment(newest + 1).exists());
    assert_eq!(ids(&history.query(&all, &names).expect("new")), [201]);

    // And what is left is enough to start from.
    drop(store);
    let store = open(dir.path(), 1);
    store.history().keep_for(Some(Duration::from_secs(3600)));
    let found = store.history().query(&all, &names).expect("after a start");
    assert_eq!(ids(&found), [201]);
}

#[test]
fn old_and_new_in_one_block_shows_the_new_and_no_more_goes_in_with_the_old() {
    let dir = tempfile::tempdir().expect("dir");
    // Segments too large to fill.
    let mut store = open(dir.path(), 1 << 30);
    add(&mut store, &[job(1, None, 5000), job(2, None, now())]);
    let history = store.history();
    history.keep_for(Some(Duration::from_secs(3600)));
    let found = history.query(&HistoryFilter::default(), &Names::default());
    assert_eq!(ids(&found.expect("found")), [2]);
    add(&mut store, &[job(3, None, now())]);
    assert!(Kind::History.path(dir.path(), 2).exists(), "a new segment");
}

#[test]
fn nothing_is_removed_while_no_snapshot_says_where_recovery_starts() {
    let dir = tempfile::tempdir().expect("dir");
    let mut store = open(dir.path(), 1);
    store.history().keep_for(Some(Duration::from_millis(1)));
    for round in 0..10 {
        let jobs: Vec<Job> = (1..=20).map(|n| job(round * 20 + n, None, 5000)).collect();
        add(&mut store, &jobs);
    }
    assert_eq!(oldest_named(dir.path()), None);
    for number in 1..=3 {
        assert!(Kind::History.path(dir.path(), number).exists(), "{number}");
    }
}

#[test]
fn only_full_segments_that_are_old_and_not_needed_are_forgotten() {
    let mut index = Index::default();
    for number in 1..=3 {
        let mut segment = Segment::new(number, 7);
        segment.add(100, Keys::of(&job(number as u32, None, 5000)));
        index.push(segment);
    }
    // The second is what a snapshot names: only the first may go.
    assert_eq!(index.forget(2, 6000), [1]);
    // Nothing that has not been forgotten goes, and never the newest.
    assert_eq!(index.forget(9, 4000), Vec::<u64>::new());
    assert_eq!(index.forget(9, 6000), [2]);
    assert_eq!(index.forget(9, 6000), Vec::<u64>::new());
}

#[test]
fn an_index_written_before_there_were_scopes_is_still_read() {
    let dir = tempfile::tempdir().expect("dir");
    let mut segment = Segment::new(1, 7);
    let record = 100;
    segment.add(record, Keys::of(&job(1, Some("sweep"), 5000)));
    let mut body = vec![0; HEAD];
    encode(&(segment.len, &segment.blocks, &segment.later), &mut body);
    seal(&mut body, segment.salt);
    let path = Kind::Index.path(dir.path(), 1);
    create(&path, false, |out| {
        out.write_all(&header(Kind::Index, 1, 7))?;
        out.write_all(&body)
    })
    .expect("index");

    let read = read_index(dir.path(), 1, segment.len, VERSION).expect("read");
    let any = Some(hashed("elsewhere"));
    let all = HistoryFilter::default();
    assert!(read.blocks[0].may_hold(&all, any, i64::MIN));
    // Written again, it still says nothing about scopes.
    write_index(dir.path(), false, &read).expect("index");
    let again = read_index(dir.path(), 1, segment.len, VERSION).expect("read");
    assert!(again.blocks[0].may_hold(&all, any, i64::MIN));
    // One that was built from the records says what they are.
    write_index(dir.path(), false, &segment).expect("index");
    let built = read_index(dir.path(), 1, segment.len, VERSION).expect("read");
    assert!(!built.blocks[0].may_hold(&all, any, i64::MIN));
    assert!(built.blocks[0].may_hold(&all, Some(hashed("sweep")), i64::MIN));
}
