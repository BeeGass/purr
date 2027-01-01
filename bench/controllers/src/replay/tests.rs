//! Independent replay parity and hand-computed single-fault timelines.

use super::{Fault, Job, Policy, ResultRow, TTL, play};
use crate::workload::{Shape, generate};
use purr_sim::replay as reference;

fn trace(rows: &[(u64, usize, u64)]) -> Vec<Job> {
    rows.iter()
        .enumerate()
        .map(|(id, &(submit, nodes, actual))| Job {
            id,
            submit,
            nodes,
            actual,
            limit: actual,
            signature: id as u64,
            group: id % 4,
        })
        .collect()
}

fn check_work(jobs: &[Job], result: &ResultRow) {
    assert_eq!(result.start.len(), jobs.len());
    assert_eq!(result.finish.len(), jobs.len());
    let mut useful = 0;
    for j in jobs {
        assert!(result.start[j.id] >= j.submit);
        let residence = result.finish[j.id] - result.start[j.id];
        assert!(residence >= j.actual);
        if result.retries == 0 {
            assert_eq!(residence, j.actual);
        }
        useful += j.actual * j.nodes as u64;
    }
    assert_eq!(result.work, useful + result.wasted);
    assert!(result.work + result.idle_pending <= result.available);
    assert!(result.steady_work <= result.steady_supply);
    assert_eq!(result.slip.len(), result.promised);
}

#[test]
fn native_start_times_match_the_independent_event_driver() -> Result<(), String> {
    let mut cluster = reference::Cluster::default();
    cluster.add("8x1x1,mem=4096")?;
    for (shape, seed) in [(Shape::Mixed, 31), (Shape::Burst, 71), (Shape::Drift, 97)] {
        let jobs = generate(shape, seed, 48, 8, 1.25);
        assert_eq!(jobs.len(), 48);
        let work = reference::Workload {
            jobs: jobs
                .iter()
                .map(|j| reference::Job {
                    id: j.id.to_string(),
                    submitted: j.submit as i64,
                    eligible: j.submit as i64,
                    nodes: j.nodes as u32,
                    cpus: 1,
                    limit: j.limit as i64,
                    runtime: j.actual as i64,
                    ..reference::Job::default()
                })
                .collect(),
            ..reference::Workload::default()
        };
        for (policy, depth) in [(Policy::Purr, 100), (Policy::Easy, 1)] {
            let starts = reference::play(
                &cluster,
                &work,
                reference::Kind::Ours { depth },
                &reference::Options::default(),
            )?;
            let result = play(&jobs, 8, policy, Fault::None, false);
            check_work(&jobs, &result);
            assert_eq!(starts.len(), jobs.len());
            for (job, start) in jobs.iter().zip(starts) {
                assert_eq!(
                    start,
                    Some(result.start[job.id] as i64),
                    "{shape:?}, {policy:?}, job {}",
                    job.id
                );
            }
        }
    }
    Ok(())
}

#[test]
fn simultaneous_finishes_beat_the_outage_and_new_arrival() {
    // Both early jobs finish at 120. Only two slots remain until 720.
    let jobs = trace(&[(0, 1, 120), (0, 2, 120), (120, 2, 30), (130, 3, 70)]);
    for policy in Policy::ALL {
        let r = play(&jobs, 3, policy, Fault::Capacity, true);
        check_work(&jobs, &r);
        assert_eq!(r.start, [0, 0, 120, 720], "{policy:?}");
        assert_eq!(r.finish, [120, 120, 150, 790]);
        assert_eq!((r.retries, r.wasted), (0, 0));
        assert_eq!(r.available, 3 * 790 - 600);
        assert_eq!(r.recovery, Some(0));
    }
}

#[test]
fn restart_preserves_live_work_and_accounts_for_completions_while_paused() {
    // No dispatch from 60 through 149. One job ends during the pause,
    // another retains its allocation past restart until second 250.
    let jobs = trace(&[(0, 1, 120), (0, 1, 250), (60, 1, 40), (200, 2, 70)]);
    for policy in Policy::ALL {
        let r = play(&jobs, 2, policy, Fault::Restart, true);
        check_work(&jobs, &r);
        assert_eq!(r.start, [0, 0, 150, 250], "{policy:?}");
        assert_eq!(r.finish, [120, 250, 190, 320]);
        assert_eq!((r.retries, r.wasted, r.recovery), (0, 0, Some(0)));
        assert_eq!(r.available, 640);
        assert_eq!(r.ticks > 0, policy.adaptive());
    }
}

