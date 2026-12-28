//! What associations and QOS have used, decayed with `PriorityDecayHalfLife`.
//!
//! All of it is integers: a value is true for the time written beside it and is brought forward
//! when it is asked for, never by asking, and a replay of the log computes the same. Usage is
//! counted in millionths of a resource times milliseconds, so that a `UsageFactor` loses
//! nothing.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::{Accounts, Change, Charge, ONE};
use crate::time::{Span, Time};

/// One in 64-bit fixed point.
const UNIT: u128 = 1 << 64;

/// 2^(-1/2^k) for k = 1 to 32, in 64-bit fixed point.
const ROOTS: [u64; 32] = roots();

const fn roots() -> [u64; 32] {
    let mut out = [0; 32];
    // A half in 128-bit fixed point: its root is the first one.
    let mut x: u128 = 1 << 127;
    let mut k = 0;
    while k < 32 {
        let root = x.isqrt();
        out[k] = root as u64;
        x = root << 64;
        k += 1;
    }
    out
}

/// 1 / ln 2 in 32-bit fixed point.
const PER_LN2: u128 = per_ln2();

const fn per_ln2() -> u128 {
    // ln 2 = 1/2 + 1/8 + 1/24 + ..., in 64-bit fixed point.
    let mut ln2: u128 = 0;
    let mut k = 1;
    while k <= 64 {
        ln2 += (UNIT / k) >> k;
        k += 1;
    }
    (1 << 96) / ln2
}

/// `v * f / 2^64` for `f` up to one.
fn scale(v: u128, f: u128) -> u128 {
    if f >= UNIT {
        return v;
    }
    let (high, low) = (v >> 64, v & (UNIT - 1));
    high * f + ((low * f) >> 64)
}

/// 2^(-t/half) in 64-bit fixed point.
fn power(t: i64, half: i64) -> u128 {
    let (t, half) = (t.max(0) as u128, half.max(1) as u128);
    let halvings = t / half;
    if halvings >= 64 {
        return 0;
    }
    let fraction = ((t % half) << 32) / half;
    let mut out = UNIT;
    for (k, root) in ROOTS.iter().enumerate() {
        if fraction >> (31 - k) & 1 == 1 {
            out = scale(out, u128::from(*root));
        }
    }
    out >> halvings
}

/// What is left of `value` after `after`. A half-life of zero keeps everything.
#[must_use]
pub fn decayed(value: u128, after: Span, half: Span) -> u128 {
    if half.0 <= 0 || after.0 <= 0 {
        return value;
    }
    scale(value, power(after.0, half.0))
}

/// What holding `rate` for `ran` is worth at the end of that time: the integral of the rate,
/// each moment decayed from then until the end. Without decay it is the plain product.
#[must_use]
pub fn gathered(rate: u128, ran: Span, half: Span) -> u128 {
    let ran = ran.0.max(0);
    if half.0 <= 0 {
        return rate.saturating_mul(ran as u128);
    }
    let lost = UNIT - power(ran, half.0);
    let whole = scale(rate.saturating_mul(half.0 as u128), lost);
    // Divided by ln 2.
    whole.saturating_mul(PER_LN2) >> 32
}

/// What one association or QOS has used.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// When the values are true.
    pub at: Time,
    /// Billing seconds: what fair share is about.
    pub billing: u128,
    /// Wall time of jobs.
    pub wall: u128,
    /// Each kind of resource.
    pub tres: BTreeMap<String, u128>,
}

/// Millionths of a resource times milliseconds that one unit held for a second comes to.
pub const PER_SECOND: u128 = ONE as u128 * 1000;

/// Millionths times milliseconds of a minute.
pub const PER_MINUTE: u128 = PER_SECOND * 60;

impl Usage {
    /// The values brought forward to a time.
    #[must_use]
    pub fn at(&self, now: Time, half: Span) -> Self {
        let after = now - self.at;
        if half.0 <= 0 || after.0 <= 0 {
            return self.clone();
        }
        Self {
            at: now,
            billing: decayed(self.billing, after, half),
            wall: decayed(self.wall, after, half),
            tres: (self.tres.iter())
                .map(|(name, v)| (name.clone(), decayed(*v, after, half)))
                .collect(),
        }
    }

