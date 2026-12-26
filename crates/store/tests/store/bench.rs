//! Speed, for whoever wants numbers. Run in release with `TMPDIR` on the disk of interest:
//! `cargo test --release -p purr-store --test store -- --ignored bench:: --nocapture
//! --test-threads=1`.

use std::fs;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};
use std::time::Instant;

use purr_core::event::{Event, NameKind};
use purr_core::ids::{BlobId, JobId, PartIdx};
use purr_core::msg::JobSel;
use purr_core::spec::{Cred, JobSpec, MemReq, Resources};
use purr_core::state::State;
use purr_core::time::{Span, Time};
use purr_core::view::{HistoryFilter, Names};
use purr_store::{Options, Store};
use tempfile::tempdir;

use crate::history::job;
use crate::world::*;

fn submitted(id: u32, script: BlobId, env: BlobId) -> Event {
    let spec = JobSpec {
        name: format!("sweep-{}", id % 100),
        cred: Cred {
            uid: 1000,
            gid: 1000,
            groups: vec![1000, 27, 100],
        },
        script: Some(script),
        env,
        argv: vec!["run.sh".into(), format!("--seed={id}")],
        cwd: "/home/user/experiments/current".into(),
        submit_line: format!("sbatch --mem=4G --cpus-per-task=4 run.sh --seed={id}"),
        submit_host: "login1".into(),
        limit: Some(Span::from_secs(3600)),
        res: Resources {
            ntasks: Some(1),
            cpus_per_task: Some(4),
            mem: Some(MemReq::PerNode(4096)),
            ..Resources::default()
        },
        ..JobSpec::default()
    };
    Event::Submitted {
        first: JobId(id),
        spec: Arc::new(spec),
        tasks: Vec::new(),
        parts: vec![PartIdx(0)],
        limit: Span::from_secs(3600),
        priority: 1,
        at: Time(1_000_000 + i64::from(id)),
    }
}

/// A store that says when a commit is durable, without polling.
fn announcing(dir: &std::path::Path, options: Options) -> (Store, State, Receiver<()>) {
    let (tx, rx) = mpsc::channel();
    let notify = move || {
        let _ = tx.send(());
    };
    let (store, state) = Store::open(dir, options, notify).expect("opens");
    (store, state, rx)
}

fn settle(store: &Store, ticket: u64, news: &Receiver<()>) {
    while store.durable() < ticket {
        news.recv().expect("the writer is there");
    }
}

fn rss_mb() -> u64 {
    let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
    let line = status.lines().find_map(|l| l.strip_prefix("VmRSS:"));
    let kb = line.and_then(|l| l.split_whitespace().next()?.parse::<u64>().ok());
    kb.unwrap_or(0) / 1024
}

fn size_mb(dir: &std::path::Path, start: &str) -> u64 {
    files(dir, start, "").iter().map(|f| len(f)).sum::<u64>() >> 20
}

#[test]
#[ignore = "a benchmark"]
fn commits() {
    let dir = tempdir().expect("a directory");
    let (mut store, _, news) = announcing(dir.path(), Options::default());
    let blob = store.put_blob(b"x");
    let mut next = 1;
    let mut run = |label: &str, commits: u32, each: u32, wait_each: bool| {
        let [batches, bytes, sync_us] = store.stats();
        let start = Instant::now();
        for _ in 0..commits {
            for _ in 0..each {
                store.append(&submitted(next, blob, blob));
                next += 1;
            }
            let ticket = store.commit();
            if wait_each {
                settle(&store, ticket, &news);
            }
        }
        let ticket = store.commit();
        settle(&store, ticket, &news);
        let secs = start.elapsed().as_secs_f64();
        let [b, y, s] = store.stats();
        let syncs = b - batches;
        println!(
            "{label}: {:.0} commits/s, {:.0} events/s, {syncs} syncs of {:.0} us, {} bytes/event",
            f64::from(commits) / secs,
            f64::from(commits * each) / secs,
            (s - sync_us) as f64 / syncs as f64,
            (y - bytes) / u64::from(commits * each)
        );
    };
    run("one event per commit, waited for", 2000, 1, true);
    run("one event per commit, not waited for", 100_000, 1, false);
    run("1000 events per commit", 200, 1000, false);
}

