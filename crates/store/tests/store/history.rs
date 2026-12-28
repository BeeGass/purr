//! Queries of the history, against a plain filter over everything that was appended.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::sync::Arc;
use std::thread;

use purr_core::bits::BitSet;
use purr_core::ids::{JobId, PartIdx};
use purr_core::job::{ArrayTask, Exit, Job, JobState, NodeEnd, Reason, Usage};
use purr_core::msg::JobSel;
use purr_core::spec::{Cred, JobSpec, TaskRange};
use purr_core::state::State;
use purr_core::time::{Span, Time};
use purr_core::view::{HistoryFilter, Names};
use purr_store::Store;
use tempfile::tempdir;

use crate::world::*;

const NAMES: [&str; 4] = ["train", "eval", "sweep", "sleep"];
const PARTITIONS: [&str; 3] = ["batch", "gpu", "long"];

pub(crate) fn job(id: u32, attempt: u32, uid: u32, name: &str, end: i64) -> Job {
    Job {
        id: JobId(id),
        array: None,
        spec: Arc::new(JobSpec {
            name: name.into(),
            cred: Cred {
                uid,
                gid: uid,
                groups: Vec::new(),
            },
            cwd: "/home/user".into(),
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
        attempt,
        uncut: None,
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

/// Jobs as they might finish: some in arrays, some more than once, in no particular order.
fn random_jobs(rng: &mut Rng, count: u32) -> Vec<Job> {
    let mut jobs = Vec::new();
    let mut next = 1;
    let mut clock = 1_000_000;
    while jobs.len() < count as usize {
        let tasks = if rng.below(6) == 0 {
            2 + rng.below(4) as u32
        } else {
            1
        };
        let base = next;
        next += tasks;
        let uid = 1000 + rng.below(4) as u32;
        let name = NAMES[rng.below(4) as usize];
        let part = PartIdx(rng.below(3) as u16);
        for task in 0..tasks {
            let attempts = if rng.below(10) == 0 {
                2 + rng.below(2) as u32
            } else {
                1
            };
            for attempt in 0..attempts {
                clock += rng.below(100) as i64;
                let mut j = job(base + task, attempt, uid, name, clock);
                j.submit = Time(clock - rng.below(100_000) as i64);
                j.parts = vec![part];
                if tasks > 1 {
                    j.array = Some(ArrayTask {
                        base: JobId(base),
                        task,
                    });
                }
                jobs.push(j);
            }
        }
    }
    // Jobs do not end in the order they were submitted.
    for i in (1..jobs.len()).rev() {
        let j = i - rng.below(30).min(i as u64) as usize;
        if jobs[i].id != jobs[j].id {
            jobs.swap(i, j);
        }
    }
    jobs
}

fn random_filter(rng: &mut Rng, jobs: &[Job]) -> HistoryFilter {
    let some = |rng: &mut Rng| jobs[rng.below(jobs.len() as u64) as usize].clone();
    let mut filter = HistoryFilter::default();
    if rng.below(2) == 0 {
        for _ in 0..=rng.below(3) {
            let j = some(rng);
            let sel = match j.array {
                Some(a) if rng.below(2) == 0 => JobSel::job(a.base),
                Some(a) if rng.below(2) == 0 => JobSel {
                    job: a.base,
                    tasks: Some(vec![TaskRange {
                        first: a.task,
                        last: a.task + 1,
                        step: 1,
                    }]),
                },
                _ => JobSel::job(j.id),
            };
            filter.jobs.push(sel);
        }
    }
    if rng.below(4) == 0 {
        filter.uids = vec![some(rng).spec.cred.uid, 1000 + rng.below(6) as u32];
    }
    if rng.below(5) == 0 {
        filter.names = vec![some(rng).spec.name.clone()];
    }
    if rng.below(5) == 0 {
        filter.partitions = vec![PARTITIONS[rng.below(3) as usize].into()];
    }
    if rng.below(3) == 0 {
        filter.since = Some(Time(some(rng).end.map_or(0, |t| t.0)));
    }
    if rng.below(3) == 0 {
        filter.until = Some(some(rng).submit);
    }
    filter.duplicates = rng.below(2) == 0;
    filter
}

fn wanted(job: &Job, f: &HistoryFilter) -> bool {
    let selected = f.jobs.is_empty()
        || f.jobs.iter().any(|s| match (&s.tasks, job.array) {
            (None, Some(a)) => a.base == s.job || job.id == s.job,
            (None, None) => job.id == s.job,
            (Some(ranges), Some(a)) => {
                a.base == s.job && ranges.iter().any(|r| (r.first..=r.last).contains(&a.task))
            }
            (Some(_), None) => false,
        });
    selected
        && (f.uids.is_empty() || f.uids.contains(&job.spec.cred.uid))
        && (f.names.is_empty() || f.names.contains(&job.spec.name))
        && (f.partitions.is_empty()
            || f.partitions
                .iter()
                .any(|p| p == PARTITIONS[job.parts[0].idx()]))
        && f.since.is_none_or(|since| job.end.expect("ended") >= since)
        && f.until.is_none_or(|until| job.submit < until)
}

/// What a query should give, worked out the obvious way.
fn expected(appended: &[Job], filter: &HistoryFilter) -> Vec<Job> {
    let by_run: BTreeMap<_, _> = appended.iter().map(|j| ((j.id, j.attempt), j)).collect();
    let mut last = HashMap::new();
    for &(id, attempt) in by_run.keys() {
        last.insert(id, attempt);
    }
    by_run
        .values()
        .filter(|j| filter.duplicates || last[&j.id] == j.attempt)
        .filter(|j| wanted(j, filter))
        .map(|j| Job::clone(j))
        .collect()
}

fn names() -> Names {
    Names {
        partitions: Arc::new(PARTITIONS.map(String::from).to_vec()),
        ..Names::default()
    }
}

fn check(store: &Store, appended: &[Job], rng: &mut Rng, rounds: u32) {
    let history = store.history();
    let mut matched = 0;
    for _ in 0..rounds {
        let filter = random_filter(rng, appended);
        let found = history.query(&filter, &names()).expect("queries");
        let found: Vec<Job> = found.iter().map(|j| Job::clone(j)).collect();
        assert_eq!(found, expected(appended, &filter), "{filter:?}");
        matched += found.len();
    }
    assert!(
        matched > rounds as usize,
        "the filters found next to nothing"
    );
}

#[test]
fn queries_find_what_a_plain_filter_finds() {
    // Small segments, so that most are sealed and have saved indexes; then large ones
    // with many blocks each.
    for (seed, snapshot_after, count) in [(1, 4096, 600), (2, 64 << 10, 3000)] {
        let dir = tempdir().expect("a directory");
        let mut rng = Rng(seed);
        let mut jobs = random_jobs(&mut rng, count);
        // The same record written twice, as a controller might after a crash.
        let again: Vec<Job> = jobs.iter().step_by(17).cloned().collect();
        jobs.extend(again);
        let (mut store, _) = open(dir.path(), options(snapshot_after));
        for chunk in jobs.chunks(13) {
            for j in chunk {
                store.append_history(j);
            }
            // Waited for, or the writer would gather them and fill one segment with all.
            let ticket = store.commit();
            wait(&store, ticket);
        }
        check(&store, &jobs, &mut rng, 200);
        drop(store);
        let segments = files(dir.path(), "history-", ".log").len();
        assert!(segments > 2, "{segments}");
        assert_eq!(files(dir.path(), "history-", ".idx").len(), segments - 1);
        let (store, _) = open(dir.path(), options(snapshot_after));
        check(&store, &jobs, &mut rng, 200);
    }
}

#[test]
fn duplicate_history_preserves_step_and_job_measurements_exactly() {
    use purr_core::job::{Energy, Measurements, Oom, Step, StepId};
    let dir = tempdir().expect("a directory");
    let mut done = job(5, 1, 1000, "accounting", 4500);
    let counters = |mj| Usage {
        measurements: Some(Measurements {
            energy: Some(Energy {
                mj,
                observed_us: 33,
            }),
            oom: Some(Oom {
                nodes: 1,
                events: 0,
                kills: 0,
            }),
            ..Measurements::default()
        }),
        ..Usage::default()
    };
    done.usage = counters(5000);
    done.steps = vec![Step {
        id: StepId::Num(1),
        name: "a".into(),
        start: Time(4200),
        end: Time(4300),
        exit: Exit::default(),
        state: JobState::Completed,
        tasks: 2,
        cpus: 2,
        nodes: 1,
        usage: counters(1111),
    }];
    let (mut store, _) = open(dir.path(), options(4096));
    for _ in 0..2 {
        store.append_history(&done);
        let ticket = store.commit();
        wait(&store, ticket);
    }
    drop(store);
    let (store, _) = open(dir.path(), options(4096));
    let found = store
        .history()
        .query(&HistoryFilter::default(), &names())
        .unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(*found[0], done);
}

#[test]
fn a_query_sees_what_was_committed_before_it() {
    let dir = tempdir().expect("a directory");
    let (mut store, _) = open(dir.path(), options(1 << 20));
    let history = store.history();
    let reader = {
        let history = history.clone();
        thread::spawn(move || {
            let mut seen = 0;
            while seen < 2000 {
                let filter = HistoryFilter::default();
                let found = history.query(&filter, &Names::default()).expect("queries");
                assert!(found.len() >= seen, "records went away");
                seen = found.len();
            }
        })
    };
    for id in 1..=2000 {
        store.append_history(&job(id, 0, 1000, "x", i64::from(id)));
        store.commit();
        let filter = HistoryFilter {
            jobs: vec![JobSel::job(JobId(id))],
            ..HistoryFilter::default()
        };
        if id % 97 == 0 {
            let found = history.query(&filter, &Names::default()).expect("queries");
            assert_eq!(found.len(), 1, "job {id} right after its commit");
        }
    }
    reader.join().expect("the reader finishes");
}

#[test]
fn old_segments_can_be_removed() {
    let dir = tempdir().expect("a directory");
    let jobs: Vec<Job> = (1..200)
        .map(|i| job(i, 0, 1000, "x", i64::from(i)))
        .collect();
    let (mut store, _) = open(dir.path(), options(4096));
    for chunk in jobs.chunks(10) {
        for j in chunk {
            store.append_history(j);
        }
        let ticket = store.commit();
        wait(&store, ticket);
    }
    // A snapshot, so that the log no longer holds the old records.
    store.maybe_snapshot(&State::default());
    drop(store);
    let segments = files(dir.path(), "history-", ".log");
    assert!(segments.len() > 3);
    fs::remove_file(&segments[0]).expect("removes");
    fs::remove_file(segments[0].with_extension("idx")).expect("removes");
    let (store, _) = open(dir.path(), options(4096));
    let found = stored_records(&store).expect("history");
    assert!(
        found.len() > 100 && found.len() < jobs.len(),
        "{}",
        found.len()
    );
    assert_eq!(found, jobs[jobs.len() - found.len()..]);
}
