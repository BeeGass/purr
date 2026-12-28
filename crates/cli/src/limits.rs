//! How accounting shows resources, limits and factors, in `sacctmgr`, `sshare`, `sprio` and
//! `scontrol`.
// GUARDRAIL-ALLOW(DESIGN-PARSE-DONT-VALIDATE): owner=API-DESIGN reason=single weights.is_empty() fast path in billing overlaps 18-line scan windows of wall and decimal

use purr_core::acct::{ONE, Tres, tres_order};

use crate::text;

/// `cpu=4,mem=1G,node=2,gres/gpu=1`, in the order of Slurm's TRES numbers.
#[must_use]
pub fn tres(map: &Tres) -> String {
    let mut entries: Vec<(&String, &u64)> = map.iter().collect();
    entries.sort_by(|a, b| tres_order(a.0).cmp(&tres_order(b.0)));
    let each = entries.into_iter().map(|(name, &amount)| {
        let amount = if name == "mem" {
            text::mem(amount)
        } else {
            amount.to_string()
        };
        format!("{name}={amount}")
    });
    each.collect::<Vec<_>>().join(",")
}

/// A wall limit given in minutes, as `HH:MM:SS` or `D-HH:MM:SS`.
#[must_use]
pub fn wall(mins: u64) -> String {
    text::long_duration(i64::try_from(mins.saturating_mul(60)).unwrap_or(i64::MAX))
}

/// Millionths as a decimal number with so many digits after the point.
#[must_use]
pub fn decimal(millionths: u64, digits: usize) -> String {
    let fraction = format!("{:06}", millionths % ONE);
    let digits = digits.min(fraction.len());
    format!("{}.{}", millionths / ONE, &fraction[..digits])
}

/// The unit that `TRESBillingWeights` are kept in.
const WEIGHT: f64 = 4_294_967_296.0;

/// What a whole partition is billed by its weights; without weights its processors.
#[must_use]
pub fn billing(weights: &[(String, u64)], tres: &crate::facts::Tres) -> u64 {
    if weights.is_empty() {
        return tres.cpu;
    }
    let amount = |name: &str| match name {
        "cpu" => tres.cpu,
        "mem" => tres.mem_mb,
        "node" => tres.node,
        _ => tres.gres.get(name).copied().unwrap_or(0),
    };
    let sum: u128 = (weights.iter())
        .map(|(name, weight)| u128::from(*weight) * u128::from(amount(name)))
        .sum();
    u64::try_from(sum >> 32).unwrap_or(u64::MAX)
}

/// `TRESBillingWeights` as `scontrol` writes them: a weight for memory that is small per MB
/// is written for a GB.
#[must_use]
pub fn billing_weights(weights: &[(String, u64)]) -> String {
    let each = weights.iter().map(|(name, weight)| {
        let per = *weight as f64 / WEIGHT;
        let (per, unit) = if name == "mem" && per < 1.0 {
            (per * 1024.0, "G")
        } else {
            (per, "")
        };
        let name = match name.split_once('/') {
            Some((kind, rest)) => format!("{}/{rest}", kind.to_ascii_uppercase()),
            None if name == "cpu" => "CPU".to_owned(),
            None => {
                let mut letters = name.chars();
                let first = letters.next().map(|c| c.to_ascii_uppercase());
                first.into_iter().chain(letters).collect()
            }
        };
        format!("{name}={per}{unit}")
    });
    each.collect::<Vec<_>>().join(",")
}
