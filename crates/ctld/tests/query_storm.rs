//! Socket-level queue read stress against a private controller. Probe
//! dispatch latency includes durable submission and receipt on a mock node.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod common;

use common::{Client, Cluster, Node, batch};
use purr_core::ids::JobId;
use purr_core::job::JobState;
use purr_core::msg::JobSel;
use purr_core::spec::{ArraySpec, TaskRange};
use purr_core::view::{Answer, JobFilter, Query};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::time::Instant;

fn probe(writer: &mut Client, node: &mut Node) -> (JobId, u128) {
    let started = Instant::now();
    let id = writer.queue_job(batch("latency"));
    let grant = node.launch();
    let us = started.elapsed().as_micros();
    assert_eq!(grant.info.run.job, id);
    node.report(grant.info.run, 0);
    (id, us)
}

fn samples(client: &mut Client, label: &str, probes: &[(JobId, u128)], trace: bool) {
    latency(
        label,
        &mut probes.iter().map(|&(_, us)| us).collect::<Vec<_>>(),
    );
    if trace {
        // Retrieve the saved measurements after the pressure interval.
        // Looking up the probe jobs while timing them would add more reads.
        let mut scheduling = probes
            .iter()
            .map(|&(id, _)| {
                let job = client.job(id);
                let trace = job.trace.as_ref().expect("traced dispatch");
                let measured = trace
                    .intervals
                    .iter()
                    .find(|i| i.kind == purr_core::trace::Kind::Schedule)
                    .expect("scheduler pass that selected this job");
                u128::from(measured.us)
            })
            .collect::<Vec<_>>();
        latency(&format!("{label} scheduler"), &mut scheduling);
    }
}

fn latency(label: &str, times: &mut [u128]) {
    times.sort_unstable();
    let q = |p: usize| times[(times.len() - 1) * p / 100];
    println!(
        "{label} n={} p50_us={} p95_us={} p99_us={} max_us={}",
        times.len(),
        q(50),
        q(95),
        q(99),
        q(100)
    );
}

#[derive(Clone, Copy, Default)]
struct RoundStats {
    batches: u64,
    bytes: u64,
    sync_us: u64,
    cache_hits: u64,
    cache_misses: u64,
}

impl RoundStats {
    fn of(client: &mut Client) -> Self {
        let Answer::Stats(stats) = client.query(Query::Stats) else {
            panic!("missing stats")
        };
        let count = |name: &str| {
            stats
                .requests
                .iter()
                .find(|(kind, ..)| kind == name)
                .map_or(0, |(_, n, _)| *n)
        };
        Self {
            batches: stats.log[0],
            bytes: stats.log[1],
            sync_us: stats.log[2],
            cache_hits: count("query jobs cached"),
            cache_misses: count("query jobs"),
        }
    }

    fn delta(self, before: Self) -> Self {
        Self {
            batches: self.batches.saturating_sub(before.batches),
            bytes: self.bytes.saturating_sub(before.bytes),
            sync_us: self.sync_us.saturating_sub(before.sync_us),
            cache_hits: self.cache_hits.saturating_sub(before.cache_hits),
            cache_misses: self.cache_misses.saturating_sub(before.cache_misses),
        }
    }

    fn print(self, label: &str) {
        println!(
            "{label} store_batches={} store_bytes={} store_sync_us={} cache_hits={} cache_misses={}",
            self.batches, self.bytes, self.sync_us, self.cache_hits, self.cache_misses
        );
    }
}

#[test]
#[ignore = "50,000 array queries concurrent with launches on a local test controller"]
fn array_read_storm() {
    measure(false, 0);
    measure(true, 0);
}

#[test]
#[ignore = "50,000 filtered queries with 5,000 unrelated held jobs"]
fn array_read_storm_with_other_jobs() {
    measure(false, 5);
    measure(true, 5);
}

fn measure(trace: bool, background_arrays: u32) {
    const CLIENTS: usize = 8;
    const QUERIES: usize = 50_000;
    const TASKS: u32 = 64;
    let site = Cluster::with(|s| s.cluster.params.node.trace_phases = trace);
    let mut writer = site.client();
    let mut node = site.node();
    for _ in 0..background_arrays {
        let mut other = batch("unrelated");
        other.hold = true;
        other.array = Some(ArraySpec {
            ranges: vec![TaskRange {
                first: 0,
                last: 999,
                step: 1,
            }],
            max_running: None,
        });
        writer.queue_job(other);
    }
    let mut spec = batch("held-array");
    spec.hold = true;
    spec.array = Some(ArraySpec {
        ranges: vec![TaskRange {
            first: 0,
            last: TASKS - 1,
            step: 1,
        }],
        max_running: Some(8),
    });
    let first = writer.queue_job(spec);
    let query = Query::Jobs(JobFilter {
        jobs: vec![JobSel::job(first)],
        brief: true,
        ..JobFilter::default()
    });
    let before_idle = RoundStats::of(&mut writer);
    let idle = (0..64)
        .map(|_| probe(&mut writer, &mut node))
        .collect::<Vec<_>>();
    let after_idle = RoundStats::of(&mut writer);
    let idle_delta = after_idle.delta(before_idle);
    let clients: Vec<_> = (0..CLIENTS).map(|_| site.client()).collect();
    let barrier = Arc::new(Barrier::new(CLIENTS + 1));
    let completed = Arc::new(AtomicUsize::new(0));
    let mut loaded = Vec::new();
    let elapsed = std::thread::scope(|scope| {
        for mut client in clients {
            let (go, done, filter) = (Arc::clone(&barrier), Arc::clone(&completed), query.clone());
            scope.spawn(move || {
                go.wait();
                for _ in 0..QUERIES / CLIENTS {
                    let Answer::Jobs(view) = client.query(filter.clone()) else {
                        panic!("listing failed")
                    };
                    assert_eq!(view.jobs.len(), TASKS as usize);
                    assert!(view.jobs.iter().all(|j| j.state == JobState::Pending
                        && j.array.is_some_and(|task| task.base == first)));
                    done.fetch_add(1, Ordering::Release);
                }
            });
        }
        let start = Instant::now();
        barrier.wait();
        for i in 0..64 {
            while completed.load(Ordering::Acquire) < (i + 1) * QUERIES / 65 {
                assert!(start.elapsed().as_secs() < 180, "readers stalled");
                std::thread::sleep(std::time::Duration::from_micros(200));
            }
            loaded.push(probe(&mut writer, &mut node));
        }
        while completed.load(Ordering::Acquire) < QUERIES {
            assert!(start.elapsed().as_secs() < 180, "readers stalled");
            std::thread::sleep(std::time::Duration::from_micros(200));
        }
        start.elapsed()
    });
    assert_eq!(completed.load(Ordering::Acquire), QUERIES);
    let concurrent_delta = RoundStats::of(&mut writer).delta(after_idle);
    println!(
        "trace={trace}, {CLIENTS} readers, {QUERIES} successful array queries, {TASKS} tasks per reply, {} unrelated tasks, {} ms, {} direct cache hits, {} cache misses, store_batches={} store_bytes={} store_sync_us={}",
        1000 * background_arrays,
        elapsed.as_millis(),
        concurrent_delta.cache_hits,
        concurrent_delta.cache_misses,
        concurrent_delta.batches,
        concurrent_delta.bytes,
        concurrent_delta.sync_us
    );
    idle_delta.print("idle stats");
    concurrent_delta.print("concurrent stats");
    samples(&mut writer, "idle", &idle, trace);
    samples(&mut writer, "concurrent", &loaded, trace);
}
