//! Bounded Gaussian process on log(actual runtime / requested limit).
//! Only finished, uncensored jobs belong in the training set.

use std::collections::{BTreeMap, VecDeque};
use std::f64::consts::{FRAC_1_SQRT_2, LN_2};

type Features = [f64; 4];
const POINTS: usize = 64;
const GLOBAL: usize = 512;
const SIGNAL: f64 = 0.85;
const NOISE: f64 = 0.12;
const COLD: f64 = 1.10;
const LOG_SQRT_TAU: f64 = 0.918_938_533_204_672_7;

fn matern(a: Features, b: Features) -> f64 {
    let scales = [1.5, 1.5, 2.0, 2.0];
    let r2 = (0..4)
        .map(|i| ((a[i] - b[i]) / scales[i]).powi(2))
        .sum::<f64>();
    if !r2.is_finite() {
        return 0.0;
    }
    let d = (3.0 * r2).sqrt();
    if d > 740.0 {
        0.0
    } else {
        SIGNAL * (1.0 + d) * (-d).exp()
    }
}

#[derive(Clone, Default)]
struct History {
    observations: VecDeque<(Features, f64)>,
    // L, L^-1 y and L^-1 1 do not depend on the global mean. Recenter
    // during prediction so a change of prior never invalidates other fits.
    lower: Vec<f64>,
    whitened: Vec<[f64; 2]>,
}

impl History {
    fn fit(&mut self) -> bool {
        let n = self.observations.len();
        self.lower.resize(n * n, 0.0);
        self.whitened.resize(n, [0.0; 2]);
        for i in 0..n {
            let (x, mut y) = self.observations[i];
            let mut one = 1.0;
            for j in 0..=i {
                let mut value = matern(x, self.observations[j].0);
                for k in 0..j {
                    value -= self.lower[i * n + k] * self.lower[j * n + k];
                }
                if i == j {
                    let diagonal = (value + NOISE).sqrt();
                    if !diagonal.is_finite() || diagonal <= 0.0 {
                        self.lower.clear();
                        return false;
                    }
                    self.lower[i * n + i] = diagonal;
                    self.whitened[i] = [y / diagonal, one / diagonal];
                } else {
                    let l = value / self.lower[j * n + j];
                    self.lower[i * n + j] = l;
                    y -= l * self.whitened[j][0];
                    one -= l * self.whitened[j][1];
                }
            }
        }
        true
    }

    fn predict(&mut self, x: Features, prior: f64) -> (f64, f64) {
        if self.lower.is_empty() && !self.fit() {
            return (prior, COLD);
        }
        let n = self.observations.len();
        let mut v = [0.0; POINTS];
        let mut mean = prior;
        let mut variance = SIGNAL + NOISE;
        for i in 0..n {
            let mut k = matern(self.observations[i].0, x);
            for (j, &solved) in v[..i].iter().enumerate() {
                k -= self.lower[i * n + j] * solved;
            }
            v[i] = k / self.lower[i * n + i];
            let [y, one] = self.whitened[i];
            mean += v[i] * (y - prior * one);
            variance -= v[i] * v[i];
        }
        // Predict a new observation. Even duplicate training points do
        // not eliminate independent noise on the next completion.
        (mean, variance.max(NOISE))
    }
}

#[derive(Clone)]
pub(crate) struct Gp {
    points: usize,
    signatures: usize,
    histories: BTreeMap<u64, History>,
    order: VecDeque<u64>,
    ratios: VecDeque<f64>,
    median: Option<f64>,
}

impl Gp {
    pub(crate) fn new(max_points: usize, max_signatures: usize) -> Self {
        Self {
            points: max_points.clamp(1, POINTS),
            signatures: max_signatures.clamp(1, 4096),
            histories: BTreeMap::new(),
            order: VecDeque::new(),
            ratios: VecDeque::new(),
            median: None,
        }
    }

