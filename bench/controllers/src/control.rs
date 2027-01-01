//! Queue and capacity forecasts plus bounded feedback for experimental replay.
//! Measurements and time horizons are in seconds. No hardware caps are written.

use std::array::from_fn;
use std::f64::consts::FRAC_1_SQRT_2;

#[derive(Clone, Copy, Default)]
struct Jumps {
    // Compound Poisson cumulants per second, including zero-event intervals.
    first: f64,
    second: f64,
}

impl Jumps {
    fn sample(&mut self, volume: f64, dt: f64) {
        let weight = -(-dt / 1800.0).exp_m1();
        self.first += weight * (volume / dt - self.first);
        self.second += weight * (volume * volume / dt - self.second);
    }
}

#[derive(Clone)]
pub(crate) struct Forecaster {
    capacity: f64,
    horizon: f64,
    arrival_rate: f64,
    diffusion: f64,
    efficiency: f64,
    bursts: Jumps,
    outages: Jumps,
}

impl Forecaster {
    pub(crate) fn new(capacity: usize, horizon: f64) -> Self {
        Self {
            capacity: capacity.max(1) as f64,
            horizon: if horizon.is_finite() {
                horizon.clamp(1.0, 86400.0)
            } else {
                1800.0
            },
            arrival_rate: 0.0,
            diffusion: 0.0,
            efficiency: 1.0,
            bursts: Jumps::default(),
            outages: Jumps::default(),
        }
    }

