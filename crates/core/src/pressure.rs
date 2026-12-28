//! Attributed site telemetry for ranking otherwise feasible placements.
//! Data affinity never removes a hardware or accounting constraint.

use crate::spec::JobSpec;
use crate::time::{Span, Time};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialOrd, Ord, PartialEq, Eq, Serialize, Deserialize)]
struct Key {
    workload: crate::pairing::Key,
    nodes: u32,
    tasks: u32,
    cpus: u32,
    devices: Vec<(String, Option<String>, u32, u8)>,
    profile: Option<String>,
}

impl Key {
    fn of(spec: &JobSpec) -> Option<Self> {
        let r = &spec.res;
        let nodes = r.min_nodes.max(1);
        if r.max_nodes.is_some_and(|n| n != nodes)
            || r.gres.len() > 32
            || r.gres
                .iter()
                .any(|g| g.kind.len() > 128 || g.model.as_ref().is_some_and(|s| s.len() > 128))
        {
            return None;
        }
        Some(Self {
            workload: crate::pairing::Key::of(spec)?,
            nodes,
            tasks: r.ntasks.unwrap_or(nodes),
            cpus: r.cpus_per_task.unwrap_or(1),
            devices: r
                .gres
                .iter()
                .map(|g| (g.kind.clone(), g.model.clone(), g.count, g.per as u8))
                .collect(),
            profile: r.hardware_profile().map(str::to_owned),
        })
    }
}

/// A bounded high-water mark per authenticated workload and resource shape.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profiles(BTreeMap<Key, (Time, u32)>);

impl Profiles {
    /// Charge an observed maximum for seven days after its last observation.
    #[must_use]
    pub fn prediction(&self, spec: &JobSpec, now: Time) -> Option<u32> {
        let (at, watts) = self.0.get(&Key::of(spec)?)?;
        (now >= *at && now - *at < Span::from_secs(7 * 86400)).then_some(*watts)
    }

    pub(crate) fn learn(&mut self, spec: &JobSpec, now: Time, watts: u32) {
        let Some(key) = Key::of(spec) else { return };
        if self.0.len() >= 4096
            && !self.0.contains_key(&key)
            && let Some((old, _)) = self.0.iter().min_by_key(|(_, (seen, _))| *seen)
        {
            self.0.remove(&old.clone());
        }
        if self.prediction(spec, now).is_none_or(|old| old <= watts) {
            self.0.insert(key, (now, watts));
        }
    }
}

/// A dataset tag matches a data_TAG feature or a fresh cache report.
#[must_use]
pub fn dataset(tag: &str) -> bool {
    !tag.is_empty()
        && tag.len() <= 128
        && tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// One atomic site sample. Temperatures are nonnegative whole degrees C,
/// power is watts, traffic is megabits/s and queue time is microseconds.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sample {
    /// Inlet sensor.
    pub inlet: u32,
    /// Hottest GPU.
    pub gpu: u32,
    /// Node power including accelerators.
    pub watts: u32,
    /// Measured traffic out of the rack.
    pub mbps: u32,
    /// NIC queue delay.
    pub queue_us: u32,
    /// Validated local data tags.
    pub datasets: Vec<String>,
}

impl Sample {
    /// Reports from the wire and from the meter must satisfy the same limits.
    #[must_use]
    pub fn valid(&self) -> bool {
        self.inlet <= 150
            && self.gpu <= 150
            && self.watts <= 1_000_000
            && self.queue_us <= 60_000_000
            && self.datasets.len() <= 256
            && self.datasets.iter().all(|s| dataset(s))
    }

    /// The site replaces a single line atomically. Refuse partial records.
    #[must_use]
    pub fn parse(line: &str) -> Option<Self> {
        let mut words = line.split_ascii_whitespace();
        let sample = Self {
            inlet: words.next()?.parse().ok()?,
            gpu: words.next()?.parse().ok()?,
            watts: words.next()?.parse().ok()?,
            mbps: words.next()?.parse().ok()?,
            queue_us: words.next()?.parse().ok()?,
            datasets: words.take(257).map(str::to_owned).collect(),
        };
        sample.valid().then_some(sample)
    }
}

/// Link load in thousandths. Reservations and measurements overlap, so
/// use the greater of the two. Zero LinkSpeed means unknown capacity.
#[must_use]
pub fn per_mille(reserved: u64, measured: u64, capacity: u32) -> u32 {
    (u128::from(reserved.max(measured)) * 1000)
        .checked_div(u128::from(capacity))
        .unwrap_or(0)
        .min(10_000) as u32
}

/// Integer preference within a node weight and availability class.
/// The leading cache bit dominates every possible sum below it.
#[must_use]
pub fn cost(miss: bool, path: u32, rack_watts: u64, meter: Option<&Sample>) -> u32 {
    let local = meter.map_or(0, |m| {
        m.inlet.min(150) * 50 + m.gpu.min(150) * 25 + m.queue_us.min(100_000) / 10
    });
    (u32::from(miss) << 20)
        + path.min(10_000) * 10
        + (rack_watts.min(1_000_000) / 100) as u32
        + local
}