    pub(crate) fn observe(&mut self, signature: u64, x: Features, actual: f64, limit: f64) {
        if !actual.is_finite()
            || actual <= 0.0
            || !limit.is_finite()
            || limit <= 0.0
            || !x.iter().all(|v| v.is_finite())
        {
            return;
        }
        let y = (actual / limit).clamp(1e-4, 1.05).ln();
        if self.ratios.len() == GLOBAL {
            self.ratios.pop_front();
        }
        self.ratios.push_back(y);
        self.median = None;
        if !self.histories.contains_key(&signature) {
            if self.order.len() == self.signatures
                && let Some(first) = self.order.pop_front()
            {
                self.histories.remove(&first);
            }
            self.order.push_back(signature);
        }
        let history = self.histories.entry(signature).or_default();
        if history.observations.len() == self.points {
            history.observations.pop_front();
        }
        history.observations.push_back((x, y));
        history.lower.clear();
    }

    fn prior(&mut self) -> f64 {
        *self.median.get_or_insert_with(|| {
            let n = self.ratios.len();
            if n < 10 {
                return -0.65;
            }
            let mut scratch = [0.0; GLOBAL];
            for (dest, &ratio) in scratch.iter_mut().zip(&self.ratios) {
                *dest = ratio;
            }
            let (lo, mid, _) = scratch[..n].select_nth_unstable_by(n / 2, f64::total_cmp);
            if n.is_multiple_of(2) {
                (*mid + lo.iter().copied().fold(f64::NEG_INFINITY, f64::max)) * 0.5
            } else {
                *mid
            }
        })
    }

    pub(crate) fn predict(&mut self, signature: u64, x: Features, limit: f64) -> (f64, f64) {
        if !limit.is_finite() || limit <= 0.0 {
            return (0.0, COLD);
        }
        let prior = self.prior();
        let (mean, variance) = if x.iter().all(|v| v.is_finite())
            && let Some(history) = self.histories.get_mut(&signature)
        {
            history.predict(x, prior)
        } else {
            (prior, COLD)
        };
        (limit.ln() + mean, variance)
    }
}

// Standard normal log survival and its negative logarithmic derivative.
// The continued fraction for the hazard avoids tail underflow.
fn hazard_tail(z: f64) -> f64 {
    let mut h = z;
    for k in (1..=16).rev() {
        h = z + f64::from(k) / h;
    }
    h
}

pub(crate) fn log_survival(z: f64) -> f64 {
    if z >= 8.0 {
        -0.5 * z * z - LOG_SQRT_TAU - hazard_tail(z).ln()
    } else {
        (0.5 * libm::erfc(z * FRAC_1_SQRT_2)).ln()
    }
}

fn inverse_log_survival(log_p: f64) -> f64 {
    let (target, sign) = if log_p > -LN_2 {
        ((-log_p.exp_m1()).ln(), -1.0)
    } else {
        (log_p, 1.0)
    };
    let mut z = (-2.0 * target).sqrt();
    for _ in 0..8 {
        let tail = log_survival(z);
        let hazard = (-0.5 * z * z - LOG_SQRT_TAU - tail).exp();
        let step = (tail - target) / hazard;
        z += step;
        if step.abs() < 1e-13 {
            break;
        }
    }
    z * sign
}

