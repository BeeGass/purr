//! One set of fields for sacct columns, JSON and agent records. Values are
//! in the unit named by the column, independent of --units and locale.

use purr_core::job::{Measurements, Step, Throttling, Usage};

use super::fields::Field;
use crate::json::Json;

type Counter = (
    &'static str,
    &'static str,
    fn(&Usage, &Measurements) -> Option<u64>,
);

const COUNTERS: &[Counter] = &[
    ("CPUPeriods", "cpu_periods", |_, m| Some(m.cpu?.periods)),
    ("CPUThrottledPeriods", "cpu_throttled_periods", |_, m| {
        Some(m.cpu?.throttled)
    }),
    ("CPUThrottledUS", "cpu_throttled_us", |_, m| {
        Some(m.cpu?.throttled_us)
    }),
    ("CPUMeasuredNodes", "cpu_measured_nodes", |_, m| {
        Some(m.cpu?.nodes.into())
    }),
    ("MemPeakKB", "mem_peak_kib", |_, m| m.charged_peak_kb),
    ("MaxAnonKB", "max_anon_kib", |_, m| {
        Some(m.memory?.max_anon_kb)
    }),
    ("MaxFileKB", "max_file_kib", |_, m| {
        Some(m.memory?.max_file_kb)
    }),
    ("PeakAnonKB", "peak_anon_kib", |_, m| {
        Some(m.memory?.peak_anon_kb)
    }),
    ("PeakFileKB", "peak_file_kib", |_, m| {
        Some(m.memory?.peak_file_kb)
    }),
    ("MemorySamples", "memory_samples", |_, m| {
        Some(m.memory?.samples)
    }),
    ("MemoryMeasuredNodes", "memory_measured_nodes", |_, m| {
        Some(m.memory?.nodes.into())
    }),
    ("OOMEvents", "oom_events", |_, m| Some(m.oom?.events)),
    ("OOMKills", "oom_kills", |_, m| Some(m.oom?.kills)),
    ("OOMMeasuredNodes", "oom_measured_nodes", |_, m| {
        Some(m.oom?.nodes.into())
    }),
    ("GPUMemMaxMiB", "gpu_mem_max_mib", |u, m| {
        m.gpu.map(|_| u.gpu_mem_mb)
    }),
    ("GPUUtilMax", "gpu_util_max", |_, m| {
        m.gpu?.max_busy.map(u64::from)
    }),
    ("GPUUtilAvg", "gpu_util_avg", |_, m| {
        m.gpu?.average().map(u64::from)
    }),
    ("GPUSamples", "gpu_samples", |_, m| Some(m.gpu?.samples)),
    ("GPUObservedUS", "gpu_observed_us", |_, m| {
        Some(m.gpu?.observed_us)
    }),
    ("GPUBusyUS", "gpu_busy_us", |_, m| Some(m.gpu?.busy_us)),
    ("GPUEnergyMJ", "gpu_energy_mj", |_, m| Some(m.energy?.mj)),
    ("GPUEnergyObservedUS", "gpu_energy_observed_us", |_, m| {
        Some(m.energy?.observed_us)
    }),
];

/// CPU bandwidth counters belong to the cgroup on which the quota was
/// imposed. Unlike memory.events they are not hierarchical. Show both
/// levels independently because parent and child waits can overlap.
type StepCounter = (&'static str, &'static str, fn(Throttling) -> u64);
const CHILDREN: &[StepCounter] = &[
    ("StepCPUPeriods", "step_cpu_periods", |cpu| cpu.periods),
    (
        "StepCPUThrottledPeriods",
        "step_cpu_throttled_periods",
        |cpu| cpu.throttled,
    ),
    ("StepCPUThrottledUS", "step_cpu_throttled_us", |cpu| {
        cpu.throttled_us
    }),
];

fn step_sum(steps: &[Step], read: fn(Throttling) -> u64) -> Option<u64> {
    steps
        .iter()
        .filter_map(|s| s.usage.measurements?.cpu)
        .map(read)
        .reduce(u64::saturating_add)
}

pub(super) fn fields() -> impl Iterator<Item = Field> {
    COUNTERS
        .iter()
        .map(|c| c.0)
        .chain(CHILDREN.iter().map(|c| c.0))
        .map(|name| Field {
            name,
            width: name.len().max(20),
            right: true,
        })
}

pub(super) fn column(name: &str, usage: &Usage, steps: &[Step]) -> Option<String> {
    if let Some((_, _, read)) = CHILDREN.iter().find(|c| name == c.0) {
        return Some(step_sum(steps, *read).map_or_else(String::new, |n| n.to_string()));
    }
    let m = usage.measurements.as_ref()?;
    if let Some(energy) = m.energy {
        let joules = energy.mj / 1000;
        match name {
            "ConsumedEnergy" => return Some(format!("{joules}.{:03}", energy.mj % 1000)),
            "ConsumedEnergyRaw" => return Some(joules.to_string()),
            _ => {}
        }
    }
    let (_, _, read) = COUNTERS.iter().find(|c| name == c.0)?;
    Some(read(usage, m).map_or_else(String::new, |n| n.to_string()))
}

pub(crate) fn json(j: &mut Json, usage: &Usage, steps: &[Step]) {
    if let Some(m) = &usage.measurements {
        j.obj("purr_usage", |j| {
            for (_, key, read) in COUNTERS {
                if let Some(n) = read(usage, m) {
                    j.raw(key, n);
                }
            }
            for (_, key, read) in CHILDREN {
                if let Some(n) = step_sum(steps, *read) {
                    j.raw(key, n);
                }
            }
        });
    }
}
