//! Additional accounting for completed steps and jobs. Each optional group
//! is absent when its counters could not be read. A measured zero survives
//! merging, independently of what other nodes could measure.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// CPU bandwidth counters of the measured cgroups, summed over nodes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Throttling {
    /// Nodes that had all three counters.
    pub nodes: u32,
    /// Scheduling periods.
    pub periods: u64,
    /// Periods during which the cgroup was throttled.
    pub throttled: u64,
    /// Time throttled, as reported by cpu.stat, in microseconds.
    pub throttled_us: u64,
}

/// Memory observations in KiB. The file counter includes tmpfs and shmem.
/// Only the last two members are guaranteed to come from the same sample.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemorySamples {
    /// Nodes that provided a sample.
    pub nodes: u32,
    /// Individual observations, including the final one.
    pub samples: u64,
    /// Largest sampled anonymous memory.
    pub max_anon_kb: u64,
    /// Largest sampled file memory.
    pub max_file_kb: u64,
    /// Anonymous memory at the highest sampled sum on any node.
    pub peak_anon_kb: u64,
    /// File memory at that same instant on that node.
    pub peak_file_kb: u64,
}

impl MemorySamples {
    /// Adds one local sample without counting a new node. Larger anonymous
    /// memory breaks ties, so the same measurements always pick the same pair.
    pub fn observe(&mut self, anon_kb: u64, file_kb: u64) {
        self.nodes = 1;
        self.samples = self.samples.saturating_add(1);
        self.update(anon_kb, file_kb);
    }

    fn update(&mut self, anon: u64, file: u64) {
        self.max_anon_kb = self.max_anon_kb.max(anon);
        self.max_file_kb = self.max_file_kb.max(file);
        let key = |a: u64, f: u64| (u128::from(a) + u128::from(f), a);
        if key(anon, file) > key(self.peak_anon_kb, self.peak_file_kb) {
            self.peak_anon_kb = anon;
            self.peak_file_kb = file;
        }
    }

    fn plus(mut self, other: Self) -> Self {
        self.nodes = self.nodes.saturating_add(other.nodes);
        self.samples = self.samples.saturating_add(other.samples);
        self.max_anon_kb = self.max_anon_kb.max(other.max_anon_kb);
        self.max_file_kb = self.max_file_kb.max(other.max_file_kb);
        self.update(other.peak_anon_kb, other.peak_file_kb);
        self
    }
}

/// Hierarchical memory.events counters read at exit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Oom {
    /// Nodes with both counters.
    pub nodes: u32,
    /// Allocations that hit the cgroup's OOM condition.
    pub events: u64,
    /// Processes killed by an OOM killer.
    pub kills: u64,
}

/// Per-device GPU observations. Time is summed over devices. An unmeasurable
/// utilization never enters the denominator or masquerades as idle time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuSamples {
    /// Device observations, including those with memory only.
    pub samples: u64,
    /// Largest observed busy percentage on any device.
    pub max_busy: Option<u8>,
    /// Measured device microseconds with a utilization estimate.
    pub observed_us: u64,
    /// Of those device microseconds, the time spent computing.
    pub busy_us: u64,
}

impl GpuSamples {
    /// Records the share of a known interval spent running kernels.
    pub fn observe(&mut self, busy: Option<u8>, elapsed_us: u64) {
        self.samples = self.samples.saturating_add(1);
        if let Some(percent) = busy {
            let percent = percent.min(100);
            self.max_busy = self.max_busy.max(Some(percent));
            self.observed_us = self.observed_us.saturating_add(elapsed_us);
            let active = u128::from(elapsed_us) * u128::from(percent) / 100;
            self.busy_us = self.busy_us.saturating_add(active as u64);
        }
    }

    /// Percentage of observed device time spent computing, rounded to nearest.
    #[must_use]
    pub fn average(&self) -> Option<u8> {
        let duration = u128::from(self.observed_us);
        let pct = (100 * u128::from(self.busy_us) + duration / 2).checked_div(duration)?;
        Some(pct.min(100) as u8)
    }
}

/// Hardware energy deltas, exclusively attributed to one job (and at most
/// one step) over observed whole-device intervals.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Energy {
    /// Millijoules consumed over observed intervals.
    pub mj: u64,
    /// Sum of observed whole-device intervals in microseconds.
    pub observed_us: u64,
}

impl Energy {
    /// Difference between two readings with the same exclusive owner and
    /// device. Missing samples, meter resets and long gaps close a window.
    #[must_use]
    pub fn between(before_mj: u64, after_mj: u64, elapsed_us: u64) -> Option<Self> {
        if !(1..=5_000_000).contains(&elapsed_us) {
            return None;
        }
        Some(Self {
            mj: after_mj.checked_sub(before_mj)?,
            observed_us: elapsed_us,
        })
    }

