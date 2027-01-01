//! Empirical wall time per operation, including clock overhead. Build all input
//! sequences outside the timed regions and report raw counts for small samples.

use crate::advice::{Advisor, Bus, Interval, Policy, Request, Snapshot, View};
use crate::control::{Controller, Feedback};
use crate::filter::{Filter, Method, Observation};
use crate::gp::Gp;
use std::hint::black_box;
use std::io::{self, Write};
use std::sync::Barrier;
use std::thread;
use std::time::Instant;

#[derive(Clone, Copy)]
struct Sample {
    ns: u128,
    steps: usize,
    fallbacks: usize,
}

fn samples(n: usize) -> Vec<Sample> {
    // The largest aggregate is four readers with 16,384 samples each.
    Vec::with_capacity(n.min(65_536))
}

fn measure<T>(f: impl FnOnce() -> T) -> (Sample, T) {
    let start = Instant::now();
    let output = black_box(f());
    let ns = start.elapsed().as_nanos();
    (
        Sample {
            ns,
            steps: 0,
            fallbacks: 0,
        },
        output,
    )
}

fn record(
    out: &mut dyn Write,
    operation: &str,
    size: usize,
    readers: usize,
    mut data: Vec<Sample>,
) -> io::Result<()> {
    let n = data.len();
    if n == 0 {
        return Err(io::Error::other("benchmark produced no samples"));
    }
    let rank = |per_mille: usize| (n * per_mille).div_ceil(1000) - 1;
    let mean = data.iter().map(|s| s.ns).sum::<u128>() as f64 / n as f64;
    let steps = data.iter().map(|s| s.steps).sum::<usize>() as f64 / n as f64;
    let fallbacks = data.iter().map(|s| s.fallbacks).sum::<usize>();
    data.sort_unstable_by_key(|s| s.steps);
    let p99_steps = data[rank(990)].steps;
    data.sort_unstable_by_key(|s| s.ns);
    let tail = if n >= 1000 {
        data[rank(999)].ns.to_string()
    } else {
        String::new()
    };
    writeln!(
        out,
        "{operation},{size},{readers},{n},{mean:.2},{},{},{tail},{},{steps:.3},{p99_steps},{fallbacks}",
        data[rank(500)].ns,
        data[rank(990)].ns,
        data[n - 1].ns
    )
}

fn snapshot(size: usize, generation: u32) -> Snapshot {
    Snapshot {
        epoch: u64::from(generation),
        at: u64::from(generation) * 30,
        priorities: (0..size).map(|i| (i, generation)).collect(),
    }
}

fn reads(out: &mut dyn Write, size: usize, readers: usize, n: usize) -> io::Result<()> {
    let bus = Bus::default();
    bus.publish(snapshot(size, 1));
    let barrier = Barrier::new(readers);
    let ids: Vec<_> = (0..n).map(|i| i * 7919 % size).collect();
    let all = thread::scope(|scope| {
        let handles: Vec<_> = (0..readers)
            .map(|thread_id| {
                let (bus, barrier, ids) = (&bus, &barrier, &ids);
                scope.spawn(move || {
                    let lookup = |&key: &usize| {
                        let g = bus.read();
                        g.as_ref()
                            .as_ref()
                            .and_then(|s| s.lookup(31, 1, 30, black_box(key)))
                    };
                    let mut samples = samples(n);
                    for id in ids.iter().take(256) {
                        black_box(lookup(id));
                    }
                    barrier.wait();
                    for i in 0..n {
                        let id = &ids[(i + thread_id * 31) % n];
                        let (latency, result) = measure(|| lookup(id));
                        if result != Some(1) {
                            return Err(io::Error::other("snapshot lookup mismatch"));
                        }
                        samples.push(latency);
                    }
                    Ok(samples)
                })
            })
            .collect();
        let mut all = samples(n.saturating_mul(readers));
        for h in handles {
            all.extend(
                h.join()
                    .map_err(|_| io::Error::other("snapshot reader stopped"))??,
            );
        }
        Ok::<_, io::Error>(all)
    })?;
    record(out, "snapshot_lookup", size, readers, all)
}

