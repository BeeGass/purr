use super::*;

fn sample(i: usize) -> Observation {
    Observation {
        elapsed: 60.0 * (i + 1) as f64,
        load: if (3..=5).contains(&i) { 0.9 } else { 0.2 },
        progress: Some(0.3 + 0.025 * i as f64),
        throughput: Some(0.88),
    }
}

#[test]
fn dynamics_and_measurement_jacobians_match_finite_differences() {
    let obs = sample(3);
    let x = [7.0, 0.35, 0.42];
    let eps = 1e-6;
    let rows_at_x = rows(x, obs, false, 1.0);
    let (_, f) = dynamics(x, obs.load, false);
    for j in 0..3 {
        let mut lo = x;
        let mut hi = x;
        lo[j] -= eps;
        hi[j] += eps;
        let fl = dynamics(lo, obs.load, false).0;
        let fh = dynamics(hi, obs.load, false).0;
        for k in 0..3 {
            let exact = if j == k { f[k] } else { 0.0 };
            assert!(((fh[k] - fl[k]) / (2.0 * eps) - exact).abs() < 1e-7);
        }
        let low = rows(lo, obs, false, 1.0);
        let high = rows(hi, obs, false, 1.0);
        for k in 0..2 {
            let slope = (low[k].unwrap().residual - high[k].unwrap().residual) / (2.0 * eps);
            assert!((slope - rows_at_x[k].unwrap().h[j]).abs() < 1e-7);
        }
    }
}

#[test]
fn rts_matches_dense_normal_equations_and_final_marginal() {
    // Four states give a 12-dimensional reference problem. Assemble each
    // whitened residual independently, then eliminate the full augmented matrix.
    const N: usize = 12;
    let anchor = Belief {
        x: [7.1, 0.15, 0.05],
        cov: diag([0.7, 0.2, 0.3]),
    };
    let mut points: [Point; 4] = from_fn(|k| Point {
        obs: sample(k),
        x: [6.8 + 0.05 * k as f64, 0.2, 0.15],
        r_scale: 1.0,
    });
    points[1].obs.progress = None;
    points[2].obs.progress = None;
    points[2].obs.throughput = None;
    let mut stages = Vec::new();
    let cov = direction(anchor, &points, &mut stages).unwrap();
    let mut dense = [[0.0; N + 4]; N];
    let mut add = |jac: [f64; N], residual: f64, variance: f64| {
        for (row, &ji) in dense.iter_mut().zip(&jac) {
            for (cell, &jj) in row.iter_mut().zip(&jac) {
                *cell += ji * jj / variance;
            }
            row[N] += ji * residual / variance;
        }
    };
    for (k, point) in points.iter().enumerate() {
        let offset = k * 3;
        for j in 0..3 {
            let mut jac = [0.0; N];
            jac[offset + j] = 1.0;
            if k == 0 {
                add(jac, anchor.x[j] - point.x[j], anchor.cov[j][j]);
            } else {
                let (fx, f) = dynamics(points[k - 1].x, point.obs.load, false);
                jac[offset + j - 3] = -f[j];
                add(jac, fx[j] - point.x[j], Q[j]);
            }
        }
        for row in rows(point.x, point.obs, false, 1.0).into_iter().flatten() {
            let mut jac = [0.0; N];
            jac[offset..offset + 3].copy_from_slice(&row.h);
            add(jac, row.residual, row.noise);
        }
    }
    let dot = dense
        .iter()
        .enumerate()
        .map(|(i, r)| -r[N] * stages[i / 3].delta[i % 3])
        .sum::<f64>();
    assert!((slope(anchor, &points, &stages).unwrap() - dot).abs() < 1e-9);
    assert!(dot < 0.0);
    for j in 0..3 {
        dense[N - 3 + j][N + 1 + j] = 1.0;
    }
    for k in 0..N {
        let divisor = dense[k][k];
        assert!(divisor > 0.0);
        let pivot = dense[k].map(|v| v / divisor);
        dense[k] = pivot;
        for (i, row) in dense.iter_mut().enumerate() {
            if i != k {
                let weight = row[k];
                for (cell, unit) in row.iter_mut().zip(pivot) {
                    *cell -= weight * unit;
                }
            }
        }
    }
    for (k, stage) in stages.iter().enumerate() {
        for j in 0..3 {
            assert!((stage.delta[j] - dense[3 * k + j][N]).abs() < 1e-9);
        }
    }
    for i in 0..3 {
        for j in 0..3 {
            assert!((cov[i][j] - dense[N - 3 + i][N + 1 + j]).abs() < 1e-9);
        }
    }
}

