//! Prequential runtime calibration, independent of placement and queue order.
//!
//! Each stream is a sequence of independent runs, with one completion before the
//! next admission. The trained streams begin with the same 192 disjoint, unscored
//! runs. They learn from uncensored completions only. In the cold stress test
//! every request is five times the intrinsic duration and the untrained prior
//! is centered on the raw request, deliberately disabling the cold GP offset.
//!
//! The latent process integrates work at a load-dependent service rate. The
//! filters see only the request, elapsed time, load and noisy sensors. Sampling
//! times depend on the request, never the eventual end. True elapsed quartiles
//! select scoring instants only. No sample after the scoring instant is used.

use crate::advice::Request;
use crate::filter::{Estimate, Filter, Method, Observation};
use crate::gp::{Gp, quantile};
use crate::workload::{self, Job, Shape};
use purr_sim::rng::Rng;
use std::io::{self, Write};

pub(crate) mod follow;

pub(crate) const HEADER: &str = "seed,scenario,estimator,elapsed_pct,size,jobs,censored,log_rmse,mae_s,cover80,cover95,crps_s,nees_intrinsic,nis_per_dim,nis_variance,nis_lag1,nis_n,fallbacks";

const SIZES: [&str; 4] = ["all", "small", "medium", "wide"];
const METHODS: [(&str, Option<Method>); 6] = [
    ("limit", None),
    ("gp", None),
    ("linear", Some(Method::Linear)),
    ("ekf", Some(Method::Ekf)),
    ("iekf", Some(Method::Iekf)),
    ("ieks", Some(Method::Ieks)),
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Case {
    Cold,
    Normal,
    Contention,
    Gaps,
    Shift,
}

struct Run {
    request: Request,
    intrinsic: f64,
    stop: f64,
    censored: bool,
    samples: Vec<Observation>,
}

fn unit(rng: &mut Rng) -> f64 {
    ((rng.bits() >> 12) as f64 + 0.5) / (1_u64 << 52) as f64
}

fn normal(rng: &mut Rng) -> f64 {
    libm::sqrt(-2.0 * libm::log(unit(rng))) * libm::cos(std::f64::consts::TAU * unit(rng))
}

fn simulate(job: &Job, case: Case, seed: u64) -> Run {
    // Independent streams prevent a slower job from changing the next job's noise.
    let mut rng = Rng::new(seed ^ (job.id as u64).wrapping_mul(0xcc60_77b3_3c42_94ab));
    let request = Request {
        id: job.id,
        submit: job.submit,
        nodes: job.nodes,
        limit: if case == Case::Cold {
            job.actual * 5
        } else {
            job.limit
        },
        signature: job.signature,
    };
    // The post-training shift affects duration without changing any input feature.
    let intrinsic = job.actual as f64 * if case == Case::Shift { 1.8 } else { 1.0 };
    let limit = request.limit as f64;
    let cadence = (limit / 144.0).ceil().max(5.0);
    let steepness = 0.7 + 1.2 * unit(&mut rng);
    let mut samples = Vec::new();
    let mut elapsed = 0.0;
    let mut work = 0.0;
    let mut pressure = 0.0;
    // A correlated, quadratic load response and integrated progress deliberately
    // differ from the model's instantaneous log-logistic observation equation.
    for tick in 1..=144 {
        let pulse = matches!(case, Case::Contention | Case::Gaps) && (4..=10).contains(&tick);
        let load = if pulse { 0.87 } else { 0.06 } + 0.12 * unit(&mut rng);
        pressure = (0.68 * pressure + 0.32 * load * load + 0.025 * normal(&mut rng)).max(0.0);
        let speed = 1.0 / (1.0 + 1.7 * pressure);
        let next = (elapsed + cadence).min(limit);
        let remaining = (intrinsic - work) / speed;
        if remaining <= next - elapsed {
            return Run {
                request,
                intrinsic,
                stop: elapsed + remaining,
                censored: false,
                samples,
            };
        }
        if next >= limit {
            break;
        }
        work += (next - elapsed) * speed;
        elapsed = next;
        let fraction = work / intrinsic;
        let curve = 1.0 / (1.0 + libm::pow(fraction, -steepness) / 19.0);
        let progress = (curve + 0.04 * normal(&mut rng)).clamp(0.001, 0.999);
        let throughput = (speed + 0.07 * normal(&mut rng)).clamp(0.01, 1.5);
        let miss_progress = rng.percent(20);
        let miss_rate = rng.percent(30);
        samples.push(Observation {
            elapsed,
            load,
            progress: (case != Case::Gaps || !(pulse || miss_progress)).then_some(progress),
            throughput: (case != Case::Gaps || !(pulse || miss_rate)).then_some(throughput),
        });
    }
    Run {
        request,
        intrinsic,
        stop: limit,
        censored: true,
        samples,
    }
}

fn learn(gp: &mut Gp, run: &Run) {
    if !run.censored {
        let j = run.request;
        gp.observe(j.signature, j.features(), run.stop, j.limit as f64);
    }
}

#[derive(Default, Clone, Copy)]
struct Score {
    jobs: usize,
    censored: usize,
    log_squared: f64,
    absolute: f64,
    cover80: usize,
    cover95: usize,
    crps: f64,
    nees: f64,
    nis_n: usize,
    nis: f64,
    nis2: f64,
    // Sufficient statistics for within-job adjacent NIS correlation.
    pairs: [f64; 6],
    fallbacks: usize,
}

impl Score {
    fn observe(&mut self, estimate: Estimate, previous: Option<f64>) {
        self.fallbacks += usize::from(estimate.fallback);
        if let Some(y) = estimate.nis {
            self.nis_n += 1;
            self.nis += y;
            self.nis2 += y * y;
            if let Some(x) = previous {
                for (sum, value) in self.pairs.iter_mut().zip([1.0, x, y, x * x, y * y, x * y]) {
                    *sum += value;
                }
            }
        }
    }

    fn score(
        buckets: &mut [Self; 4],
        size: usize,
        run: &Run,
        elapsed: f64,
        estimate: Option<Estimate>,
        q: impl Fn(f64) -> f64,
    ) {
        let truth = run.stop - elapsed;
        let median = q(0.5);
        let log_squared = (median.max(1e-9).ln() - truth.ln()).powi(2);
        let cover80 = usize::from(truth <= q(0.80));
        let cover95 = usize::from(truth <= q(0.95));
        // CRPS = twice the integral of pinball loss, using 32 midpoint quantiles.
        let mut crps = 0.0;
        for i in 0..32 {
            let p = (f64::from(i) + 0.5) / 32.0;
            let error = truth - q(p);
            crps += (p * error - error.min(0.0)) / 16.0;
        }
        // Reuse the same quantile inversions for the overall and size summaries.
        for index in [0, size] {
            let score = &mut buckets[index];
            score.jobs += 1;
            score.censored += usize::from(run.censored);
            score.log_squared += log_squared;
            score.absolute += (median - truth).abs();
            score.cover80 += cover80;
            score.cover95 += cover95;
            score.crps += crps;
            if let Some(e) = estimate {
                score.nees += (e.intrinsic - run.intrinsic.ln()).powi(2) / e.intrinsic_variance;
            }
        }
    }

    fn write(&self, out: &mut dyn Write, filtered: bool) -> io::Result<()> {
        let n = self.jobs as f64;
        let samples = self.nis_n as f64;
        let [m, sx, sy, xx, yy, xy] = self.pairs;
        let denominator = ((m * xx - sx * sx).max(0.0) * (m * yy - sy * sy).max(0.0)).sqrt();
        let optional = |v: Option<f64>| v.map(|x| format!("{x:.8}")).unwrap_or_default();
        let nees = optional(filtered.then_some(self.nees / n));
        let nis = if samples > 0.0 {
            optional(Some(self.nis / samples))
        } else {
            String::new()
        };
        let variance = optional(
            (samples > 1.0)
                .then(|| ((self.nis2 - self.nis * self.nis / samples) / (samples - 1.0)).max(0.0)),
        );
        let lag = if m >= 2.0 && denominator > 0.0 {
            optional(Some((m * xy - sx * sy) / denominator))
        } else {
            String::new()
        };
        writeln!(
            out,
            "{},{},{:.8},{:.8},{:.8},{:.8},{:.8},{nees},{nis},{variance},{lag},{},{}",
            self.jobs,
            self.censored,
            (self.log_squared / n).sqrt(),
            self.absolute / n,
            self.cover80 as f64 / n,
            self.cover95 as f64 / n,
            self.crps / n,
            self.nis_n,
            self.fallbacks
        )
    }
}

fn evaluate(run: &Run, prior: (f64, f64), scores: &mut [[[Score; 4]; 4]; 6]) {
    let size = match run.request.nodes {
        1..=2 => 1,
        3..=8 => 2,
        _ => 3,
    };
    let limit = run.request.limit as f64;
    for (by_quarter, (name, method)) in scores.iter_mut().zip(METHODS) {
        let mut filter = method.map(|m| Filter::new(m, prior.0, prior.1, 16));
        let mut observations = run.samples.iter().peekable();
        let mut previous_nis = None;
        for (quarter, buckets) in by_quarter.iter_mut().enumerate() {
            let elapsed = run.stop * (quarter as f64 / 4.0);
            if let Some(f) = &mut filter {
                // Innovations are counted once, in the interval ending at this quartile.
                while let Some(obs) = observations.next_if(|o| o.elapsed <= elapsed) {
                    let result = f.observe(*obs);
                    for index in [0, size] {
                        buckets[index].observe(result, previous_nis);
                    }
                    previous_nis = result.nis;
                }
            }
            let estimate = filter.as_ref().map(Filter::estimate);
            let (mu, variance) = estimate.map_or(prior, |e| (e.mu, e.variance));
            let predict = |p| {
                if name == "limit" {
                    limit - elapsed
                } else {
                    quantile(mu, variance, elapsed, limit, p)
                }
            };
            Score::score(buckets, size, run, elapsed, estimate, predict);
        }
    }
}

/// Emit aggregate rows only. NEES is scalar for intrinsic log duration. NIS
/// is per observed channel before assimilation. Its lag statistic concerns
/// squared innovations, not signed residuals. Unavailable diagnostics are blank.
pub(crate) fn write(out: &mut dyn Write, seed: u64, count: usize) -> io::Result<()> {
    let jobs = workload::generate(Shape::Mixed, seed, count, 64, 1.0);
    if jobs.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid calibration size",
        ));
    }
    let warm_seed = seed ^ 0xb75a_2011_d785_11b1;
    let mut trained = Gp::new(64, 64);
    for job in workload::generate(Shape::Mixed, warm_seed, 192, 64, 1.0) {
        learn(&mut trained, &simulate(&job, Case::Normal, warm_seed));
    }
    for (name, case) in [
        ("cold_5x", Case::Cold),
        ("trained", Case::Normal),
        ("trained_contention", Case::Contention),
        ("trained_gaps", Case::Gaps),
        ("trained_shift", Case::Shift),
    ] {
        let mut scores = [[[Score::default(); 4]; 4]; 6];
        let mut gp = trained.clone();
        for job in &jobs {
            let run = simulate(job, case, seed);
            let j = run.request;
            let prior = if case == Case::Cold {
                ((j.limit as f64).ln(), 1.1)
            } else {
                gp.predict(j.signature, j.features(), j.limit as f64)
            };
            evaluate(&run, prior, &mut scores);
            if case != Case::Cold {
                learn(&mut gp, &run);
            }
        }
        for ((estimator, method), by_quarter) in METHODS.into_iter().zip(scores) {
            for (quartile, by_size) in by_quarter.into_iter().enumerate() {
                for (size, score) in SIZES.into_iter().zip(by_size) {
                    if score.jobs > 0 {
                        write!(out, "{seed},{name},{estimator},{},{size},", quartile * 25)?;
                        score.write(out, method.is_some())?;
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paired_sensor_dropout_never_changes_truth_or_future_noise() {
        for j in workload::generate(Shape::Mixed, 123, 24, 64, 1.0) {
            let a = simulate(&j, Case::Contention, 456);
            let b = simulate(&j, Case::Gaps, 456);
            assert_eq!(a.stop, b.stop);
            assert_eq!(a.samples.len(), b.samples.len());
            for (left, right) in a.samples.iter().zip(b.samples) {
                assert_eq!(left.elapsed, right.elapsed);
                assert_eq!(left.load, right.load);
                assert!(right.progress.is_none() || right.progress == left.progress);
                assert!(right.throughput.is_none() || right.throughput == left.throughput);
            }
        }
    }

    #[test]
    fn point_forecast_crps_is_absolute_error_and_has_no_innovations() {
        let job = Job {
            id: 0,
            submit: 0,
            nodes: 2,
            limit: 300,
            actual: 60,
            signature: 1,
            group: 0,
        };
        let run = simulate(&job, Case::Cold, 99);
        let mut buckets = [Score::default(); 4];
        Score::score(&mut buckets, 1, &run, 0.0, None, |_| 300.0);
        let score = buckets[0];
        assert_eq!(score.crps, buckets[1].crps);
        assert_eq!(buckets[2].jobs, 0);
        assert!((score.crps - score.absolute).abs() < 1e-9);
        assert_eq!(score.nis_n, 0);
    }

    #[test]
    fn calibration_reports_all_methods_without_nonfinite_output() -> io::Result<()> {
        let mut csv = Vec::new();
        write(&mut csv, 2027, 3)?;
        let output = String::from_utf8(csv).map_err(io::Error::other)?;
        assert_eq!(
            output.lines().filter(|l| l.contains(",all,")).count(),
            5 * 6 * 4
        );
        for line in output.lines() {
            assert_eq!(line.split(',').count(), HEADER.split(',').count());
            assert!(!line.contains("NaN") && !line.contains("inf"));
        }
        Ok(())
    }
}