    /// Attributes a shared-device energy interval proportionally across
    /// full-interval owners while discounting strangers (`None`) and
    /// partial-interval owners (`full_interval == false`).
    ///
    /// Returns `None` if `elapsed_us` or the counter delta fails
    /// [`Self::between`], or if the total observation weight is zero.
    #[must_use]
    pub fn attribute_shared<K: Ord + Copy>(
        before_mj: u64,
        after_mj: u64,
        elapsed_us: u64,
        observations: &[(Option<K>, u128, bool)],
    ) -> Option<(Self, BTreeMap<K, u64>)> {
        let interval = Self::between(before_mj, after_mj, elapsed_us)?;
        let mut total_weight = 0_u128;
        let mut run_weights: BTreeMap<K, u128> = BTreeMap::new();
        for &(owner, weight, full_interval) in observations {
            total_weight = total_weight.saturating_add(weight);
            if let Some(key) = owner
                && full_interval
            {
                let entry = run_weights.entry(key).or_default();
                *entry = entry.saturating_add(weight);
            }
        }
        if total_weight == 0 {
            return None;
        }
        let mj_limit = u128::from(interval.mj);
        let attributed = run_weights
            .into_iter()
            .map(|(key, run_weight)| {
                let share = mj_limit.saturating_mul(run_weight) / total_weight;
                let mj = u64::try_from(share.min(mj_limit)).unwrap_or(interval.mj);
                (key, mj)
            })
            .collect();
        Some((interval, attributed))
    }

    /// Combines disjoint intervals or different devices.
    #[must_use]
    pub const fn plus(self, other: Self) -> Self {
        Self {
            mj: self.mj.saturating_add(other.mj),
            observed_us: self.observed_us.saturating_add(other.observed_us),
        }
    }
}

/// Protocol-4 usage extension. Missing fields identify unavailable counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Measurements {
    /// CPU bandwidth throttling.
    pub cpu: Option<Throttling>,
    /// Sampled memory components.
    pub memory: Option<MemorySamples>,
    /// Highest kernel memory.peak in KiB, including other kernel charges.
    pub charged_peak_kb: Option<u64>,
    /// Out-of-memory and kill counts.
    pub oom: Option<Oom>,
    /// Per-device observations.
    pub gpu: Option<GpuSamples>,
    /// Direct GPU energy counter deltas.
    pub energy: Option<Energy>,
}

/// Missing observations are neutral. Keep the absence if nobody measured it.
pub(super) fn combine<T>(a: Option<T>, b: Option<T>, plus: impl FnOnce(T, T) -> T) -> Option<T> {
    match (a, b) {
        (Some(left), Some(right)) => Some(plus(left, right)),
        (known, None) | (None, known) => known,
    }
}

impl Measurements {
    pub(super) fn plus(self, other: Self) -> Self {
        Self {
            cpu: combine(self.cpu, other.cpu, |a, b| Throttling {
                nodes: a.nodes.saturating_add(b.nodes),
                periods: a.periods.saturating_add(b.periods),
                throttled: a.throttled.saturating_add(b.throttled),
                throttled_us: a.throttled_us.saturating_add(b.throttled_us),
            }),
            memory: combine(self.memory, other.memory, MemorySamples::plus),
            charged_peak_kb: self.charged_peak_kb.max(other.charged_peak_kb),
            oom: combine(self.oom, other.oom, |a, b| Oom {
                nodes: a.nodes.saturating_add(b.nodes),
                events: a.events.saturating_add(b.events),
                kills: a.kills.saturating_add(b.kills),
            }),
            gpu: combine(self.gpu, other.gpu, |a, b| GpuSamples {
                samples: a.samples.saturating_add(b.samples),
                max_busy: a.max_busy.max(b.max_busy),
                observed_us: a.observed_us.saturating_add(b.observed_us),
                busy_us: a.busy_us.saturating_add(b.busy_us),
            }),
            energy: combine(self.energy, other.energy, Energy::plus),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job::Usage;

    #[test]
    fn missing_is_neutral_peaks_keep_the_pair_and_totals_saturate() {
        let observed = |anon, file, kills| {
            let mut memory = MemorySamples::default();
            memory.observe(anon, file);
            Usage {
                measurements: Some(Measurements {
                    memory: Some(memory),
                    oom: Some(Oom {
                        nodes: 1,
                        events: kills,
                        kills,
                    }),
                    energy: Some(Energy {
                        mj: kills,
                        observed_us: 10,
                    }),
                    ..Measurements::default()
                }),
                ..Usage::default()
            }
        };
        let a = observed(1, 10, u64::MAX);
        let b = observed(10, 1, 2);
        let combined = a.plus(b);
        assert_eq!(combined, b.plus(a));
        assert_eq!(combined.plus(Usage::default()), combined);
        let d = combined.measurements.unwrap();
        let peak = d.memory.unwrap();
        assert_eq!(
            (
                peak.nodes,
                peak.samples,
                peak.peak_anon_kb,
                peak.peak_file_kb
            ),
            (2, 2, 10, 1)
        );
        assert_eq!(d.oom.unwrap().kills, u64::MAX);
        assert_eq!(
            d.energy.unwrap(),
            Energy {
                mj: u64::MAX,
                observed_us: 20
            }
        );
        assert!(d.cpu.is_none() && d.gpu.is_none());
    }
}