#[test]
fn one_step_is_prior_anchored_and_nis_precedes_iteration() {
    let obs = sample(1);
    let mut iterated = Filter::new(Method::Iekf, 6.8, 1.3, 1);
    let mut one = Filter::new(Method::Ekf, 6.8, 1.3, 1);
    let mut smoother = Filter::new(Method::Ieks, 6.8, 1.3, 1);
    let ekf = one.observe(obs);
    let estimate = iterated.observe(obs);
    let smoothed = smoother.observe(obs);
    assert!(!estimate.fallback);
    assert!(estimate.iterations > 1);
    assert_eq!(estimate.nis, ekf.nis);
    assert_eq!(estimate.mu, smoothed.mu);
    assert_eq!(estimate.variance, smoothed.variance);
    // Recompute final curvature from the original prior, not the previous iterate.
    let posterior = correct(iterated.anchor, iterated.state.x, obs, false, 1.0).0;
    for (a, b) in posterior
        .cov
        .iter()
        .flatten()
        .zip(iterated.state.cov.iter().flatten())
    {
        assert!((a - b).abs() < 1e-12);
    }
}

#[test]
fn window_forgets_only_the_outgoing_measurement() {
    let mut a = Filter::new(Method::Ieks, 6.8, 1.0, 2);
    let mut b = Filter::new(Method::Ieks, 6.8, 1.0, 2);
    let mut first = Filter::new(Method::Iekf, 6.8, 1.0, 1);
    first.observe(sample(0));
    let prior = predict(first.state, first.state.x, sample(1).load, false, 1.0).0;
    for k in 0..3 {
        let mut obs = sample(k);
        assert!(!a.observe(obs).fallback);
        if k == 1 {
            obs.progress = Some(0.8);
        }
        assert!(!b.observe(obs).fallback);
    }
    assert_eq!(a.anchor.x, prior.x);
    assert_eq!(a.anchor.cov, prior.cov);
    assert_eq!(a.anchor.x, b.anchor.x);
    assert_ne!(a.estimate().mu, b.estimate().mu);
}

#[test]
fn fifth_of_the_prior_with_contention_and_a_telemetry_gap() {
    let truth = 600.0_f64.ln();
    let mut state = [truth, 0.25, 0.0];
    let prior = 3_000.0_f64.ln();
    let mut filter = Filter::new(Method::Ieks, prior, 1.5, 8);
    for k in 0..10 {
        let mut obs = sample(k);
        if k > 0 {
            state = dynamics(state, obs.load, false).0;
        }
        let logit = LOGIT_END + state[1].exp() * (obs.elapsed.ln() - state[0] - state[2]);
        obs.progress = (k != 3).then_some(sigmoid(logit));
        obs.throughput = (k != 3).then_some(1.1 / (state[2].exp() + 0.1));
        let e = filter.observe(obs);
        assert!(!e.fallback && e.variance > 0.0 && e.intrinsic_variance > 0.0);
        assert_eq!(e.nis.is_none(), k == 3);
    }
    assert!((filter.estimate().intrinsic - truth).abs() < (prior - truth) / 3.0);
}

