//! Only submitted requests, public telemetry and completed jobs cross this boundary.
use crate::conformal::{Online, Ticket};
use crate::control::{Command, Controller, Feedback, Forecaster};
use crate::filter::{Filter, Method, Observation};
use crate::gp::{Gp, quantile};
use arc_swap::ArcSwap;
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Policy {
    Purr,
    Easy,
    Oracle,
    Short,
    Gp,
    Linear,
    Ekf,
    Iekf,
    Ieks,
    Intrinsic,
    Sde,
    Pid,
    Mpc,
    Full,
    FullEkf,
    FullIekf,
    Guarded,
    Full100,
    Guarded100,
    WidthTiered,
    GpSde,
    GuardedEkf,
    GuardedIekf,
}

impl Policy {
    pub(crate) const FOLLOW: [Self; 6] = [
        Self::Purr,
        Self::Easy,
        Self::WidthTiered,
        Self::GpSde,
        Self::GuardedEkf,
        Self::GuardedIekf,
    ];

    pub(crate) fn tiered(self) -> bool {
        matches!(
            self,
            Self::WidthTiered | Self::GpSde | Self::GuardedEkf | Self::GuardedIekf
        )
    }

    fn calibrated(self) -> bool {
        matches!(self, Self::GuardedEkf | Self::GuardedIekf)
    }

    pub(crate) const ALL: [Self; 19] = [
        Self::Purr,
        Self::Easy,
        Self::Oracle,
        Self::Short,
        Self::Gp,
        Self::Linear,
        Self::Ekf,
        Self::Iekf,
        Self::Ieks,
        Self::Intrinsic,
        Self::Sde,
        Self::Pid,
        Self::Mpc,
        Self::Full,
        Self::FullEkf,
        Self::FullIekf,
        Self::Guarded,
        Self::Full100,
        Self::Guarded100,
    ];

    pub(crate) fn depth(self) -> u32 {
        if matches!(self, Self::Purr | Self::Full100 | Self::Guarded100) {
            100
        } else {
            1
        }
    }

    pub(crate) fn adaptive(self) -> bool {
        !matches!(
            self,
            Self::Purr | Self::Easy | Self::Oracle | Self::WidthTiered
        )
    }

