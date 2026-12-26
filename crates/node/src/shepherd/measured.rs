//! What the daemon has measured on the GPUs of the run. The totals live here, with the
//! shepherd, because it lives as long as the job; so do its share of their memory and for how
//! long they have been idle.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::time::{Duration, Instant};

use purr_core::job::{NodeEnd, StepId};
use purr_core::msg::{GpuMem, GpuUse};
use purr_core::time::Span;

use super::{Shepherd, clock, span};
use crate::gpu::Gpus;
use crate::proto::{CardUse, FromShepherd};

/// A longer gap between two measurements counts for this much: nobody saw what happened.
const GAP: Duration = Duration::from_secs(5);

#[derive(Debug, Default)]
pub(super) struct Measured {
    /// By position of the GPU.
    memory: BTreeMap<u16, GpuMem>,
    /// The most memory the job has held on all of them at once, in MB.
    pub(super) peak_mb: u64,
    /// How long kernels ran, summed over the GPUs, in microseconds.
    pub(super) gpu_us: u64,
    /// Percentage of the time in which they ran, averaged over the GPUs, as last measured.
    pub(super) busy: u8,
    /// For how long the job has used none of them.
    pub(super) idle: Duration,
    /// For how long one of them was slowed down while the job ran, in microseconds.
    pub(super) slowed_us: u64,
    /// The clock of each GPU on which kernels ran, in MHz, times for how long, and how long
    /// that was, in microseconds.
    clocked: (u64, u64),
    last: Option<Instant>,
    /// The job has been told that its GPUs are idle, and they still are.
    warned: bool,
}

impl Measured {
    /// Takes a measurement of a job that has run, or been `stopped`, since the one before.
    pub(super) fn take(&mut self, cards: &[CardUse], now: Instant, stopped: bool) {
        let before = self.last.replace(now);
        let elapsed = before.map_or(Duration::ZERO, |at| (now - at).min(GAP));
        let us = elapsed.as_micros() as u64;
        let mut changed = false;
        let mut total = 0;
        let mut busy = 0;
        for card in cards {
            let fresh = GpuMem {
                device: card.device,
                ..GpuMem::default()
            };
            let memory = self.memory.entry(card.device).or_insert(fresh);
            changed |= memory.used_mb != card.used_mb;
            memory.used_mb = card.used_mb;
            memory.peak_mb = memory.peak_mb.max(card.used_mb);
            total += card.used_mb;
            let percent = u64::from(card.busy.unwrap_or(0));
            busy += percent;
            self.gpu_us += us * percent / 100;
            if percent > 0 && card.clock > 0 {
                self.clocked.0 += u64::from(card.clock) * us;
                self.clocked.1 += us;
            }
        }
        if !stopped && cards.iter().any(|c| c.slowed) {
            self.slowed_us += us;
        }
        self.peak_mb = self.peak_mb.max(total);
        self.busy = (busy / (cards.len() as u64).max(1)) as u8;
        // Where nobody can tell what it computes, it is not taken to be idle.
        if changed || cards.iter().any(|c| c.busy != Some(0)) {
            self.idle = Duration::ZERO;
            self.warned = false;
        } else if !stopped {
            self.idle += elapsed;
        }
    }

    /// The average clock in MHz over the time in which kernels ran; zero if unknown.
    pub(super) fn mhz(&self) -> u32 {
        let (sum, time) = self.clocked;
        ((sum + time / 2).checked_div(time)).map_or(0, |mhz| mhz as u32)
    }

    /// Memory now and at most, on each GPU.
    pub(super) fn memory(&self) -> Vec<GpuMem> {
        self.memory.values().copied().collect()
    }

    /// True the first time the GPUs have been idle for `after`, and again after they were used.
    pub(super) fn warn(&mut self, after: Duration) -> bool {
        let due = !self.warned && self.idle >= after;
        self.warned |= due;
        due
    }

    /// The first GPU on which the job holds more memory than its shards allow, in words.
    pub(super) fn over_share(cards: &[CardUse], gpus: &Gpus) -> Option<String> {
        gpus.held().iter().filter(|h| h.shard).find_map(|held| {
            let card = cards.iter().find(|c| c.device == held.position)?;
            let (index, of) = gpus.shares_of(held.position)?;
            let limit = card.mem_mb * u64::from(held.units.min(of)) / u64::from(of);
            (held.units < of && card.used_mb > limit).then(|| {
                format!(
                    "used {} MB of memory on GPU {index}, but {} of its {of} shards allow {limit} MB",
                    card.used_mb, held.units
                )
            })
        })
    }
}

impl Shepherd {
    /// Takes in what the daemon measured on the run's GPUs, acts on it and says how things
    /// stand.
    pub(super) fn measure(&mut self, cards: &[CardUse]) {
        self.measured
            .take(cards, Instant::now(), self.frozen.is_some());
        let bound = self.info.alloc.guest || self.order.params.enforce_shards;
        if self.ending.is_none()
            && bound
            && let Some(over) = Measured::over_share(cards, &self.gpus)
        {
            self.end = NodeEnd::ShardLimit;
            self.note = Some(over.clone());
            self.tell_job(&format!("slurmstepd: error: {over}\n"));
            self.end_job(None);
        }
        let sharing = self.info.sharing;
        // Kept for later while there is no output to write it into, as before the first step
        // of an allocation.
        let listening = self.running_steps().next().is_some();
        if self.ending.is_none()
            && listening
            && let Some(after) = sharing.idle_warn
            && self.measured.warn(span(after))
        {
            let job = self.info.run.job;
            let mut text = format!(
                "slurmstepd: warning: job {job} has not used its GPUs for {}",
                clock(span(after))
            );
            if let Some(end) = sharing.idle_end {
                // Writing into a string cannot fail.
                let _ = write!(
                    text,
                    "; it is cancelled when that reaches {}",
                    clock(span(end))
                );
            }
            text.push('\n');
            self.tell_job(&text);
        }
        self.tell_daemon(FromShepherd::Gpus(GpuUse {
            run: self.info.run,
            memory: self.measured.memory(),
            busy: self.measured.busy,
            idle: Span(i64::try_from(self.measured.idle.as_millis()).unwrap_or(i64::MAX)),
            frozen: self.paused,
        }));
    }

    /// Writes into the output of the batch script, or else of every step.
    fn tell_job(&mut self, text: &str) {
        let batch = self
            .running_steps()
            .find(|(_, s)| s.plan.id == StepId::Batch)
            .map(|(serial, _)| *serial);
        let serials = match batch {
            Some(serial) => vec![serial],
            None => self.running_steps().map(|(s, _)| *s).collect(),
        };
        for serial in serials {
            self.tell(serial, text);
        }
    }
}

#[cfg(test)]
mod tests;