#[test]
fn bad_inputs_leave_history_and_time_unchanged() {
    assert!(solve(diag([1.0, -1.0, 1.0]), [1.0; 3]).is_none());
    for method in [Method::Linear, Method::Ekf, Method::Iekf, Method::Ieks] {
        let mut f = Filter::new(method, 6.8, 0.7, usize::MAX);
        let good = f.observe(sample(0));
        assert!(!good.fallback);
        for bad in [
            sample(0),
            Observation {
                progress: Some(f64::NAN),
                ..sample(1)
            },
            Observation {
                throughput: Some(-1.0),
                ..sample(1)
            },
            Observation {
                load: f64::INFINITY,
                ..sample(1)
            },
            Observation {
                elapsed: f64::INFINITY,
                ..sample(1)
            },
        ] {
            let rejected = f.observe(bad);
            assert!(rejected.fallback);
            assert_eq!(good.mu, rejected.mu);
            assert_eq!(good.variance, rejected.variance);
        }
        assert!(!f.observe(sample(1)).fallback);
        assert!(f.window.len() <= MAX_LAG);
    }
}

#[test]
fn one_large_sample_affects_only_the_next_measurement() {
    for method in [Method::Ekf, Method::Iekf] {
        let mut filter = Filter::adaptive(method, 6.8, 0.05);
        let mut fixed = Filter::new(method, 6.8, 0.05, 1);
        let obs = Observation {
            progress: None,
            throughput: Some(0.55),
            ..sample(0)
        };
        let prior = filter.state;
        let t = rows(prior.x, obs, false, 1.0)[1].unwrap();
        let nis = t.residual.powi(2) / (dot(t.h, mv(prior.cov, t.h)) + R[1]);
        let estimate = filter.observe(obs);
        let reference = fixed.observe(obs);
        assert!(!estimate.fallback);
        assert_eq!(estimate.mu.to_bits(), reference.mu.to_bits());
        assert_eq!(estimate.variance.to_bits(), reference.variance.to_bits());
        assert!((estimate.nis.unwrap() - nis).abs() < 1e-10);
        let (q, r, next) = filter.noise();
        assert_eq!((q, next), (1.0, 1.0));
        assert!((r - (1.0 + 0.1 * (nis.min(25.0) - 1.0))).abs() < 1e-10);
        assert!(r > 1.0);
        assert!(filter.adaptation.unwrap().previous.is_none());
        assert_eq!(fixed.noise(), (1.0, 1.0, 1.0));
    }
}

#[test]
fn joint_nis_is_per_channel_and_progress_persists_with_its_sign() {
    let mut filter = Filter::adaptive(Method::Iekf, 6.8, 0.1);
    let prior = filter.state;
    let obs = sample(0);
    let [p, t] = rows(prior.x, obs, false, 1.0).map(Option::unwrap);
    let spp = dot(p.h, mv(prior.cov, p.h)) + p.noise;
    let stt = dot(t.h, mv(prior.cov, t.h)) + t.noise;
    let spt = dot(p.h, mv(prior.cov, t.h));
    let exact = (stt * p.residual.powi(2) + spp * t.residual.powi(2)
        - 2.0 * spt * p.residual * t.residual)
        / (spp * stt - spt * spt)
        / 2.0;
    let estimate = filter.observe(obs);
    assert!(!estimate.fallback);
    assert!((estimate.nis.unwrap() - exact).abs() < 1e-10);
    let learned = filter.adaptation.unwrap();
    assert!((learned.nis - (1.0 + 0.1 * (exact.min(25.0) - 1.0))).abs() < 1e-10);
    assert_eq!(learned.previous, Some(p.residual / spp.sqrt()));
    assert!(learned.previous.unwrap() < 0.0);
    assert_eq!(filter.noise().0, 1.0);
}