    pub(crate) fn method(self) -> Option<Method> {
        match self {
            Self::Linear => Some(Method::Linear),
            Self::Ekf | Self::FullEkf | Self::GuardedEkf => Some(Method::Ekf),
            Self::Iekf | Self::FullIekf | Self::GuardedIekf => Some(Method::Iekf),
            Self::Ieks
            | Self::Intrinsic
            | Self::Sde
            | Self::Pid
            | Self::Mpc
            | Self::Full
            | Self::Guarded
            | Self::Full100
            | Self::Guarded100 => Some(Method::Ieks),
            Self::Purr
            | Self::Easy
            | Self::Oracle
            | Self::Gp
            | Self::Short
            | Self::GpSde
            | Self::WidthTiered => None,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Request {
    pub id: usize,
    pub submit: u64,
    pub nodes: usize,
    pub limit: u64,
    pub signature: u64,
}

impl Request {
    pub(crate) fn features(self) -> [f64; 4] {
        // Homogeneous CPU slots. Missing GPU and memory channels carry no signal.
        [
            (self.nodes as f64).ln_1p(),
            0.0,
            0.0,
            (self.limit as f64).ln(),
        ]
    }
}

#[derive(Clone)]
pub(crate) struct Snapshot {
    pub at: u64,
    pub epoch: u64,
    pub priorities: Vec<(usize, u32)>,
}

impl Snapshot {
    pub(crate) fn lookup(&self, now: u64, epoch: u64, max_age: u64, id: usize) -> Option<u32> {
        if self.epoch != epoch || now.checked_sub(self.at)? > max_age {
            return None;
        }
        self.priorities
            .binary_search_by_key(&id, |pair| pair.0)
            .ok()
            .map(|i| self.priorities[i].1)
    }
}

/// Readers take one consistent view for the whole pass. No queue lock or model fitting here.
#[derive(Clone, Default)]
pub(crate) struct Bus(Arc<ArcSwap<Option<Snapshot>>>);

impl Bus {
    pub(crate) fn publish(&self, snapshot: Snapshot) {
        self.0.store(Arc::new(Some(snapshot)));
    }
    pub(crate) fn read(&self) -> arc_swap::Guard<Arc<Option<Snapshot>>> {
        self.0.load()
    }

    pub(crate) fn clear(&self) {
        self.0.store(Arc::new(None));
    }
}

/// Reject a complete bad frame before it can change learned state.
pub(crate) fn valid_observation(obs: &Observation) -> bool {
    obs.elapsed.is_finite()
        && obs.elapsed >= 0.0
        && (0.0..=1.0).contains(&obs.load)
        && obs.progress.is_none_or(|p| p > 0.0 && p < 1.0)
        && obs.throughput.is_none_or(|x| x.is_finite() && x > 0.0)
}

#[derive(Default)]
pub(crate) struct Interval {
    pub seconds: f64,
    pub arrivals: f64,
    pub service: f64,
    pub bursts: f64,
    pub failures: usize,
}

pub(crate) struct View<'a> {
    pub now: u64,
    pub epoch: u64,
    pub healthy: usize,
    pub pending: &'a [Request],
    pub running: &'a [(Request, Observation)],
    pub interval: Interval,
    pub slowdown: f64,
}

pub(crate) struct Advisor {
    policy: Policy,
    capacity: usize,
    gp: Gp,
    online: Online,
    issued: BTreeMap<usize, Ticket>,
    filters: BTreeMap<usize, Filter>,
    forecast: Forecaster,
    feedback: Controller,
    pub command: Command,
    pub risk: f64,
    pub reserve: usize,
    pub corrections: usize,
    pub rejected: usize,
}

impl Advisor {
    pub(crate) fn new(policy: Policy, capacity: usize) -> Self {
        let policy = match policy {
            Policy::Full100 => Policy::Full,
            Policy::Guarded100 => Policy::Guarded,
            other => other,
        };
        let feedback = if policy == Policy::Pid {
            Feedback::Pid
        } else {
            Feedback::Mpc
        };
        Self {
            policy,
            capacity,
            gp: Gp::new(32, 128),
            online: Online::default(),
            issued: BTreeMap::new(),
            filters: BTreeMap::new(),
            forecast: Forecaster::new(capacity, 600.0),
            feedback: Controller::new(feedback, 300.0),
            command: Command {
                quantile: 0.8,
                age: 1.0,
                size: 0.0,
                power: 1.0,
            },
            risk: 0.0,
            reserve: 0,
            corrections: 0,
            rejected: 0,
        }
    }

    pub(crate) fn ended(&mut self, job: Request, duration: Option<u64>) {
        if self.policy == Policy::Short {
            return;
        }
        let prior = self.filters.remove(&job.id);
        if let Some(ticket) = self.issued.remove(&job.id)
            && let Some(seconds) = duration
        {
            self.online.close(
                ticket,
                seconds as f64,
                job.signature,
                prior.as_ref().map_or(1.0, |filter| filter.noise().2),
            );
        }
        if let Some(seconds) = duration {
            let mut label = seconds as f64;
            if self.policy == Policy::Intrinsic
                && let Some(f) = prior
            {
                // A separate ablation. Shrink the log correction toward the observed
                // completion and bound how much a noisy smoother can alter a label.
                let est = f.estimate();
                let correction = (est.intrinsic - est.mu).clamp(-0.7, 0.7);
                label *= (correction / (1.0 + est.intrinsic_variance)).exp();
            }
            self.gp
                .observe(job.signature, job.features(), label, job.limit as f64);
        }
    }

    /// Compute a proposed ordering outside placement. Neither requests nor allocations are mutable.
    pub(crate) fn advise(&mut self, view: View<'_>) -> Snapshot {
        let dt = view.interval.seconds;
        let n = view.pending.len().max(1) as f64;
        let age = |j: &Request| (view.now - j.submit) as f64;
        let backlog = view
            .pending
            .iter()
            .map(|j| j.nodes as f64 * j.limit as f64)
            .sum();
        let wait = view.pending.iter().map(age).sum::<f64>() / n;
        if matches!(
            self.policy,
            Policy::Sde
                | Policy::Full
                | Policy::FullEkf
                | Policy::FullIekf
                | Policy::Guarded
                | Policy::GpSde
                | Policy::GuardedEkf
                | Policy::GuardedIekf
        ) {
            (self.risk, self.reserve) = self.forecast.step(
                dt,
                view.interval.arrivals,
                view.interval.service,
                view.interval.bursts,
                view.interval.failures,
                backlog,
                view.healthy,
            );
        }
        if matches!(
            self.policy,
            Policy::Mpc
                | Policy::Pid
                | Policy::Full
                | Policy::FullEkf
                | Policy::FullIekf
                | Policy::GuardedIekf
                | Policy::Guarded
        ) {
            self.command = self.feedback.step(dt, wait, view.slowdown, self.risk);
        }
        let q = self.online.level(self.command.quantile);
        let mut available = view.healthy;
        let mut releases = Vec::new();
        for &(j, obs) in view.running {
            let limit = j.limit as f64;
            if self.policy == Policy::Short {
                releases.push(((limit - obs.elapsed).max(0.0), j.nodes));
                available -= j.nodes;
                continue;
            }
            let (mu, var) = if let Some(method) = self.policy.method() {
                let filter = self.filters.entry(j.id).or_insert_with(|| {
                    let (mu, var) = self.gp.predict(j.signature, j.features(), limit);
                    if self.policy.calibrated() {
                        Filter::adaptive(method, mu, var * self.online.scale(j.signature))
                    } else {
                        Filter::new(method, mu, var, 16)
                    }
                });
                let estimate = if obs.progress.is_some() || obs.throughput.is_some() {
                    filter.observe(obs)
                } else {
                    filter.estimate()
                };
                self.corrections += estimate.iterations;
                self.rejected += usize::from(estimate.fallback);
                (estimate.mu, estimate.variance)
            } else {
                self.gp.predict(j.signature, j.features(), limit)
            };
            if self.policy.calibrated() && (obs.progress.is_some() || obs.throughput.is_some()) {
                // Score one causal forecast per job, issued at the first observed tick.
                self.issued
                    .entry(j.id)
                    .or_insert_with(|| self.online.issue(mu, var, obs.elapsed, limit));
            }
            releases.push((quantile(mu, var, obs.elapsed, limit, q), j.nodes));
            available -= j.nodes;
        }
        releases.sort_by(|a, b| a.0.total_cmp(&b.0));
        let head = view.pending.first().map_or(0, |j| j.nodes);
        let mut gap = 0.0;
        let mut slots = available;
        for (t, nodes) in releases {
            if slots >= head {
                break;
            }
            slots += nodes;
            gap = t;
        }
        if slots < head {
            gap = 0.0;
        }
        // The forecast and budget bias tie-breaking. Withholding a real allocation here
        // could violate progress or an existing reservation. Placement keeps its hard checks.
        let budget = (self.command.power * self.capacity as f64).round() as usize;
        let spare = if self.risk > 0.5 { self.reserve } else { 0 };
        let target = available.saturating_sub(spare + view.healthy.saturating_sub(budget));
        let mut priorities = Vec::with_capacity(view.pending.len().min(16_384));
        for &j in view.pending {
            let limit = j.limit as f64;
            let (prediction, var) = if self.policy == Policy::Short {
                (limit, 0.0)
            } else {
                let (mu, var) = self.gp.predict(j.signature, j.features(), limit);
                (quantile(mu, var, 0.0, limit, q), var)
            };
            let age_term = self.command.age * age(&j) / 600.0;
            let width = j.nodes as f64 / self.capacity as f64;
            let fit = if gap > 0.0 && prediction <= gap {
                1.0
            } else {
                0.0
            };
            let excess = j.nodes.saturating_sub(target) as f64 / self.capacity as f64;
            let pressure = excess * (self.risk + 1.0 - self.command.power);
            let shortest = 1.0 / (1.0 + prediction / 600.0);
            let mut score = age_term + shortest + fit + self.command.size * width - pressure;
            if self.policy.tiered() {
                // The scheduler adds current age, including on a stale or missing frame.
                let tilt = (score - age(&j) / 600.0).clamp(-1.0, 1.0);
                score = tilt / (1.0 + 4.0 * var);
            }
            if self.policy == Policy::Guarded {
                // Keep a firm aging component and temper uncertain size preferences.
                let confidence = 1.0 / (1.0 + 4.0 * var);
                score = age(&j) / 600.0 + age_term + confidence * (score - age_term);
            }
            let priority = ((score + 4.0) * 100_000.0).clamp(1.0, f64::from(u32::MAX - 1)) as u32;
            priorities.push((j.id, priority));
        }
        priorities.sort_unstable_by_key(|entry| entry.0);
        Snapshot {
            at: view.now,
            epoch: view.epoch,
            priorities,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn earlier_snapshot_survives_publication_but_never_an_epoch_change() {
        let bus = Bus::default();
        assert!(bus.read().is_none());
        bus.publish(Snapshot {
            at: 100,
            epoch: 1,
            priorities: vec![(1, 12), (3, 20)],
        });
        let read = bus.read();
        bus.publish(Snapshot {
            at: 140,
            epoch: 2,
            priorities: vec![],
        });
        let old = read.as_ref().as_ref().unwrap();
        assert_eq!(old.lookup(130, 1, 30, 3), Some(20));
        for (time, epoch, id) in [(131, 1, 3), (99, 1, 3), (110, 2, 3), (110, 1, 2)] {
            assert_eq!(old.lookup(time, epoch, 30, id), None);
        }
        assert_eq!(bus.read().as_ref().as_ref().unwrap().epoch, 2);
    }
}