fn gp(out: &mut dyn Write, points: usize, n: usize) -> io::Result<()> {
    const SIGNATURES: usize = 1000;
    let mut gp = Gp::new(points, SIGNATURES);
    let feature = |i: usize| {
        [
            ((i % 16 + 1) as f64).ln_1p(),
            (i % 4) as f64,
            ((i % 128 + 2) as f64).ln(),
            3600_f64.ln(),
        ]
    };
    for sig in 0..SIGNATURES {
        for k in 0..points {
            gp.observe(sig as u64, feature(k + sig), (600 + 8 * k) as f64, 3600.0);
        }
        black_box(gp.predict(sig as u64, feature(sig), 3600.0));
    }
    for update in [false, true] {
        let mut data = samples(n);
        for i in 0..n + 32 {
            let sig = (i * 491 % SIGNATURES) as u64;
            let x = feature(i);
            let actual = (700 + i % 500) as f64;
            let (sample, _) = measure(|| {
                if update {
                    gp.observe(sig, x, actual, 3600.0);
                }
                gp.predict(sig, x, 3600.0)
            });
            if i >= 32 {
                data.push(sample);
            }
        }
        let name = if update {
            "gp_observe_refit_predict"
        } else {
            "gp_cached_predict"
        };
        record(out, name, points, 1, data)?;
    }
    Ok(())
}

fn observation(i: usize, length: usize) -> Observation {
    let elapsed = 600.0 * (i + 1) as f64 / (length + 1) as f64;
    let load = 0.5 + 0.35 * (i as f64 * 0.4).sin();
    let factor = 1.0 + 0.25 * load;
    Observation {
        elapsed,
        load,
        progress: Some(1.0 / (1.0 + 600.0 * factor / (19.0 * elapsed))),
        throughput: Some(1.1 / (factor + 0.1)),
    }
}

fn filters(out: &mut dyn Write, method: Method, lag: usize, quick: bool) -> io::Result<()> {
    let n = if quick { 128 } else { 1024 };
    let cold = if quick {
        8
    } else if lag == 1 {
        1024
    } else {
        100
    };
    let seed = || Filter::new(method, 1800_f64.ln(), 0.8, lag);
    let history: Vec<_> = (0..lag).map(|i| observation(i, lag)).collect();
    let mut data = samples(cold);
    for i in 0..cold + 3 {
        // Cold cost includes constructing a new estimator and ingesting
        // the whole prefix. Retain the work of every update in the count.
        let (mut sample, (steps, rejected)) = measure(|| {
            let mut f = seed();
            let (mut steps, mut rejected) = (0, 0);
            for &obs in black_box(&history) {
                let result = black_box(f.observe(obs));
                steps += result.iterations;
                rejected += usize::from(result.fallback);
            }
            (steps, rejected)
        });
        if i >= 3 {
            sample.steps = steps;
            sample.fallbacks = rejected;
            data.push(sample);
        }
    }
    record(out, &format!("{method:?}_cold_replay"), lag, 1, data)?;
    let mut f = seed();
    let mut data = samples(n);
    let length = lag + n;
    for i in 0..length {
        let obs = observation(i, length);
        let (mut sample, result) = measure(|| f.observe(obs));
        if i >= lag {
            sample.steps = result.iterations;
            sample.fallbacks = usize::from(result.fallback);
            data.push(sample);
        }
    }
    record(out, &format!("{method:?}_append"), lag, 1, data)
}

fn feedback(out: &mut dyn Write, n: usize) -> io::Result<()> {
    for mode in [Feedback::Pid, Feedback::Mpc] {
        let mut controller = Controller::new(mode, 300.0);
        let mut data = samples(n);
        for i in 0..n + 64 {
            let wait = 300.0 + 180.0 * (i as f64 * 0.03).sin();
            let (sample, _) = measure(|| controller.step(30.0, wait, 2.0, 0.4));
            if i >= 64 {
                data.push(sample);
            }
        }
        record(out, &format!("{mode:?}_step"), 1, 1, data)?;
    }
    Ok(())
}

