//! Advance the calibration state with one ticket per job after the outcome is known.
//! Scoring points never select the observation used to train that state.
use super::{Case, Gp, Method, Observation, Request, Run, Score, learn, simulate};
use crate::advice::valid_observation;
use crate::conformal::Online;
use crate::filter::Filter;
use crate::gp::quantile;
use crate::workload::{self, Shape};
use std::io::{self, Write};
use std::path::Path;

const METHODS: [(&str, Option<Method>); 3] = [
    ("gp", None),
    ("guarded_ekf", Some(Method::Ekf)),
    ("guarded_iekf", Some(Method::Iekf)),
];

struct Evaluator {
    method: Option<Method>,
    online: Online,
    scores: [Score; 4],
}

impl Evaluator {
    fn new(method: Option<Method>) -> Self {
        Self {
            method,
            online: Online::default(),
            scores: [Score::default(); 4],
        }
    }

    fn job(&mut self, run: &Run, prior: (f64, f64)) -> (f64, f64, f64) {
        let j = run.request;
        let limit = j.limit as f64;
        let halfway = run.stop * 0.5;
        let mut filter = self.method.map(|method| {
            Filter::adaptive(method, prior.0, prior.1 * self.online.scale(j.signature))
        });
        let mut half = filter.as_ref().map(Filter::estimate);
        let mut ticket = None;
        let mut last = None;
        if let Some(f) = &mut filter {
            for &observation in &run.samples {
                if observation.progress.is_none() && observation.throughput.is_none() {
                    continue;
                }
                let e = f.observe(observation);
                if ticket.is_none() && !e.fallback {
                    ticket = Some(
                        self.online
                            .issue(e.mu, e.variance, observation.elapsed, limit),
                    );
                }
                if observation.elapsed <= halfway {
                    self.scores[0].observe(e, last);
                    half = Some(e);
                    last = e.nis;
                }
            }
        }
        let (mu, var) = half.map_or(prior, |e| (e.mu, e.variance));
        let forecast = |p| quantile(mu, var, halfway, limit, self.online.level(p));
        let measured = (forecast(0.5), forecast(0.8), forecast(0.95));
        Score::score(&mut self.scores, 1, run, halfway, half, forecast);
        if let (Some(f), Some(ticket)) = (filter, ticket) {
            self.online
                .close(ticket, run.stop, j.signature, f.noise().2);
        }
        measured
    }
}

pub(crate) fn write(out: &mut dyn Write, diag: &mut dyn Write, seeds: usize) -> io::Result<()> {
    writeln!(out, "{}", super::HEADER)?;
    writeln!(
        diag,
        "seed,scenario,estimator,updates,excluded,final_upper_level"
    )?;
    for seed in 1001..1001 + seeds as u64 {
        let jobs = workload::generate(Shape::Mixed, seed, 192, 64, 1.0);
        let warm_seed = seed ^ 0xb75a_2011_d785_11b1;
        let mut trained = Gp::new(64, 64);
        for j in workload::generate(Shape::Mixed, warm_seed, 192, 64, 1.0) {
            learn(&mut trained, &simulate(&j, Case::Normal, warm_seed));
        }
        for (name, case) in [
            ("cold_5x", Case::Cold),
            ("trained", Case::Normal),
            ("trained_contention", Case::Contention),
            ("trained_gaps", Case::Gaps),
            ("trained_shift", Case::Shift),
        ] {
            let mut gp = trained.clone();
            let mut eval = METHODS.map(|(_, method)| Evaluator::new(method));
            for j in &jobs {
                let run = simulate(j, case, seed);
                let r = run.request;
                let prior = if case == Case::Cold {
                    ((r.limit as f64).ln(), 1.1)
                } else {
                    gp.predict(r.signature, r.features(), r.limit as f64)
                };
                for e in &mut eval {
                    e.job(&run, prior);
                }
                if case != Case::Cold {
                    learn(&mut gp, &run);
                }
            }
            for ((method, kind), eval) in METHODS.into_iter().zip(eval) {
                write!(out, "{seed},{name},{method},50,all,")?;
                eval.scores[0].write(out, kind.is_some())?;
                if kind.is_some() {
                    writeln!(
                        diag,
                        "{seed},{name},{method},{},{},{:.8}",
                        eval.online.used,
                        eval.online.clipped,
                        eval.online.level(0.8)
                    )?;
                }
            }
        }
    }
    Ok(())
}