    /// Adds what an attempt of a job held, with the half-life it says.
    pub fn charge(&mut self, charge: &Charge, half: Span) {
        let end = charge.at.max(self.at);
        *self = self.at(end, half);
        self.at = end;
        let factor = u128::from(charge.factor);
        // What the attempt itself gathered had partly decayed by the time of this record.
        let since = end - charge.at;
        let share = |amount: u64| {
            let rate = u128::from(amount).saturating_mul(factor);
            decayed(gathered(rate, charge.ran, half), since, half)
        };
        self.billing = self.billing.saturating_add(share(charge.billing));
        self.wall = self.wall.saturating_add(share(1));
        for (name, amount) in &charge.tres {
            let slot = self.tres.entry(name.clone()).or_default();
            *slot = slot.saturating_add(share(*amount));
        }
    }

    /// Takes away all of it, as `RawUsage=0` does.
    pub fn reset(&mut self, at: Time) {
        *self = Self {
            at: at.max(self.at),
            ..Self::default()
        };
    }

    /// Adds what another had gathered.
    fn more(&mut self, other: &Self, half: Span) {
        let now = self.at.max(other.at);
        let other = other.at(now, half);
        *self = self.at(now, half);
        self.at = now;
        self.billing = self.billing.saturating_add(other.billing);
        self.wall = self.wall.saturating_add(other.wall);
        for (name, amount) in &other.tres {
            let slot = self.tres.entry(name.clone()).or_default();
            *slot = slot.saturating_add(*amount);
        }
    }

    /// Takes away what another had gathered.
    fn less(&mut self, other: &Self, half: Span) {
        let now = self.at.max(other.at);
        let other = other.at(now, half);
        *self = self.at(now, half);
        self.at = now;
        self.billing = self.billing.saturating_sub(other.billing);
        self.wall = self.wall.saturating_sub(other.wall);
        for (name, amount) in &other.tres {
            if let Some(slot) = self.tres.get_mut(name) {
                *slot = slot.saturating_sub(*amount);
            }
        }
    }
}

/// The usage of every association and QOS that has any.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Books {
    /// By association id.
    pub assocs: BTreeMap<u32, Usage>,
    /// By QOS id.
    pub qos: BTreeMap<u32, Usage>,
    /// When everything was last reset for `PriorityUsageResetPeriod`.
    pub reset: Time,
}

impl Books {
    /// Carries out what a change says of usage. The database is that of the time.
    pub fn apply(&mut self, db: &Accounts, change: &Change) {
        match change {
            Change::Used(charge) => {
                for id in &charge.assocs {
                    let usage = self.assocs.entry(*id).or_default();
                    usage.charge(charge, charge.half_life);
                }
                for &(id, decays) in &charge.qos {
                    let half = if decays { charge.half_life } else { Span(0) };
                    self.qos.entry(id).or_default().charge(charge, half);
                }
            }
            Change::Reset {
                assocs,
                qos,
                half_life,
            } => self.reset_these(db, assocs, qos, *half_life),
            Change::ResetAll(at) => {
                self.assocs.clear();
                self.qos.clear();
                self.reset = *at;
            }
            Change::DropAssoc(id) => {
                self.assocs.remove(id);
            }
            Change::DropQos(id) => {
                self.qos.remove(id);
            }
            Change::Moved {
                assoc,
                from,
                half_life,
            } => self.moved(db, *assoc, *from, *half_life),
            _ => {}
        }
    }

    /// Takes what an association has used from those that were above it, and gives it to those
    /// that are now, as Slurm does when an account is moved.
    fn moved(&mut self, db: &Accounts, assoc: u32, from: u32, half: Span) {
        let Some(gone) = self.assocs.get(&assoc).cloned() else {
            return;
        };
        let to = db.assoc(assoc).map_or(0, |a| a.parent);
        let old: Vec<u32> = db.path(from).map(|(id, _)| id).collect();
        let new: Vec<u32> = db.path(to).map(|(id, _)| id).collect();
        for id in old.iter().filter(|id| !new.contains(id)) {
            if let Some(usage) = self.assocs.get_mut(id) {
                usage.less(&gone, half);
            }
        }
        for &id in new.iter().filter(|id| !old.contains(id)) {
            self.assocs.entry(id).or_default().more(&gone, half);
        }
    }

    fn reset_these(&mut self, db: &Accounts, assocs: &[u32], qos: &[u32], half: Span) {
        for &id in assocs {
            let parent = db.assoc(id).map_or(0, |a| a.parent);
            // Those above are only told once, by the highest of those that are reset.
            if assocs.contains(&parent) {
                continue;
            }
            let Some(gone) = self.assocs.get(&id).cloned() else {
                continue;
            };
            for (above, _) in db.path(parent) {
                if let Some(usage) = self.assocs.get_mut(&above) {
                    usage.less(&gone, half);
                }
            }
        }
        for id in assocs {
            self.assocs.remove(id);
        }
        for id in qos {
            self.qos.remove(id);
        }
    }
}

#[cfg(test)]
mod tests;
