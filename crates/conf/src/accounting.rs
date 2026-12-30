//! The settings about accounts, priority and fair share.

use purr_core::acct::{PriorityFlags, ResetPeriod};

use crate::ConfError;
use crate::load::{Builder, Field, list};

pub(crate) mod ecosystem;

impl Builder {
    /// `AccountingStorageEnforce`: `limits`, `qos` and `safe` imply `associations`, and
    /// `safe` implies `limits`.
    pub(crate) fn enforce(&mut self, f: Field<'_>) -> Result<(), ConfError> {
        let enforce = &mut self.cluster.params.accounting.enforce;
        let mut ignored = Vec::new();
        for item in list(f.text) {
            match item.to_ascii_lowercase().as_str() {
                "associations" => enforce.associations = true,
                "limits" => enforce.limits = true,
                "qos" => enforce.qos = true,
                "safe" => (enforce.safe, enforce.limits) = (true, true),
                "all" => {
                    (enforce.limits, enforce.qos, enforce.safe) = (true, true, true);
                }
                "none" | "0" => {}
                "wckeys" => ignored.push((item, "there are no wckeys, so none is required")),
                "nojobs" | "nosteps" => {
                    ignored.push((item, "records of all jobs and steps are kept"));
                }
                _ => return Err(f.wrong()),
            }
        }
        enforce.associations |= enforce.limits || enforce.qos || enforce.safe;
        for (item, why) in ignored {
            self.notice(f.place, &item, false, why);
        }
        Ok(())
    }

    /// `PriorityFlags`.
    pub(crate) fn priority_flags(&mut self, f: Field<'_>) -> Result<(), ConfError> {
        let mut ignored = Vec::new();
        let flags: &mut PriorityFlags = &mut self.cluster.params.accounting.flags;
        for item in list(f.text) {
            match item.to_ascii_uppercase().as_str() {
                "ACCRUE_ALWAYS" => flags.accrue_always = true,
                "NO_FAIR_TREE" => flags.classic_fair_share = true,
                "FAIR_TREE" => {}
                "MAX_TRES" => flags.max_tres = true,
                "SMALL_RELATIVE_TO_TIME" => flags.small_relative_to_time = true,
                "NO_NORMAL_ASSOC" => flags.raw_assoc = true,
                "NO_NORMAL_PART" => flags.raw_partition = true,
                "NO_NORMAL_QOS" => flags.raw_qos = true,
                "NO_NORMAL_TRES" => flags.raw_tres = true,
                "NO_NORMAL_ALL" => {
                    (flags.raw_assoc, flags.raw_partition) = (true, true);
                    (flags.raw_qos, flags.raw_tres) = (true, true);
                }
                "CALCULATE_RUNNING" => {
                    ignored.push((
                        item,
                        false,
                        "only waiting jobs have their priority computed",
                    ));
                }
                "DEPTH_OBLIVIOUS" | "INCR_ONLY" | "MAX_TRES_GRES" => {
                    ignored.push((item, true, "not supported"));
                }
                _ => return Err(f.wrong()),
            }
        }
        for (item, severe, why) in ignored {
            self.notice(f.place, &item, severe, why);
        }
        Ok(())
    }

    /// `PriorityWeightTRES=CPU=1000,Mem=2000,GRES/gpu=3000`.
    pub(crate) fn tres_weights(&mut self, f: Field<'_>) -> Result<(), ConfError> {
        let mut weights = Vec::new();
        for item in list(f.text) {
            let (name, weight) = item.split_once('=').ok_or_else(|| f.wrong())?;
            let weight = weight.parse().map_err(|_| f.wrong())?;
            let name = resource(name).ok_or_else(|| f.wrong())?;
            if name.starts_with("license/") {
                self.notice(f.place, &item, true, "licenses change no priority");
                continue;
            }
            weights.push((name, weight));
        }
        self.cluster.params.accounting.tres_weights = weights;
        Ok(())
    }
}

/// `PriorityUsageResetPeriod`.
pub(crate) fn reset_period(f: Field<'_>) -> Result<ResetPeriod, ConfError> {
    Ok(match f.text.to_ascii_uppercase().as_str() {
        "NONE" => ResetPeriod::None,
        "NOW" => ResetPeriod::Now,
        "DAILY" => ResetPeriod::Daily,
        "WEEKLY" => ResetPeriod::Weekly,
        "MONTHLY" => ResetPeriod::Monthly,
        "QUARTERLY" => ResetPeriod::Quarterly,
        "YEARLY" => ResetPeriod::Yearly,
        _ => return Err(f.wrong()),
    })
}

/// `TRESBillingWeights=CPU=1.0,Mem=0.25G,GRES/gpu=2.0`: what a unit of each resource is
/// billed, in units of 2^-32. A suffix says what a weight is for: memory is billed by the
/// MB, so `Mem=0.25G` bills a quarter for each GB.
pub(crate) fn billing_weights(f: Field<'_>) -> Result<Vec<(String, u64)>, ConfError> {
    let weight = |item: &str| {
        let (name, value) = item.split_once('=')?;
        let name = resource(name)?;
        let (number, exponent) = match value.chars().last()?.to_ascii_uppercase() {
            'K' => (&value[..value.len() - 1], Some(1)),
            'M' => (&value[..value.len() - 1], Some(2)),
            'G' => (&value[..value.len() - 1], Some(3)),
            'T' => (&value[..value.len() - 1], Some(4)),
            'P' => (&value[..value.len() - 1], Some(5)),
            _ => (value, None),
        };
        // In what the resource is counted in: MB for memory, else one.
        let counted = if name == "mem" { 2 } else { 0 };
        let shift = 10 * (counted - exponent.unwrap_or(counted));
        let fixed = fixed_point(number)?;
        let fixed = if shift < 0 {
            fixed >> -shift
        } else {
            fixed.checked_shl(u32::try_from(shift).ok()?)?
        };
        Some((name, u64::try_from(fixed).ok()?))
    };
    list(f.text)
        .iter()
        .map(|item| weight(item).ok_or_else(|| f.wrong()))
        .collect()
}

/// A decimal number such as `0.25` in units of 2^-32, rounded down.
fn fixed_point(number: &str) -> Option<u128> {
    let (whole, part) = number.split_once('.').unwrap_or((number, ""));
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    if whole.len() + part.len() == 0 || !digits(whole) || !digits(part) || part.len() > 12 {
        return None;
    }
    let value: u128 = format!("{whole}{part}").parse().ok()?;
    let scale = 10_u128.pow(u32::try_from(part.len()).ok()?);
    value.checked_mul(1 << 32).map(|v| v / scale)
}

/// The name of a resource as limits and records use it: `cpu`, `mem`, `node`, `billing`,
/// `gres/kind[:model]` or `license/name`.
fn resource(name: &str) -> Option<String> {
    let name = name.trim();
    let lower = name.to_ascii_lowercase();
    match lower.as_str() {
        "cpu" | "mem" | "node" | "billing" | "energy" => Some(lower),
        _ => {
            let (kind, rest) = name.split_once('/')?;
            let kind = kind.to_ascii_lowercase();
            let known = matches!(kind.as_str(), "gres" | "license" | "bb" | "fs" | "ic");
            let rest = match rest.split_once(':') {
                Some((of, model)) => format!("{}:{model}", of.to_ascii_lowercase()),
                None => rest.to_ascii_lowercase(),
            };
            (known && !rest.is_empty()).then(|| format!("{kind}/{rest}"))
        }
    }
}

#[cfg(test)]
mod tests;