/// Score instrumented tasks without passing their final durations into model inputs.
pub(crate) fn sensors(out: &mut dyn Write, path: &Path) -> io::Result<()> {
    let invalid = || io::Error::other("invalid or incomplete controlled sensor capture");
    let data = std::fs::read_to_string(path)?;
    let mut lines = data.lines();
    if lines.next() != Some("job,step,elapsed_s,progress,throughput,load,limit_s,actual_s") {
        return Err(invalid());
    }
    writeln!(
        out,
        "job,kind,estimator,observations,remaining_s,p50_s,p80_s,p95_s"
    )?;
    let mut gp = Gp::new(32, 2);
    let mut eval = METHODS.map(|(_, method)| Evaluator::new(method));
    for id in 0..12 {
        let mut samples: Vec<Observation> = Vec::new();
        let mut outcome = None;
        for step in 1..=23 {
            let mut row = lines.next().ok_or_else(invalid)?.split(',');
            let mut value = || {
                row.next()
                    .and_then(|x| x.parse::<f64>().ok())
                    .filter(|x| x.is_finite())
                    .ok_or_else(invalid)
            };
            if value()? != id as f64 || value()? != step as f64 {
                return Err(invalid());
            }
            let obs = Observation {
                elapsed: value()?,
                progress: Some(value()?),
                throughput: Some(value()?),
                load: value()?,
            };
            let limit = value()?;
            let actual = value()?;
            if row.next().is_some()
                || !valid_observation(&obs)
                || obs.elapsed <= 0.0
                || obs.elapsed >= actual
                || samples.last().is_some_and(|s| s.elapsed >= obs.elapsed)
                || actual > limit
                || limit != if id % 2 == 0 { 3.0 } else { 5.0 }
                || outcome.is_some_and(|v| v != (limit, actual))
            {
                return Err(invalid());
            }
            outcome = Some((limit, actual));
            samples.push(obs);
        }
        let (limit, stop) = outcome.ok_or_else(invalid)?;
        let kind = if id % 2 == 0 { "cpu" } else { "file" };
        let request = Request {
            id,
            submit: 0,
            nodes: 1,
            signature: (id % 2) as u64,
            limit: limit as u64,
        };
        let prior = gp.predict(request.signature, request.features(), limit);
        let observations = samples.iter().filter(|s| s.elapsed <= stop * 0.5).count();
        // Instrumentation provides a stop time but no latent uncontended duration.
        // Only the distribution of remaining time is reported.
        let run = Run {
            request,
            stop,
            intrinsic: stop,
            censored: false,
            samples,
        };
        for ((name, _), method) in METHODS.iter().zip(&mut eval) {
            let (a, b, c) = method.job(&run, prior);
            writeln!(
                out,
                "{id},{kind},{name},{observations},{:.9},{a:.9},{b:.9},{c:.9}",
                stop * 0.5
            )?;
        }
        learn(&mut gp, &run);
    }
    if lines.next().is_some() {
        return Err(invalid());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn future_readings_cannot_change_earlier_predictions() {
        let j = workload::generate(Shape::Mixed, 1001, 1, 32, 0.85).remove(0);
        let mut run = simulate(&j, Case::Contention, 1001);
        let base = ((j.limit as f64).ln(), 1.1);
        let mut eval = Evaluator::new(Some(Method::Iekf));
        let expected = eval.job(&run, base);
        let n = run.samples.len();
        run.samples.retain(|o| o.elapsed <= run.stop * 0.5);
        assert!(run.samples.len() < n);
        assert_eq!(expected, Evaluator::new(Some(Method::Iekf)).job(&run, base));
    }
}