    /// Each interval contributes ordinary and burst work exactly once. Service
    /// records consumed node-seconds. Healthy capacity includes busy nodes.
    /// Returns overload probability and additional headroom in whole nodes.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn step(
        &mut self,
        dt: f64,
        arrivals: f64,
        service: f64,
        burst: f64,
        failures: usize,
        backlog: f64,
        healthy: usize,
    ) -> (f64, usize) {
        if dt <= 0.0
            || ![dt, arrivals, service, burst, backlog]
                .iter()
                .all(|x| x.is_finite() && (0.0..=1e24).contains(x))
        {
            return (0.0, 0);
        }
        let dt = dt.max(1e-6);
        let healthy = (healthy as f64).min(self.capacity);
        let weight = -(-dt / 180.0).exp_m1();
        let innovation = arrivals / dt - self.arrival_rate;
        self.arrival_rate += weight * innovation;
        // Discrete variance of interval totals divided by interval duration.
        self.diffusion = (1.0 - weight) * (self.diffusion + weight * dt * innovation * innovation);
        self.bursts.sample(burst, dt);
        self.outages
            .sample((failures as f64).min(self.capacity), dt);

        // Idle time with no work is not capacity loss. Estimate service efficiency
        // only with sustained demand, and subtract the resulting supply once.
        if healthy > 0.0 && backlog >= healthy * dt {
            let delivered = (service / (healthy * dt)).clamp(0.0, 1.0);
            self.efficiency += weight * (delivered - self.efficiency);
        } else {
            self.efficiency += weight * (1.0 - self.efficiency);
        }
        let h = self.horizon;
        let k = 1.0 / 600.0; // Ten-minute mean repair time.
        let i1 = -(-k * h).exp_m1() / k;
        let i2 = -(-2.0 * k * h).exp_m1() / (2.0 * k);
        let expected_loss = self.outages.first / k;
        // Integrate the mean-reverting capacity over the whole horizon.
        // A failure at the end costs less work than one at the beginning.
        let supply = self.capacity * h - (self.capacity - healthy) * i1 - expected_loss * (h - i1);
        let supply_var = self.outages.second * (h - 2.0 * i1 + i2).max(0.0) / (k * k);
        let demand = backlog + h * (self.arrival_rate + self.bursts.first);
        let variance = h * (self.diffusion + self.bursts.second)
            + self.efficiency * self.efficiency * supply_var;
        let gap = demand - self.efficiency * supply.max(0.0);
        let z = gap / variance.max(1e-12).sqrt();
        let risk = 0.5 * libm::erfc(-z * FRAC_1_SQRT_2);
        let shortfall = (self.outages.first - k * (self.capacity - healthy)) * i1
            + 1.645 * (self.outages.second * i2).sqrt();
        // With fewer than 0.05 additional unresolved failures in expectation,
        // the chance of losing even one node is bounded by 5%. Rounding an
        // arbitrarily small positive variance up would reserve a node forever.
        let reserve = if self.outages.first * i1 <= 0.05 {
            0.0
        } else {
            shortfall
                .max(0.0)
                .ceil()
                .min((self.capacity * 0.10).floor())
                .min(healthy)
        };
        (risk, reserve as usize)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Feedback {
    Pid,
    Mpc,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Command {
    /// Completion quantile used in soft estimates.
    pub quantile: f64,
    /// Absolute multiplier on age, one at neutral.
    pub age: f64,
    /// Signed coefficient on job width / nominal capacity.
    pub size: f64,
    /// Soft fraction of nominal dispatch capacity, one at neutral.
    pub power: f64,
}

type Vector = [f64; 4];
type Matrix = [Vector; 4];

fn transpose(a: Matrix) -> Matrix {
    from_fn(|i| from_fn(|j| a[j][i]))
}

fn add(a: Matrix, b: Matrix) -> Matrix {
    from_fn(|i| from_fn(|j| a[i][j] + b[i][j]))
}

fn sub(a: Matrix, b: Matrix) -> Matrix {
    from_fn(|i| from_fn(|j| a[i][j] - b[i][j]))
}

fn mul(a: Matrix, b: Matrix) -> Matrix {
    from_fn(|i| from_fn(|j| (0..4).map(|k| a[i][k] * b[k][j]).sum()))
}

fn apply(a: Matrix, b: Vector) -> Vector {
    from_fn(|i| (0..4).map(|k| a[i][k] * b[k]).sum())
}

fn diag(v: Vector) -> Matrix {
    from_fn(|i| from_fn(|j| if i == j { v[i] } else { 0.0 }))
}

fn cholesky(a: Matrix) -> Option<Matrix> {
    let mut l = [[0.0; 4]; 4];
    for i in 0..4 {
        for j in 0..=i {
            let product: f64 = (0..j).map(|k| l[i][k] * l[j][k]).sum();
            let v = 0.5 * (a[i][j] + a[j][i]) - product;
            if !v.is_finite() || (i == j && v <= 0.0) {
                return None;
            }
            l[i][j] = if i == j { v.sqrt() } else { v / l[j][j] };
        }
    }
    Some(l)
}

fn solve(l: Matrix, mut x: Vector) -> Vector {
    for i in 0..4 {
        x[i] = (x[i] - (0..i).map(|j| l[i][j] * x[j]).sum::<f64>()) / l[i][i];
    }
    for i in (0..4).rev() {
        x[i] = (x[i] - (i + 1..4).map(|j| l[j][i] * x[j]).sum::<f64>()) / l[i][i];
    }
    x
}

// Hypothesized 30-second response in normalized wait, integrated wait,
// slowdown and risk. These coefficients are design choices, not fitted data.
const A: Matrix = [
    [0.80, 0.0, 0.05, 0.10],
    [1.0, 1.0, 0.0, 0.0],
    [0.05, 0.0, 0.78, 0.15],
    [0.0, 0.0, 0.0, 0.85],
];
const B: Matrix = [
    [0.25, -0.10, 0.08, -0.20],
    [0.00, 0.00, 0.00, 0.00],
    [0.10, -0.04, 0.15, -0.12],
    [0.00, 0.00, 0.00, 0.00],
];
const DISTURBANCE: Vector = [0.15, 0.0, 0.10, 0.0];
const TERMINAL: Vector = [6.0, 0.5, 4.0, 2.0];
const EFFORT: Vector = [12.0, 1.5, 1.5, 8.0];
const LOWER: Vector = [-0.15, -0.5, -0.75, -0.2];
const UPPER: Vector = [0.15, 1.0, 0.75, 0.0];
const SLEW: Vector = [0.04, 0.25, 0.25, 0.05];

#[derive(Clone)]
struct Gains {
    feedback: Matrix,
    feedforward: Vector,
}

impl Gains {
    // Solve the finite-horizon affine quadratic problem once. Disturbance
    // scales with risk, so the feedforward gain is reusable at each tick.
    fn riccati(horizon: usize) -> Option<Self> {
        let mut p = diag(TERMINAL);
        let mut v = [0.0; 4];
        let mut result = None;
        for _ in 0..horizon {
            let btp = mul(transpose(B), p);
            let l = cholesky(add(diag(EFFORT), mul(btp, B)))?;
            let rhs = transpose(mul(btp, A));
            let feedback = transpose(rhs.map(|column| solve(l, column)));
            let pd = apply(p, DISTURBANCE);
            let affine = from_fn(|i| pd[i] + v[i]);
            let feedforward = solve(l, apply(transpose(B), affine));
            let closed = sub(A, mul(B, feedback));
            v = apply(transpose(closed), affine);
            let next = add(
                diag([4.0, 0.12, 3.0, 1.5]),
                mul(transpose(A), mul(p, closed)),
            );
            p = from_fn(|i| from_fn(|j| 0.5 * (next[i][j] + next[j][i])));
            result = Some(Self {
                feedback,
                feedforward,
            });
        }
        result
    }

    fn command(&self, state: Vector) -> Vector {
        let kx = apply(self.feedback, state);
        from_fn(|i| -kx[i] - self.feedforward[i] * state[3])
    }
}

#[derive(Clone)]
pub(crate) struct Controller {
    gains: Option<Gains>,
    target: f64,
    integral: f64,
    previous_error: Option<f64>,
    last: Vector,
}

impl Controller {
    pub(crate) fn new(kind: Feedback, target_wait: f64) -> Self {
        Self {
            gains: match kind {
                Feedback::Pid => None,
                Feedback::Mpc => Gains::riccati(10),
            },
            target: if target_wait.is_finite() {
                target_wait.max(1.0)
            } else {
                300.0
            },
            integral: 0.0,
            previous_error: None,
            last: [0.0; 4],
        }
    }

    pub(crate) fn step(&mut self, dt: f64, mean_wait: f64, slowdown: f64, risk: f64) -> Command {
        if dt > 0.0
            && mean_wait >= 0.0
            && slowdown >= 0.0
            && [dt, mean_wait, slowdown, risk]
                .iter()
                .all(|x| x.is_finite())
        {
            let scale = (dt / 30.0).clamp(1e-6, 1.0);
            let wait = ((mean_wait - self.target) / self.target).clamp(-1.0, 5.0);
            let slow = ((slowdown - 2.0) / 2.0).clamp(-1.0, 5.0);
            let risk = risk.clamp(0.0, 1.0);
            let derivative = self.previous_error.map_or(0.0, |e| (wait - e) / scale);
            self.previous_error = Some(wait);
            let raw = |integral| match &self.gains {
                Some(gains) => gains.command([wait, integral, slow, risk]),
                None => {
                    let pressure = 0.6 * wait + 0.08 * integral + 0.04 * derivative;
                    [
                        -0.12 * pressure + 0.04 * risk,
                        pressure,
                        -0.2 * slow,
                        0.05 * pressure,
                    ]
                }
            };
            let trial = (self.integral + wait * scale).clamp(-5.0, 5.0);
            let next = raw(trial);
            let projected: Vector = from_fn(|i| {
                let step = SLEW[i] * scale;
                next[i]
                    .clamp(LOWER[i], UPPER[i])
                    .clamp(self.last[i] - step, self.last[i] + step)
            });
            // Freeze integration when it pushes the quantile farther into
            // either the amplitude or the rate limit. Allow unwinding.
            if (next[0] - projected[0]) * (next[0] - raw(self.integral)[0]) <= 0.0 {
                self.integral = trial;
            }
            self.last = projected;
        }
        Command {
            quantile: (0.8 + self.last[0]).clamp(0.65, 0.95),
            age: 1.0 + self.last[1],
            size: self.last[2],
            power: 1.0 + self.last[3],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_was_not_subtracted_from_backlog_and_again_from_capacity() {
        let mut forecast = Forecaster::new(100, 600.0);
        let (risk, reserve) = forecast.step(30.0, 0.0, 3000.0, 0.0, 0, 61_000.0, 100);
        assert!(risk > 0.99);
        assert_eq!(reserve, 0);
        // The same demand fits with twice the capacity.
        let mut larger = Forecaster::new(200, 600.0);
        assert!(larger.step(30.0, 0.0, 6000.0, 0.0, 0, 61_000.0, 200).0 < 0.01);
    }

    #[test]
    fn jump_size_counts_once_and_the_forecaster_recovers() {
        let mut model = Forecaster::new(100, 600.0);
        let (peak, headroom) = model.step(30.0, 0.0, 2400.0, 80_000.0, 20, 80_000.0, 80);
        assert!(peak > 0.5 && (1..=10).contains(&headroom));
        assert_eq!(model.arrival_rate, 0.0);
        assert!((model.outages.second / model.outages.first - 20.0).abs() < 1e-12);
        assert!((model.bursts.second / model.bursts.first - 80_000.0).abs() < 1e-9);
        for _ in 0..600 {
            model.step(30.0, 0.0, 0.0, 0.0, 0, 0.0, 100);
        }
        let (risk, reserve) = model.step(30.0, 0.0, 0.0, 0.0, 0, 0.0, 100);
        assert!(risk < 0.01);
        assert_eq!(reserve, 0);
        let mut clean = model.clone();
        model.step(30.0, f64::NAN, 0.0, 0.0, 0, 0.0, 100);
        assert_eq!(
            model.step(30.0, 60.0, 1200.0, 0.0, 0, 25000.0, 100),
            clean.step(30.0, 60.0, 1200.0, 0.0, 0, 25000.0, 100),
        );
    }

    #[test]
    fn one_stage_affine_control_is_stationary_before_projection() -> Result<(), &'static str> {
        let gains = Gains::riccati(1).ok_or("positive control cost must factor")?;
        let x = [0.6, 0.2, -0.1, 0.9];
        let u = gains.command(x);
        let ax = apply(A, x);
        let bu = apply(B, u);
        let terminal = from_fn(|i| TERMINAL[i] * (ax[i] + bu[i] + DISTURBANCE[i] * x[3]));
        let gradient = apply(transpose(B), terminal);
        for i in 0..4 {
            assert!((EFFORT[i] * u[i] + gradient[i]).abs() < 1e-12);
        }
        Ok(())
    }

    #[test]
    fn both_feedback_laws_respect_slew_and_recover_from_saturation() {
        for kind in [Feedback::Pid, Feedback::Mpc] {
            let mut controller = Controller::new(kind, 300.0);
            assert_eq!(controller.gains.is_some(), kind == Feedback::Mpc);
            for _ in 0..64 {
                let previous = controller.last;
                let u = controller.step(15.0, 20_000.0, 80.0, 0.95);
                assert!((0.65..=0.95).contains(&u.quantile));
                assert!((0.5..=2.0).contains(&u.age));
                assert!((-0.75..=0.75).contains(&u.size));
                assert!((0.8..=1.0).contains(&u.power));
                for i in 0..4 {
                    assert!((previous[i] - controller.last[i]).abs() <= SLEW[i] / 2.0 + 1e-12);
                }
            }
            assert!(controller.integral.abs() < 1e-12);
            let last = controller.last;
            controller.step(30.0, f64::NAN, 1.0, 0.0);
            assert_eq!(controller.last, last);
            for _ in 0..20 {
                controller.step(30.0, 300.0, 2.0, 0.0);
            }
            assert!(controller.last.iter().all(|x| x.abs() < 1e-10));
        }
    }
}