fn tick(out: &mut dyn Write, quick: bool) -> io::Result<()> {
    const JOBS: usize = 10_000;
    let request = |id: usize| Request {
        id,
        submit: 0,
        nodes: 1,
        limit: 3600,
        signature: (id % 128) as u64,
    };
    let pending: Vec<_> = (JOBS..2 * JOBS).map(request).collect();
    let mut advisor = Advisor::new(Policy::Full, JOBS);
    let bus = Bus::default();
    for id in 2 * JOBS..2 * JOBS + 128 * 16 {
        advisor.ended(request(id), Some(600 + (id % 311) as u64));
    }
    let n = if quick { 3 } else { 20 };
    let warmup = 16;
    let mut data = samples(n);
    for i in 0..warmup + n {
        let obs = observation(i, warmup + n);
        let running: Vec<_> = (0..JOBS).map(|id| (request(id), obs)).collect();
        let view = View {
            now: obs.elapsed.ceil() as u64,
            epoch: 1,
            healthy: JOBS,
            pending: &pending,
            running: &running,
            slowdown: 1.8,
            interval: Interval {
                seconds: 600.0 / (warmup + n + 1) as f64,
                service: JOBS as f64 * 600.0 / (warmup + n + 1) as f64,
                ..Interval::default()
            },
        };
        let before = (advisor.corrections, advisor.rejected);
        let (mut sample, ()) = measure(|| bus.publish(advisor.advise(black_box(view))));
        if i >= warmup {
            sample.steps = advisor.corrections - before.0;
            sample.fallbacks = advisor.rejected - before.1;
            data.push(sample);
        }
    }
    record(out, "full_tick_active_and_pending_each", JOBS, 1, data)
}

pub(crate) fn run(out: &mut dyn Write, quick: bool) -> io::Result<()> {
    writeln!(
        out,
        "operation,size,readers,samples,mean_ns,p50_ns,p99_ns,p999_ns,max_ns,mean_iterations,p99_iterations,fallbacks"
    )?;
    // Cost of the same clocks and black_box, reported separately and never subtracted.
    let n = if quick { 1024 } else { 16_384 };
    let mut base = samples(n);
    for i in 0..n + 32 {
        let (sample, _) = measure(|| black_box(i));
        if i >= 32 {
            base.push(sample);
        }
    }
    record(out, "clock_pair", 1, 1, base)?;
    for size in [100, 1000, 16_384] {
        for readers in [1, 4] {
            reads(out, size, readers, n)?;
        }
    }
    for size in [16, 32, 64] {
        gp(out, size, if quick { 128 } else { 2048 })?;
    }
    for method in [Method::Linear, Method::Ekf, Method::Iekf] {
        filters(out, method, 1, quick)?;
    }
    for lag in [16, 32, 64] {
        filters(out, Method::Ieks, lag, quick)?;
    }
    feedback(out, n)?;
    tick(out, quick)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::sync_channel;

    #[test]
    fn the_reader_can_hold_a_complete_snapshot_while_a_new_epoch_is_published() {
        let bus = Bus::default();
        bus.publish(snapshot(100, 1));
        let (publish, request) = sync_channel(0);
        let (sent, published) = sync_channel(0);
        thread::scope(|scope| {
            let producer = bus.clone();
            scope.spawn(move || {
                for epoch in request {
                    producer.publish(snapshot(100, epoch));
                    if sent.send(()).is_err() {
                        break;
                    }
                }
            });
            for generation in 1..=64 {
                let guard = bus.read();
                publish.send(generation + 1).unwrap();
                published.recv().unwrap();
                let old = guard.as_ref().as_ref().unwrap();
                let current = bus.read();
                let new = current.as_ref().as_ref().unwrap();
                let epoch = u64::from(generation);
                for id in 0..100 {
                    assert_eq!(old.lookup(old.at, epoch, 30, id), Some(generation));
                    assert_eq!(old.lookup(new.at, epoch + 1, 30, id), None);
                    assert_eq!(new.lookup(new.at + 31, epoch + 1, 30, id), None);
                    assert_eq!(new.lookup(new.at - 1, epoch + 1, 30, id), None);
                    assert_eq!(
                        new.lookup(new.at + 30, epoch + 1, 30, id),
                        Some(generation + 1)
                    );
                }
            }
            drop(publish);
        });
    }
}
