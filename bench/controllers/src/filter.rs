//! Causal runtime estimates. Every method sees the same progress and throughput observations.
//! A state contains log intrinsic duration, log curve steepness and log slowdown.
//! The duration denotes 95% progress at zero slowdown. It is not the sigmoid midpoint.

use std::array::from_fn;

#[cfg(test)]
mod tests;

type V = [f64; 3];
type M = [V; 3];

const Q: V = [1e-4, 2e-3, 1.5e-2];
const R: [f64; 2] = [2e-3, 5e-3];
const LOGIT_END: f64 = 2.944_438_979_166_440_3; // ln(19)
const MAX_LAG: usize = 64;
const MAX_STEPS: usize = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Method {
    Linear,
    Ekf,
    Iekf,
    Ieks,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Observation {
    pub elapsed: f64,
    pub load: f64,
    pub progress: Option<f64>,
    pub throughput: Option<f64>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Estimate {
    /// Mean and variance in log seconds, including contention.
    pub mu: f64,
    pub variance: f64,
    pub intrinsic: f64,
    pub intrinsic_variance: f64,
    /// Innovation squared, divided by observation dimension, before assimilation.
    pub nis: Option<f64>,
    pub iterations: usize,
    pub fallback: bool,
}

#[derive(Clone, Copy, Debug)]
struct Belief {
    x: V,
    cov: M,
}

#[derive(Clone, Copy, Debug)]
struct Point {
    obs: Observation,
    x: V,
    r_scale: f64,
}

#[derive(Clone, Copy)]
struct Row {
    residual: f64,
    h: V,
    noise: f64,
}

/// A causal heuristic. Persistence is evidence of a possible shift, not an
/// identification of its cause. One isolated innovation only changes R.
#[derive(Clone, Copy, Debug)]
struct Adaptation {
    nis: f64,
    square: f64,
    lag: f64,
    previous: Option<f64>,
}

impl Adaptation {
    const INITIAL: Self = Self {
        nis: 1.0,
        square: 1.0,
        lag: 0.0,
        previous: None,
    };

    fn record(&mut self, normalized_nis: Option<f64>, progress_z: Option<f64>) {
        let Some(nis) = normalized_nis.filter(|s| s.is_finite() && *s >= 0.0) else {
            self.previous = None;
            return;
        };
        if progress_z.is_some_and(|v| !v.is_finite()) {
            self.previous = None;
            return;
        }
        let blend = |old: f64, new: f64| old + 0.1 * (new - old);
        self.nis = blend(self.nis, nis.min(25.0));
        let z = progress_z.map(|v| v.clamp(-8.0, 8.0));
        if let Some(current) = z {
            self.square = blend(self.square, current * current);
            if let Some(previous) = self.previous {
                self.lag = blend(self.lag, current * previous);
            }
        }
        // Throughput contributes to the joint NIS but never fills a gap in progress.
        self.previous = z;
    }

    fn scales(self) -> (f64, f64, f64) {
        let rho = (self.lag / self.square.max(1e-12)).clamp(-1.0, 1.0);
        let ratio = self.nis.clamp(1.0, 8.0);
        if ratio > 1.25 && rho > 0.25 {
            (ratio, 1.0 + 0.25 * (ratio - 1.0), ratio.min(4.0))
        } else {
            (1.0, ratio, 1.0)
        }
    }
}

fn dot(x: V, y: V) -> f64 {
    x[0] * y[0] + x[1] * y[1] + x[2] * y[2]
}

fn mv(m: M, v: V) -> V {
    m.map(|r| dot(r, v))
}

fn sub(a: V, b: V) -> V {
    from_fn(|i| a[i] - b[i])
}

fn shift(x: V, d: V, scale: f64) -> V {
    from_fn(|i| x[i] + scale * d[i])
}

fn diag(v: V) -> M {
    from_fn(|i| from_fn(|j| if i == j { v[i] } else { 0.0 }))
}

/// Cholesky solve. Reject a failed pivot instead of manufacturing an inverse.
fn solve(m: M, b: V) -> Option<V> {
    let l00 = m[0][0].sqrt();
    let l10 = m[1][0] / l00;
    let l20 = m[2][0] / l00;
    let l11 = (m[1][1] - l10 * l10).sqrt();
    let l21 = (m[2][1] - l20 * l10) / l11;
    let l22 = (m[2][2] - l20 * l20 - l21 * l21).sqrt();
    let y0 = b[0] / l00;
    let y1 = (b[1] - l10 * y0) / l11;
    let y2 = (b[2] - l20 * y0 - l21 * y1) / l22;
    let x2 = y2 / l22;
    let x1 = (y1 - l21 * x2) / l11;
    let x0 = (y0 - l10 * x1 - l20 * x2) / l00;
    let x = [x0, x1, x2];
    x.into_iter().all(f64::is_finite).then_some(x)
}

fn sigmoid(x: f64) -> f64 {
    let e = (-x.abs()).exp();
    if x < 0.0 {
        e / (1.0 + e)
    } else {
        1.0 / (1.0 + e)
    }
}

/// One transition per sampling interval. The Jacobian is diagonal.
fn dynamics(x: V, load: f64, linear: bool) -> (V, V) {
    let c = if linear { 0.0 } else { x[2] };
    let soft = c.max(0.0) + (-c.abs()).exp().ln_1p();
    let u = load * soft;
    let derivative = if linear {
        0.0
    } else {
        load * sigmoid(c) / (1.0 + u)
    };
    (
        [x[0], 0.9 * x[1], 0.85 * x[2] + 0.25 * u.ln_1p()],
        [1.0, 0.9, 0.85 + 0.25 * derivative],
    )
}

fn predict(previous: Belief, at: V, load: f64, linear: bool, q_scale: f64) -> (Belief, V) {
    let (fx, f) = dynamics(at, load, linear);
    let x = from_fn(|i| fx[i] + f[i] * (previous.x[i] - at[i]));
    let cov = from_fn(|i| {
        from_fn(|j| f[i] * previous.cov[i][j] * f[j] + if i == j { Q[i] * q_scale } else { 0.0 })
    });
    (Belief { x, cov }, f)
}

fn rows(at: V, obs: Observation, linear: bool, r_scale: f64) -> [Option<Row>; 2] {
    let progress = obs.progress.map(|value| {
        if linear {
            // Fixed unit steepness. Propagate noise through the inverse observation.
            let u = value.clamp(1e-6, 1.0 - 1e-6);
            Row {
                residual: obs.elapsed.ln() + LOGIT_END - (u / (1.0 - u)).ln() - at[0] - at[2],
                h: [1.0, 0.0, 1.0],
                noise: R[0] / (u * (1.0 - u)).powi(2),
            }
        } else {
            let k = at[1].exp();
            let z = k * (obs.elapsed.ln() - at[0] - at[2]);
            let p = sigmoid(LOGIT_END + z);
            let dp = p * (1.0 - p);
            Row {
                residual: value - p,
                h: [-k * dp, z * dp, -k * dp],
                noise: R[0] * r_scale,
            }
        }
    });
    let throughput = obs.throughput.map(|value| {
        if linear {
            let u = value.clamp(1e-6, 11.0 - 1e-6);
            Row {
                residual: (1.1 / u - 0.1).ln() - at[2],
                h: [0.0, 0.0, 1.0],
                noise: R[1] / (u * (1.0 - u / 11.0)).powi(2),
            }
        } else {
            let e = at[2].exp();
            let eta = 1.1 / (e + 0.1);
            Row {
                residual: value - eta,
                h: [0.0, 0.0, -eta * e / (e + 0.1)],
                noise: R[1] * r_scale,
            }
        }
    });
    [progress, throughput]
}

/// Independent noise permits two sequential scalar Joseph updates with Jacobians
/// fixed at the same point. The whitened innovations sum to the joint NIS.
fn correct(
    mut prior: Belief,
    at: V,
    obs: Observation,
    linear: bool,
    r_scale: f64,
) -> (Belief, Option<f64>) {
    let mut nis = 0.0;
    let mut dims = 0;
    for Row { residual, h, noise } in rows(at, obs, linear, r_scale).into_iter().flatten() {
        let ph = mv(prior.cov, h);
        let s = dot(h, ph) + noise;
        let k = ph.map(|x| x / s);
        let innovation = residual - dot(h, sub(prior.x, at));
        nis += innovation * innovation / s;
        dims += 1;
        prior.x = shift(prior.x, k, innovation);
        let a: M = from_fn(|i| from_fn(|j| (if i == j { 1.0 } else { 0.0 }) - k[i] * h[j]));
        let ap = a.map(|row| mv(prior.cov, row));
        let joseph: M = from_fn(|i| from_fn(|j| dot(ap[i], a[j]) + noise * k[i] * k[j]));
        prior.cov = from_fn(|i| from_fn(|j| (joseph[i][j] + joseph[j][i]) * 0.5));
    }
    (prior, (dims != 0).then(|| nis / f64::from(dims)))
}

#[derive(Clone, Copy)]
struct Stage {
    predicted: Belief,
    filtered: Belief,
    derivative: V,
    delta: V,
}

/// Solve the linearized trajectory problem with one affine forward filter and
/// one backward RTS pass. Only the current time needs a marginal covariance.
fn direction(anchor: Belief, points: &[Point], stages: &mut Vec<Stage>) -> Option<M> {
    stages.clear();
    for (i, p) in points.iter().enumerate() {
        let (predicted, derivative) = if i == 0 {
            (anchor, [0.0; 3])
        } else {
            predict(
                stages[i - 1].filtered,
                points[i - 1].x,
                p.obs.load,
                false,
                1.0,
            )
        };
        let filtered = correct(predicted, p.x, p.obs, false, p.r_scale).0;
        stages.push(Stage {
            predicted,
            filtered,
            derivative,
            delta: [0.0; 3],
        });
    }
    let last = stages.last()?.filtered;
    let mut smoothed = last.x;
    for i in (0..points.len()).rev() {
        if let Some(next) = stages.get(i + 1) {
            let q = solve(next.predicted.cov, sub(smoothed, next.predicted.x))?;
            let weighted = from_fn(|k| next.derivative[k] * q[k]);
            let step = mv(stages[i].filtered.cov, weighted);
            smoothed = shift(stages[i].filtered.x, step, 1.0);
        }
        stages[i].delta = sub(smoothed, points[i].x);
    }
    Some(last.cov)
}

fn cost(anchor: Belief, points: &[Point], stages: &[Stage], scale: f64) -> Option<f64> {
    let mut prev = anchor.x;
    let mut total = 0.0;
    for (i, (p, s)) in points.iter().zip(stages).enumerate() {
        let x = shift(p.x, s.delta, scale);
        if i == 0 {
            let r = sub(x, anchor.x);
            total += dot(r, solve(anchor.cov, r)?);
        } else {
            let r = sub(x, dynamics(prev, p.obs.load, false).0);
            total += dot(r, from_fn(|j| r[j] / Q[j]));
        }
        for row in rows(x, p.obs, false, p.r_scale).into_iter().flatten() {
            total += row.residual.powi(2) / row.noise;
        }
        prev = x;
    }
    Some(total * 0.5)
}

fn slope(anchor: Belief, points: &[Point], stages: &[Stage]) -> Option<f64> {
    let mut value = dot(
        solve(anchor.cov, sub(points[0].x, anchor.x))?,
        stages[0].delta,
    );
    for (i, (p, s)) in points.iter().zip(stages).enumerate() {
        for row in rows(p.x, p.obs, false, p.r_scale).into_iter().flatten() {
            value -= row.residual * dot(row.h, s.delta) / row.noise;
        }
        if i > 0 {
            let residual = sub(p.x, dynamics(points[i - 1].x, p.obs.load, false).0);
            let d = from_fn(|j| (s.delta[j] - s.derivative[j] * stages[i - 1].delta[j]) / Q[j]);
            value += dot(residual, d);
        }
    }
    Some(value)
}

/// Length one is the prior-anchored iterated update. The prior is never
/// replaced by an intermediate posterior during the line search.
fn iterate(
    anchor: Belief,
    points: &mut [Point],
    stages: &mut Vec<Stage>,
) -> Option<(Belief, usize)> {
    let mut steps = 0;
    for _ in 0..MAX_STEPS {
        direction(anchor, points, stages)?;
        let small = stages
            .iter()
            .all(|s| s.delta.iter().all(|v| v.abs() < 1e-7));
        let derivative = slope(anchor, points, stages)?;
        if small || derivative.abs() <= 1e-13 {
            break;
        }
        if !derivative.is_finite() || derivative >= 0.0 {
            return None;
        }
        let now = cost(anchor, points, stages, 0.0)?;
        let mut alpha = 1.0;
        let mut accepted = false;
        for _ in 0..12 {
            let trial = cost(anchor, points, stages, alpha)?;
            if trial.is_finite() && trial <= now + 1e-4 * alpha * derivative {
                accepted = true;
                break;
            }
            alpha *= 0.5;
        }
        if !accepted {
            return None;
        }
        for (p, stage) in points.iter_mut().zip(stages.iter()) {
            p.x = shift(p.x, stage.delta, alpha);
        }
        steps += 1;
    }
    let cov = direction(anchor, points, stages)?;
    Some((
        Belief {
            x: points.last()?.x,
            cov,
        },
        steps,
    ))
}

/// Fixed lag counts observations, including the newest sample. Only IEKS
/// keeps a history. Reuse the same scratch space on every solve.
pub(crate) struct Filter {
    method: Method,
    anchor: Belief,
    state: Belief,
    window: Vec<Point>,
    stages: Vec<Stage>,
    last: Option<f64>,
    lag: usize,
    estimate: Estimate,
    adaptation: Option<Adaptation>,
}

fn readout(state: Belief, nis: Option<f64>, iterations: usize, fallback: bool) -> Estimate {
    let h = [1.0, 0.0, 1.0];
    Estimate {
        mu: dot(state.x, h),
        variance: dot(h, mv(state.cov, h)),
        intrinsic: state.x[0],
        intrinsic_variance: state.cov[0][0],
        nis,
        iterations,
        fallback,
    }
}

impl Filter {
    pub(crate) fn new(method: Method, mu: f64, variance: f64, lag: usize) -> Self {
        let valid = mu.is_finite() && variance.is_finite() && variance > 0.0 && mu.abs() < 700.0;
        let (mu, v) = if valid {
            (mu, variance.clamp(1e-6, 100.0))
        } else {
            (60_f64.ln(), 1.0)
        };
        let c = (v * 0.2).min(0.04);
        let prior = Belief {
            x: [mu, 0.0, 0.0],
            cov: diag([v - c, 0.2, c]),
        };
        let lag = if method == Method::Ieks {
            lag.clamp(1, MAX_LAG)
        } else {
            1
        };
        Self {
            method,
            anchor: prior,
            state: prior,
            window: Vec::new(),
            stages: Vec::new(),
            last: None,
            lag,
            estimate: readout(prior, None, 0, !valid),
            adaptation: None,
        }
    }

    pub(crate) fn adaptive(method: Method, mu: f64, variance: f64) -> Self {
        let mut filter = Self::new(method, mu, variance, 16);
        if matches!(method, Method::Ekf | Method::Iekf) {
            filter.adaptation = Some(Adaptation::INITIAL);
        }
        filter
    }

    /// Multipliers for the next prediction's Q, next observation's R and
    /// a subsequent job's prior variance. Never inflate the current P twice.
    pub(crate) fn noise(&self) -> (f64, f64, f64) {
        self.adaptation.map_or((1.0, 1.0, 1.0), Adaptation::scales)
    }

    pub(crate) fn estimate(&self) -> Estimate {
        self.estimate
    }

    pub(crate) fn observe(&mut self, obs: Observation) -> Estimate {
        let valid = obs.elapsed.is_finite()
            && obs.elapsed > self.last.unwrap_or(0.0)
            && (0.0..=1.0).contains(&obs.load)
            && obs.progress.is_none_or(|p| (0.0..=1.0).contains(&p))
            && obs.throughput.is_none_or(|v| v > 0.0 && v < 11.0);
        if !valid {
            self.estimate = readout(self.state, None, 0, true);
            return self.estimate;
        }
        let linear = self.method == Method::Linear;
        // Freeze these values through every linearization and covariance solve.
        let (q_scale, r_scale, _) = self.noise();
        let prior = if self.last.is_none() {
            self.state
        } else {
            predict(self.state, self.state.x, obs.load, linear, q_scale).0
        };
        let (single, nis) = correct(prior, prior.x, obs, linear, r_scale);
        let result = match self.method {
            Method::Linear | Method::Ekf => Some((single, usize::from(nis.is_some()))),
            Method::Iekf | Method::Ieks => self.fit(prior, obs, r_scale),
        };
        self.last = Some(obs.elapsed);
        let fitted = result.filter(|(s, _)| {
            s.x.iter().all(|x| x.is_finite() && x.abs() < 700.0)
                && s.cov.iter().flatten().all(|v| v.is_finite())
                && solve(s.cov, [0.0; 3]).is_some()
        });
        if fitted.is_none() {
            // Keep the prediction only. A failed linearization cannot poison the next window.
            self.window.clear();
        }
        if let Some(adaptation) = &mut self.adaptation {
            // Use the pre-update residual and marginal innovation covariance,
            // never the posterior or a line-search residual.
            let z = rows(prior.x, obs, false, r_scale)[0].map(|row| {
                let s = dot(row.h, mv(prior.cov, row.h)) + row.noise;
                row.residual / s.sqrt()
            });
            adaptation.record(nis.filter(|_| fitted.is_some()), z);
        }
        let (state, steps) = fitted.unwrap_or((prior, 0));
        self.state = state;
        self.estimate = readout(
            state,
            nis.filter(|v| v.is_finite()),
            steps,
            fitted.is_none(),
        );
        self.estimate
    }

    fn fit(&mut self, prior: Belief, obs: Observation, r_scale: f64) -> Option<(Belief, usize)> {
        if self.lag == 1 {
            return iterate(
                prior,
                &mut [Point {
                    obs,
                    x: prior.x,
                    r_scale,
                }],
                &mut self.stages,
            );
        }
        if self.window.is_empty() {
            self.anchor = prior;
        }
        if self.window.len() == self.lag {
            // Move the prior past just the evicted observation. Starting with
            // a smoothed marginal here would count retained data twice.
            let old = self.window.remove(0);
            let mut outgoing = [Point {
                x: self.anchor.x,
                obs: old.obs,
                r_scale: old.r_scale,
            }];
            let causal = iterate(self.anchor, &mut outgoing, &mut self.stages)?.0;
            self.anchor = predict(causal, causal.x, self.window[0].obs.load, false, 1.0).0;
        }
        self.window.push(Point {
            obs,
            x: prior.x,
            r_scale,
        });
        iterate(self.anchor, &mut self.window, &mut self.stages)
    }
}