#[test]
#[ignore = "a benchmark"]
fn recovery_of_100k_jobs() {
    let dir = tempdir().expect("a directory");
    let dir = dir.path();
    let never = Options {
        snapshot_after: u64::MAX,
        ..Options::default()
    };
    let (mut store, _, news) = announcing(dir, never);
    let mut state = State::default();
    let named = Event::Named(NameKind::Partition, vec!["batch".into()]);
    state.apply(&named).expect("applies");
    store.append(&named);
    // Separate submissions, each with a script of its own and one of 100 environments.
    for i in 1..=100_000 {
        let script = store.put_blob(format!("#!/bin/sh\n./train --seed={i}\n").as_bytes());
        let env = format!(
            "VARIANT={}\0{}",
            i % 100,
            "PATH=/usr/local/bin:/usr/bin\0".repeat(100)
        );
        let env = store.put_blob(env.as_bytes());
        let event = submitted(i, script, env);
        state.apply(&event).expect("applies");
        store.append(&event);
        if i % 100 == 0 {
            store.commit();
        }
    }
    let ticket = store.commit();
    settle(&store, ticket, &news);
    drop(store);

    let start = Instant::now();
    let (store, found, _) = announcing(dir, never);
    println!(
        "recovery from {} MB of log: {:?}, {} jobs",
        size_mb(dir, "wal-"),
        start.elapsed(),
        found.jobs.len()
    );
    drop(store);
    let now = Options {
        snapshot_after: 1,
        ..Options::default()
    };
    let (mut store, _, _) = announcing(dir, now);
    let start = Instant::now();
    store.maybe_snapshot(&state);
    println!("ordering a snapshot takes the caller {:?}", start.elapsed());
    drop(store);
    println!(
        "snapshot of {} MB written in {:?}",
        size_mb(dir, "snap-"),
        start.elapsed()
    );
    let start = Instant::now();
    let (_store, found, _) = announcing(dir, never);
    println!(
        "recovery from the snapshot: {:?}, {} jobs",
        start.elapsed(),
        found.jobs.len()
    );
}

#[test]
#[ignore = "a benchmark"]
fn history_of_a_million() {
    let dir = tempdir().expect("a directory");
    let dir = dir.path();
    let records = 1_000_000;
    let (mut store, state, news) = announcing(dir, Options::default());
    let start = Instant::now();
    for id in 1..=records {
        let mut record = job(id, 0, 1000 + id / 5000, "sweep", i64::from(id) * 100);
        let spec = Arc::make_mut(&mut record.spec);
        spec.argv = vec!["run.sh".into(), format!("--seed={id}")];
        spec.submit_line = format!("sbatch --mem=4G --cpus-per-task=4 run.sh --seed={id}");
        store.append_history(&record);
        if id % 1000 == 0 {
            store.commit();
            store.maybe_snapshot(&state);
        }
    }
    let ticket = store.commit();
    settle(&store, ticket, &news);
    println!(
        "{records} records appended in {:?}: {} MB of history, {} MB of index",
        start.elapsed(),
        size_mb(dir, "history-"),
        files(dir, "history-", ".idx")
            .iter()
            .map(|f| len(f))
            .sum::<u64>()
            >> 20
    );
    drop(store);
    // A snapshot, so that opening does not replay a long log.
    let now = Options {
        snapshot_after: 1,
        ..Options::default()
    };
    let (mut store, state, _) = announcing(dir, now);
    store.maybe_snapshot(&state);
    drop(store);

    let before = rss_mb();
    let start = Instant::now();
    let (store, _, _) = announcing(dir, Options::default());
    println!(
        "opened in {:?}, {} MB more memory",
        start.elapsed(),
        rss_mb().saturating_sub(before)
    );
    let history = store.history();
    let time = |label: &str, rounds: u32, filter: &dyn Fn(u32) -> HistoryFilter| {
        let start = Instant::now();
        let mut found = 0;
        for i in 0..rounds {
            let query = history.query(&filter(i), &Names::default());
            found += query.expect("queries").len();
        }
        println!(
            "{label}: {:?} each, {} found",
            start.elapsed() / rounds,
            found / rounds as usize
        );
    };
    time("one job by id", 200, &|i| HistoryFilter {
        jobs: vec![JobSel::job(JobId(1 + i * 4999 % records))],
        ..HistoryFilter::default()
    });
    time("a user's jobs since a recent time", 20, &|_| {
        HistoryFilter {
            uids: vec![1000 + records / 5000 - 1],
            since: Some(Time(i64::from(records - 10_000) * 100)),
            ..HistoryFilter::default()
        }
    });
    time("everything that ended in the last 1000", 20, &|_| {
        HistoryFilter {
            since: Some(Time(i64::from(records - 1000) * 100)),
            ..HistoryFilter::default()
        }
    });
}
