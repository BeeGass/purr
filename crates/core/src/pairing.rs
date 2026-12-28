//! Per-process GPU activity, aggregated by run and device. Only the ranking
//! of otherwise eligible allocations uses it. All levels are percentages.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::ids::{BlobId, Run};
use crate::spec::JobSpec;
use crate::time::{Span, Time};

/// Unknown optional counters contribute neutral pressure to a comparison.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Load {
    /// Multiprocessor activity, or attributed kernel duty on other drivers.
    pub compute: u8,
    /// Fraction of physical card memory occupied by the job.
    pub resident: u8,
    /// Device memory activity.
    pub memory: Option<u8>,
    /// Tensor unit activity.
    pub tensor: Option<u8>,
    /// Host link activity.
    pub pcie: Option<u8>,
    /// Direct GPU link activity.
    pub nvlink: Option<u8>,
}

impl Load {
    /// Invalid measurements are never predictions.
    #[must_use]
    pub fn valid(self) -> bool {
        self.compute <= 100
            && self.resident <= 100
            && [self.memory, self.tensor, self.pcie, self.nvlink]
                .into_iter()
                .flatten()
                .all(|v| v <= 100)
    }

    /// Add simultaneous processes. A card cannot be more than fully busy.
    pub fn combine(&mut self, other: Self) {
        self.merge(other, |a, b| a.saturating_add(b).min(100));
    }

    fn merge(&mut self, other: Self, f: impl Fn(u8, u8) -> u8) {
        let with = |a, b| match (a, b) {
            (Some(x), Some(y)) => Some(f(x, y)),
            _ => a.or(b),
        };
        self.compute = f(self.compute, other.compute);
        self.resident = f(self.resident, other.resident);
        self.memory = with(self.memory, other.memory);
        self.tensor = with(self.tensor, other.tensor);
        self.pcie = with(self.pcie, other.pcie);
        self.nvlink = with(self.nvlink, other.nvlink);
    }

    /// Dot product in six dimensions. An unknown preference has zero
    /// weight. An unknown live rate uses the midpoint of the scale.
    #[must_use]
    pub fn interference(self, live: Option<Self>) -> u32 {
        let dot = |demand: Option<u8>, pressure: Option<u8>| {
            u32::from(demand.unwrap_or(0)) * u32::from(pressure.unwrap_or(50))
        };
        dot(Some(self.compute), live.map(|l| l.compute))
            + dot(Some(self.resident), live.map(|l| l.resident))
            + dot(self.memory, live.and_then(|l| l.memory))
            + dot(self.tensor, live.and_then(|l| l.tensor))
            + dot(self.pcie, live.and_then(|l| l.pcie))
            + dot(self.nvlink, live.and_then(|l| l.nvlink))
    }
}

/// One measurement attributed by the node daemon to the current allocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observation {
    /// Attempt at the time of collection.
    pub run: Run,
    /// Index in this node's device configuration.
    pub device: u16,
    /// Per-run activity on this card.
    pub load: Load,
}

/// Learns a bounded moving average, weighting at most seven older samples.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Mean {
    pub(crate) load: Load,
    pub(crate) samples: u32,
}

impl Mean {
    pub(crate) fn observe(&mut self, sample: Load) {
        let n = self.samples.min(7);
        self.load.merge(sample, |old, next| {
            ((u32::from(old) * n + u32::from(next) + n.div_ceil(2)) / (n + 1)) as u8
        });
        self.samples = self.samples.saturating_add(1);
    }
}

/// Never learn from another user's job under the same name. Retaining
/// command arguments would risk keeping credentials after the job expires.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct Key {
    uid: u32,
    name: String,
    script: Option<BlobId>,
    program: String,
}

impl Key {
    pub(crate) fn of(spec: &JobSpec) -> Option<Self> {
        let program = if spec.script.is_some() {
            ""
        } else {
            spec.argv.first().map_or("", String::as_str)
        };
        if spec.name.is_empty() || spec.name.len() > 256 || program.len() > 256 {
            return None;
        }
        Some(Self {
            uid: spec.cred.uid,
            name: spec.name.clone(),
            script: spec.script,
            program: program.to_owned(),
        })
    }
}

/// Completed attempts survive restart. Live pressure never does.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profiles(BTreeMap<Key, (Time, Mean)>);

impl Profiles {
    /// A prediction learned from earlier runs of this workload.
    #[must_use]
    pub fn prediction(&self, spec: &JobSpec, now: Time) -> Option<Load> {
        if self.0.is_empty() {
            return None;
        }
        let (seen, mean) = self.0.get(&Key::of(spec)?)?;
        (now >= *seen && now - *seen < Span::from_secs(7 * 86_400)).then_some(mean.load)
    }

    pub(crate) fn learn(&mut self, spec: &JobSpec, at: Time, load: Load) {
        const LIMIT: usize = 4096;
        let Some(key) = Key::of(spec) else { return };
        if self.0.len() >= LIMIT
            && !self.0.contains_key(&key)
            && let Some((oldest, _)) = self.0.iter().min_by_key(|(_, (when, _))| *when)
        {
            self.0.remove(&oldest.clone());
        }
        let (seen, mean) = self.0.entry(key).or_default();
        *seen = at;
        mean.observe(load);
    }
}