#[test]
fn persistent_and_alternating_shifts_separate_and_recover() {
    let mut shift = Adaptation::INITIAL;
    let mut alternating = shift;
    for i in 0..100 {
        shift.record(Some(1e10), Some(-1e3));
        alternating.record(Some(1e10), Some(if i % 2 == 0 { 1e3 } else { -1e3 }));
    }
    assert_eq!(shift.previous, Some(-8.0));
    assert!(shift.nis <= 25.0 && shift.square <= 64.0);
    assert_eq!(shift.scales(), (8.0, 2.75, 4.0));
    assert_eq!(alternating.scales(), (1.0, 8.0, 1.0));
    for _ in 0..100 {
        shift.record(Some(0.0), Some(0.0));
    }
    assert_eq!(shift.scales(), (1.0, 1.0, 1.0));
}

#[test]
fn missing_or_failed_observations_do_not_train_the_scales() {
    let mut f = Filter::adaptive(Method::Ekf, 6.8, 0.1);
    let mut a = Adaptation::INITIAL;
    a.record(Some(12.0), Some(4.0));
    f.adaptation = Some(a);
    let scales = f.noise();
    let gap = Observation {
        progress: None,
        throughput: None,
        ..sample(0)
    };
    assert_eq!(f.observe(gap).nis, None);
    assert_eq!(f.noise(), scales);
    assert!(f.adaptation.unwrap().previous.is_none());
    assert!(
        f.observe(Observation {
            load: f64::NAN,
            ..sample(1)
        })
        .fallback
    );
    assert_eq!(f.noise(), scales);
    let mut bad = f.adaptation.unwrap();
    bad.record(Some(f64::INFINITY), Some(1.0));
    bad.record(Some(1.0), Some(f64::NAN));
    assert_eq!(bad.scales(), scales);
    bad.record(Some(12.0), Some(4.0));
    assert_eq!(bad.lag, 0.0);

    // A finite input can still produce an out-of-range state. Rejecting the
    // fit must not teach the adaptation even when the innovation was finite.
    let mut extreme = Filter::adaptive(Method::Ekf, 699.999, 0.1);
    let result = extreme.observe(Observation {
        elapsed: (699.999 - LOGIT_END).exp(),
        load: 0.0,
        progress: Some(0.001),
        throughput: None,
    });
    assert!(result.fallback && result.nis.unwrap().is_finite());
    assert_eq!(extreme.noise(), (1.0, 1.0, 1.0));
}

#[test]
fn adaptive_covariances_enter_once_and_remain_fixed_during_iteration() {
    for method in [Method::Ekf, Method::Iekf] {
        let mut filter = Filter::adaptive(method, 6.8, 0.1);
        filter.observe(Observation {
            progress: None,
            throughput: None,
            ..sample(0)
        });
        filter.adaptation = Some(Adaptation {
            nis: 4.0,
            square: 1.0,
            lag: 0.6,
            previous: Some(1.0),
        });
        let (q, r, prior_scale) = filter.noise();
        assert_eq!((q, r, prior_scale), (4.0, 1.75, 4.0));
        let obs = sample(1);
        let prior = predict(filter.state, filter.state.x, obs.load, false, q).0;
        let unscaled = predict(filter.state, filter.state.x, obs.load, false, 1.0).0;
        for (i, variance) in Q.iter().enumerate() {
            assert!((prior.cov[i][i] - unscaled.cov[i][i] - 3.0 * variance).abs() < 1e-12);
        }
        let (single, nis) = correct(prior, prior.x, obs, false, r);
        let estimate = filter.observe(obs);
        assert!(!estimate.fallback);
        assert_eq!(estimate.nis, nis);
        if method == Method::Ekf {
            assert_eq!(filter.state.x, single.x);
            assert_eq!(filter.state.cov, single.cov);
        } else {
            let final_cov = correct(prior, filter.state.x, obs, false, r).0.cov;
            assert_eq!(filter.state.cov, final_cov);
        }
        assert_ne!(filter.noise(), (q, r, prior_scale));
    }
}
