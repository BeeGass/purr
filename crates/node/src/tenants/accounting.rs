//! Attribute a GPU observation to a step only by an actual step cgroup.
//! A whole-device energy delta needs an exclusive owner at both endpoints.
//! A change of tenancy, even between two meter ticks, invalidates the baseline.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Instant;

use purr_core::ids::Run;
use purr_core::job::{Energy, StepId};

use super::{CardUse, Holder, Sample, Tenants};

pub(super) fn step(below: &Path) -> Option<StepId> {
    let part = below.iter().next()?.to_str()?.strip_prefix("step_")?;
    if part == "batch" {
        return Some(StepId::Batch);
    }
    let id = part.parse::<u32>().ok()?;
    (part == id.to_string()).then_some(StepId::Num(id))
}

/// Sum per-process memory and busy estimates per step and device. A missing
/// process utilization makes this device sample unknown, never 0%.
pub(super) fn steps(sample: &Sample, run: Run, holder: &Holder) -> Vec<(StepId, Vec<CardUse>)> {
    let mut out: BTreeMap<_, BTreeMap<_, CardUse>> = BTreeMap::new();
    for p in sample.uses.iter().filter(|u| u.run == Some(run)) {
        let Some(id) = p.step else { continue };
        let device = p.card;
        let Some(card) = sample.cards.get(usize::from(device)).copied().flatten() else {
            continue;
        };
        if !holder.units.iter().any(|(d, _)| *d == device) {
            continue;
        }
        let total = out
            .entry(id)
            .or_default()
            .entry(device)
            .or_insert_with(|| super::card_use(device, Some(card)));
        super::add_process_use(total, p.used_mb, p.busy);
    }
    out.into_iter()
        .map(|(step, cards)| (step, cards.into_values().collect()))
        .collect()
}

#[derive(Debug)]
pub(super) struct Reading {
    run: Run,
    step: Option<StepId>,
    at: Instant,
    mj: u64,
}

/// Baseline for conservation-bounded proportional energy attribution on shared/shard cards.
#[derive(Debug)]
pub(super) struct SharedBaseline {
    at: Instant,
    mj: u64,
    /// Eligible runs observed on the device at `at`, with unambiguous step congruence.
    pub(super) eligible_runs: BTreeMap<Run, Option<StepId>>,
}

type Deltas = BTreeMap<Run, Vec<(Option<StepId>, Energy)>>;

impl Tenants {
    fn valid_energy_device(&self, device: u16) -> bool {
        let Some(file) = self.files.get(&device) else {
            return false;
        };
        !file.starts_with("/dev/nvidia-caps")
            && self.files.values().filter(|f| f == &file).count() == 1
    }

    fn reading(&self, now: Instant, sample: &Sample, device: u16, mj: u64) -> Option<Reading> {
        if !self.valid_energy_device(device) {
            return None;
        }
        let mut owners = self.runs.iter().flat_map(|(&run, h)| {
            h.units
                .iter()
                .filter(move |(d, _)| *d == device)
                .map(move |&(_, n)| (run, h, n))
        });
        let (run, holder, units) = owners.next()?;
        if owners.next().is_some()
            || holder.guest
            || holder.leaving
            || !holder.watching.measured
            || units == 0
            || units != *self.units.get(usize::from(device))?
        {
            return None;
        }
        // Keep even a quiet interval if the owner's process was present.
        // No process or a process outside the allocation means no attribution.
        let mut processes = sample.uses.iter().filter(|u| u.card == device);
        let first = processes.next()?;
        if first.run != Some(run) {
            return None;
        }
        let mut step = first.step;
        for p in processes {
            if p.run != Some(run) {
                return None;
            }
            if p.step != step {
                step = None;
            }
        }
        Some(Reading {
            run,
            step,
            at: now,
            mj,
        })
    }