#[test]
fn interrupted_all_node_job_charges_the_abandoned_attempt_exactly_once() {
    let jobs = trace(&[(0, 3, 200), (50, 1, 20), (100, 2, 20)]);
    for policy in Policy::ALL {
        let r = play(&jobs, 3, policy, Fault::Capacity, true);
        check_work(&jobs, &r);
        assert_eq!((r.retries, r.wasted), (1, 150), "{policy:?}");
        assert_eq!(r.work, 810);
        assert_eq!(r.start[0], 0);
        // A new 200-second attempt cannot start before repair at 650.
        assert!(r.finish[0] >= 850);
        assert_eq!(
            r.available,
            3 * r.finish.iter().copied().max().unwrap_or(0) - 600
        );
        assert!(r.recovery.is_some());
    }
}

#[test]
fn missing_telemetry_keeps_the_prior_and_invalid_frames_expire_immediately() {
    // From 60 to 660 the advisor stalls or emits corrupt frames. The
    // previous valid snapshot is from second zero and expires at TTL + 1.
    let jobs = trace(&[(0, 1, 900), (60, 1, 10), (120, 1, 20)]);
    for policy in [Policy::Linear, Policy::Iekf, Policy::Ieks, Policy::Full] {
        let quiet = play(&jobs, 1, policy, Fault::None, false);
        let stale = play(&jobs, 1, policy, Fault::Stale, false);
        let bad = play(&jobs, 1, policy, Fault::Corrupt, false);
        for r in [&quiet, &stale, &bad] {
            check_work(&jobs, r);
            assert_eq!(r.corrections, 0);
            assert_eq!(r.start, [0, 900, 910], "{policy:?}");
            assert_eq!(r.checksum, quiet.checksum);
        }
        assert_eq!(quiet.fallback_s, 0);
        assert_eq!(stale.fallback_s, 660 - (TTL + 1));
        assert_eq!(bad.fallback_s, 600);
        assert_eq!(stale.rejected, 0);
        assert!(bad.rejected > 0);
        assert_eq!(bad.recovery, Some(250));
    }
}

#[test]
fn a_short_backfill_preserves_the_protected_head_against_a_long_one() {
    let jobs = trace(&[(0, 2, 120), (1, 3, 60), (2, 1, 30), (3, 1, 120)]);
    for policy in Policy::ALL {
        let r = play(&jobs, 3, policy, Fault::None, true);
        check_work(&jobs, &r);
        assert_eq!(r.start, [0, 120, 2, 180], "{policy:?}");
        assert!(r.promised > 0);
        assert!(r.slip.iter().all(|&seconds| seconds == 0));
    }
}

#[test]
fn only_the_oracle_sees_a_future_finish_before_the_first_observation() {
    // The true first job duration determines whether a 200-second backfill
    // fits before the wide job. All public inputs are identical at second 2.
    let mut soon = trace(&[(0, 2, 150), (1, 3, 60), (2, 1, 200)]);
    soon[0].limit = 400;
    let mut later = soon.clone();
    later[0].actual = 300;
    for policy in Policy::ALL {
        let a = play(&soon, 3, policy, Fault::None, false);
        let b = play(&later, 3, policy, Fault::None, false);
        assert_eq!(b.start[2], 2, "{policy:?}");
        if policy == Policy::Oracle {
            assert!(a.start[2] >= 150);
        } else {
            assert_eq!(a.start[2], b.start[2], "{policy:?}");
        }
    }
}

#[test]
fn unused_extra_places_never_become_generic_depth() {
    use super::{engine, enqueue, id, time};
    let jobs = trace(&[
        (0, 8, 500),
        (0, 8, 100),
        (0, 1, 200),
        (0, 5, 300),
        (0, 7, 400),
    ]);
    let mut s = engine(8, Policy::WidthTiered, 0);
    for job in &jobs {
        enqueue(&mut s, job, Policy::WidthTiered);
    }
    s.set_extra_reservations(&[id(3), id(4)]);
    let mut starts = Vec::new();
    s.run(time(0), usize::MAX, &mut starts, &mut Vec::new());
    assert_eq!(starts.len(), 1);
    assert_eq!(
        s.planned().iter().map(|p| p.0).collect::<Vec<_>>(),
        [id(1), id(3), id(4)]
    );
    s.set_extra_reservations(&[id(99)]);
    s.run(time(1), usize::MAX, &mut Vec::new(), &mut Vec::new());
    assert_eq!(s.planned().iter().map(|p| p.0).collect::<Vec<_>>(), [id(1)]);
}

#[test]
fn guarded_policies_never_use_a_smoother_and_leave_unknown_completion_times_hidden() {
    use crate::filter::Method;
    let jobs = trace(&[
        (0, 8, 3000),
        (1, 2, 90),
        (2, 5, 120),
        (3, 3, 110),
        (4, 6, 90),
    ]);
    for policy in Policy::FOLLOW {
        assert_ne!(policy.method(), Some(Method::Ieks));
        let run = play(&jobs, 8, policy, Fault::None, false);
        assert_eq!(run.corrections, 0);
        assert_eq!(run.start[1], 3000);
        check_work(&jobs, &run);
        assert_eq!(run.start[2], 3000);
        assert!(run.slip.iter().all(|&d| d == 0));
    }
}