/// Quantile of min(T, limit) - elapsed given T > elapsed, in seconds.
/// Invert S(z) = (1-q) S(a), without approximating a truncated normal by
/// a Gaussian with the same moments or updating the filter itself.
pub(crate) fn quantile(mu: f64, variance: f64, elapsed: f64, limit: f64, q: f64) -> f64 {
    if !elapsed.is_finite() || !limit.is_finite() || elapsed >= limit || limit <= 0.0 {
        return 0.0;
    }
    let elapsed = elapsed.max(0.0);
    let cap = limit - elapsed;
    if !mu.is_finite() || !variance.is_finite() || variance < 0.0 || !q.is_finite() || q >= 1.0 {
        return cap;
    }
    if q <= 0.0 {
        return 0.0;
    }
    if variance == 0.0 {
        let t = mu.exp();
        return if t > elapsed {
            (t - elapsed).min(cap)
        } else {
            cap
        };
    }
    let sigma = variance.sqrt();
    let a = (elapsed.ln() - mu) / sigma;
    let log_fraction = (-q).ln_1p();
    let estimate = if a >= 8.0 {
        // Solve in d = z - a to avoid cancellation when survival is rare.
        let h = hazard_tail(a);
        let mut d = -log_fraction / h;
        for _ in 0..4 {
            let next = hazard_tail(a + d);
            let residual = -d * (a + 0.5 * d) - (next / h).ln() - log_fraction;
            d += residual / next;
        }
        elapsed * (sigma * d).exp_m1()
    } else {
        let z = inverse_log_survival(log_survival(a) + log_fraction);
        (mu + sigma * z).exp() - elapsed
    };
    if estimate.is_finite() {
        estimate.clamp(0.0, cap)
    } else {
        cap
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changing_the_global_prior_recenters_a_cached_signature() {
        let mut gp = Gp::new(16, 2);
        let x = [1.0; 4];
        gp.observe(1, x, 50.0, 100.0);
        let (before, var) = gp.predict(1, x, 100.0);
        let weight = SIGNAL / (SIGNAL + NOISE);
        assert!((var - (SIGNAL + NOISE - weight * SIGNAL)).abs() < 1e-12);
        for _ in 0..12 {
            gp.observe(2, x, 10.0, 100.0);
        }
        let (after, _) = gp.predict(1, x, 100.0);
        assert!((after - before - (1.0 - weight) * (0.1_f64.ln() + 0.65)).abs() < 1e-12);
    }

    #[test]
    fn histories_are_bounded_and_bad_inputs_do_not_poison_training() {
        let mut gp = Gp::new(100, 2);
        for _ in 0..600 {
            gp.observe(1, [0.0; 4], 10.0, 100.0);
        }
        assert_eq!(gp.histories[&1].observations.len(), POINTS);
        assert_eq!(gp.ratios.len(), GLOBAL);
        let pred = gp.predict(1, [0.0; 4], 100.0);
        assert!(pred.0.is_finite() && pred.1 >= NOISE);
        gp.observe(2, [0.0; 4], f64::INFINITY, 100.0);
        gp.observe(2, [f64::NAN; 4], 100.0, 100.0);
        assert_eq!(gp.histories.len(), 1);
        assert_eq!(pred, gp.predict(1, [0.0; 4], 100.0));
        for id in [2, 3] {
            gp.observe(id, [0.0; 4], 10.0, 100.0);
        }
        assert!(!gp.histories.contains_key(&1));
        assert_eq!(gp.predict(1, [0.0; 4], 100.0).1, COLD);
    }

    #[test]
    fn survival_readout_inverts_the_tail_even_after_many_standard_deviations() {
        for a in [-5.0_f64, 0.0, 3.0, 8.0, 15.0, 40.0] {
            let elapsed = a.exp();
            for q in [0.01_f64, 0.5, 0.8, 0.95, 0.9999] {
                let left = quantile(0.0, 1.0, elapsed, 1e30, q);
                let z = (left + elapsed).ln();
                assert!((log_survival(z) - log_survival(a) - (-q).ln_1p()).abs() < 1e-10);
            }
        }
        assert!((quantile(0.0, 1.0, 0.0, 10.0, 0.5) - 1.0).abs() < 1e-12);
        assert_eq!(quantile(0.0, 1.0, 8.0, 10.0, 0.9999), 2.0);
        assert_eq!(quantile(f64::NAN, 1.0, 8.0, 10.0, 0.5), 2.0);
        assert_eq!(quantile(0.0, 1.0, 12.0, 10.0, 0.9), 0.0);
    }
}
