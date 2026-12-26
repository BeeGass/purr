//! Tests of replays under purr's scheduler and under the model of Slurm's.

use super::*;

fn cluster(spec: &str) -> Cluster {
    let mut c = Cluster::default();
    c.add(spec).unwrap();
    c
}

fn job(submit: i64, cpus: u32, limit: i64, runtime: i64) -> Job {
    Job {
        submitted: submit,
        eligible: submit,
        nodes: 1,
        cpus,
        mem_mb: 100,
        limit,
        runtime,
        ..Job::default()
    }
}

fn work(jobs: Vec<Job>) -> Workload {
    let mut w = Workload {
        jobs,
        skipped: Vec::new(),
    };
    w.order();
    w
}

fn starts(c: &Cluster, w: &Workload, kind: Kind) -> Vec<Option<i64>> {
    play(c, w, kind, &Options::default()).unwrap()
}

const OURS: Kind = Kind::Ours { depth: 100 };
const SLURM: Kind = Kind::Slurm { timers: true };
const INSTANT: Kind = Kind::Slurm { timers: false };

#[test]
fn slurm_closes_the_partition_at_the_first_blocked_job() {
    let c = cluster("1x4x1,mem=1000");
    // 2 cores busy until 100; a job for 4 cores waits; a small one fits beside it.
    let w = work(vec![
        job(0, 2, 100, 100),
        job(1, 4, 100, 10),
        job(2, 1, 1000, 10),
        job(3, 1, 50, 10),
    ]);
    // Ours: the last two start beside job 0 if they do not delay job 1.
    assert_eq!(
        starts(&c, &w, OURS),
        [Some(0), Some(100), Some(110), Some(3)]
    );
    // Slurm claims the whole node from 100, so only the short one is backfilled, on the
    // first 30 s cycle after it was submitted.
    assert_eq!(
        starts(&c, &w, SLURM),
        [Some(0), Some(100), Some(110), Some(30)]
    );
    assert_eq!(
        starts(&c, &w, INSTANT),
        [Some(0), Some(100), Some(110), Some(3)]
    );
}

#[test]
fn slurm_starts_a_lone_job_at_once_and_a_queued_one_after_its_delay() {
    let c = cluster("1x4x1,mem=1000");
    let w = work(vec![
        job(0, 4, 100, 5),
        job(100, 1, 100, 10),
        job(101, 1, 100, 10),
    ]);
    // Nothing pending: the submit attempt starts it in the submit call.
    assert_eq!(starts(&c, &w, SLURM), [Some(0), Some(100), Some(101)]);
}

#[test]
fn replays_count_every_resource() {
    let c = cluster("1x4x2,mem=64G,gpus=1,shards=4");
    let shard = |s| Job {
        shards: s,
        ..job(0, 2, 100, 100)
    };
    let gpu = Job {
        gpus: 1,
        ..job(0, 2, 100, 100)
    };
    let w = work(vec![shard(2), shard(2), gpu.clone(), shard(1)]);
    for kind in [OURS, SLURM, INSTANT] {
        let s = starts(&c, &w, kind);
        assert_eq!(s[..2], [Some(0), Some(0)], "{kind}");
        assert_eq!(
            s[2],
            Some(100),
            "{kind}: the whole GPU waits for the shards"
        );
        assert!(s[3] >= Some(100), "{kind}");
    }
}

#[test]
fn nothing_starts_in_an_outage() {
    let c = cluster("1x4x1,mem=1000");
    let w = work(vec![job(5, 1, 100, 10)]);
    let options = Options {
        outages: vec![(0, 500)],
        ..Options::default()
    };
    for kind in [OURS, SLURM, INSTANT] {
        let s = play(&c, &w, kind, &options).unwrap();
        assert!(s[0] >= Some(500) && s[0] <= Some(530), "{kind}: {s:?}");
    }
}

#[test]
fn outages_are_found_where_nothing_ran_while_something_waited() {
    let ran = |eligible, start, runtime| Job {
        real_start: Some(start),
        ..job(eligible, 1, 1000, runtime)
    };
    let w = work(vec![ran(0, 0, 100), ran(50, 1000, 10), ran(2000, 2001, 5)]);
    assert_eq!(w.outages(300), [(100, 1000)]);
}

#[test]
fn a_cancelled_job_kept_until_its_cancellation_stays_within_its_limit() {
    let c = cluster("1x4x1,mem=1000");
    let cancelled = Job {
        withdrawn: Some(500),
        ..job(1, 4, 10, 0)
    };
    let w = work(vec![job(0, 4, 100, 100), cancelled, job(2, 4, 100, 10)]);
    let options = Options {
        hold_cancelled: true,
        ..Options::default()
    };
    for kind in [OURS, SLURM, INSTANT] {
        let s = play(&c, &w, kind, &options).unwrap();
        assert_eq!(s, [Some(0), Some(100), Some(110)], "{kind}");
        assert_eq!(starts(&c, &w, kind)[2], Some(100), "{kind}");
    }
}