    pub(super) fn deltas(&mut self, now: Instant, sample: &Sample) -> Deltas {
        let mut out = Deltas::new();
        let old = std::mem::take(&mut self.energy);
        for (i, card) in sample.cards.iter().enumerate() {
            let Some(mj) = card.and_then(|c| c.energy_mj) else {
                continue;
            };
            let Ok(device) = u16::try_from(i) else {
                continue;
            };
            let Some(next) = self.reading(now, sample, device, mj) else {
                continue;
            };
            if let Some(before) = old.get(&device).filter(|b| b.run == next.run) {
                let elapsed = now.saturating_duration_since(before.at).as_micros();
                if let Ok(us) = elapsed.try_into()
                    && let Some(energy) = Energy::between(before.mj, mj, us)
                {
                    let step = next.step.filter(|s| Some(*s) == before.step);
                    out.entry(next.run).or_default().push((step, energy));
                }
            }
            self.energy.insert(device, next);
        }
        out
    }

    /// Computes conservation-bounded, stranger-discounted proportional energy
    /// deltas for cards that do not qualify for exclusive whole-card attribution.
    pub(super) fn shared_deltas(&mut self, now: Instant, sample: &Sample) -> Deltas {
        let mut out = Deltas::new();
        let prev_shared = std::mem::take(&mut self.shared_energy);
        for (i, card) in sample.cards.iter().enumerate() {
            let Some(card) = card else {
                continue;
            };
            let Some(mj) = card.energy_mj else {
                continue;
            };
            let Ok(device) = u16::try_from(i) else {
                continue;
            };
            if !self.valid_energy_device(device) {
                continue;
            }
            // Exclusive whole-device attribution owns this card; never double-bill.
            if self.reading(now, sample, device, mj).is_some() {
                continue;
            }
            let all_on_device: Vec<_> = sample.uses.iter().filter(|u| u.card == device).collect();
            let mut eligible_runs: BTreeMap<Run, Option<StepId>> = BTreeMap::new();
            for p in &all_on_device {
                let Some(run) = p.run else { continue };
                let Some(holder) = self.runs.get(&run) else {
                    continue;
                };
                if holder.guest
                    || holder.leaving
                    || !holder.watching.measured
                    || !holder.units.iter().any(|&(d, u)| d == device && u > 0)
                {
                    continue;
                }
                eligible_runs
                    .entry(run)
                    .and_modify(|step| {
                        if *step != p.step {
                            *step = None;
                        }
                    })
                    .or_insert(p.step);
            }
            if let Some(before) = prev_shared.get(&device)
                && let Ok(us) = u64::try_from(now.saturating_duration_since(before.at).as_micros())
            {
                let (all_busy_known, sum_busy, sum_mem) = all_on_device.iter().fold(
                    (card.by_process, 0_u128, 0_u128),
                    |(known, busy, mem), p| {
                        (
                            known && p.busy.is_some(),
                            busy.saturating_add(u128::from(p.busy.unwrap_or(0))),
                            mem.saturating_add(u128::from(p.used_mb)),
                        )
                    },
                );
                let use_busy = all_busy_known && sum_busy > 0;
                let observations: Vec<(Option<Run>, u128, bool)> = all_on_device
                    .iter()
                    .map(|p| {
                        let weight = if use_busy {
                            u128::from(p.busy.unwrap_or(0))
                        } else if sum_mem > 0 {
                            u128::from(p.used_mb)
                        } else {
                            1
                        };
                        let full = p.run.is_some_and(|r| {
                            eligible_runs.contains_key(&r) && before.eligible_runs.contains_key(&r)
                        });
                        (p.run, weight, full)
                    })
                    .collect();
                if let Some((interval, attributed)) =
                    Energy::attribute_shared(before.mj, mj, us, &observations)
                {
                    for (run, attributed_mj) in attributed {
                        let now_step = eligible_runs.get(&run).copied().flatten();
                        let before_step = before.eligible_runs.get(&run).copied().flatten();
                        let step = now_step.filter(|s| Some(*s) == before_step);
                        out.entry(run).or_default().push((
                            step,
                            Energy {
                                mj: attributed_mj,
                                observed_us: interval.observed_us,
                            },
                        ));
                    }
                }
            }
            self.shared_energy.insert(
                device,
                SharedBaseline {
                    at: now,
                    mj,
                    eligible_runs,
                },
            );
        }
        out
    }
}

#[cfg(test)]
mod tests;
