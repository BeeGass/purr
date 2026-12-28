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
        let total = out.entry(id).or_default().entry(device).or_insert(CardUse {
            device,
            mem_mb: card.mem_mb,
            used_mb: 0,
            busy: card.by_process.then_some(0),
            slowed: card.slowed,
            clock: card.clock,
        });
        total.used_mb = total.used_mb.saturating_add(p.used_mb);
        total.busy = total
            .busy
            .zip(p.busy)
            .map(|(a, b)| a.saturating_add(b).min(100));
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

type Deltas = BTreeMap<Run, Vec<(Option<StepId>, Energy)>>;

impl Tenants {
    fn reading(&self, now: Instant, sample: &Sample, device: u16, mj: u64) -> Option<Reading> {
        let file = self.files.get(&device)?;
        if file.starts_with("/dev/nvidia-caps")
            || self.files.values().filter(|f| f == &file).count() != 1
        {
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
}

#[cfg(test)]
mod tests;
