//! Parsing mutable partition keys for `scontrol update PartitionName=...` (T17.5.2).

use purr_conf::grammar;
use purr_core::cluster::{Disposition, PartitionOverride, PartitionState};
use purr_core::hostlist;
use purr_core::spec::MemReq;
use purr_core::time::Span;

use super::update::Pair;

fn parse_bool(key: &str, value: &str) -> Result<bool, String> {
    match value.to_ascii_lowercase().as_str() {
        "yes" | "true" | "1" => Ok(true),
        "no" | "false" | "0" => Ok(false),
        _ => Err(format!("Invalid boolean value for {key}: {value}")),
    }
}

fn parse_mem_mb(key: &str, value: &str) -> Result<Option<u64>, String> {
    let upper = value.to_ascii_uppercase();
    if upper == "0" || upper == "UNLIMITED" || upper == "NONE" || upper == "INFINITE" {
        return Ok(None);
    }
    let (digits, factor) = if let Some(v) = upper.strip_suffix('T') {
        (v, 1024_u64 * 1024)
    } else if let Some(v) = upper.strip_suffix('G') {
        (v, 1024_u64)
    } else if let Some(v) = upper.strip_suffix('M') {
        (v, 1_u64)
    } else if let Some(v) = upper.strip_suffix('K') {
        let kb = v
            .parse::<u64>()
            .map_err(|_| format!("Invalid memory value for {key}: {value}"))?;
        return Ok(Some(kb.div_ceil(1024)));
    } else {
        (upper.as_str(), 1_u64)
    };
    let n = digits
        .parse::<u64>()
        .map_err(|_| format!("Invalid memory value for {key}: {value}"))?;
    n.checked_mul(factor)
        .map(Some)
        .ok_or_else(|| format!("Memory value overflow for {key}: {value}"))
}

fn parse_csv_lower(value: &str, allow_all_empty: bool) -> Vec<String> {
    if value.is_empty() || (allow_all_empty && value.eq_ignore_ascii_case("ALL")) {
        return Vec::new();
    }
    value
        .split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

fn parse_oversubscribe(value: &str) -> Result<bool, String> {
    let upper = value.to_ascii_uppercase();
    if upper == "EXCLUSIVE" {
        return Ok(true);
    }
    if upper == "YES" || upper == "NO" {
        return Ok(false);
    }
    if let Some(rest) = upper.strip_prefix("FORCE") {
        if rest.is_empty() {
            return Ok(false);
        }
        if let Some(num) = rest.strip_prefix(':')
            && num.parse::<u32>().is_ok_and(|n| n > 0)
        {
            return Ok(false);
        }
    }
    Err(format!("Invalid OverSubscribe value: {value}"))
}

fn parse_preempt_mode(value: &str) -> Result<(Option<Disposition>, bool), String> {
    let mut mode: Option<Disposition> = None;
    let mut gang = false;
    let mut any = false;
    for raw in value.split(',') {
        let token = raw.trim().to_ascii_uppercase();
        if token.is_empty() {
            continue;
        }
        any = true;
        match token.as_str() {
            "GANG" => gang = true,
            "OFF" | "CANCEL" | "REQUEUE" | "SUSPEND" => {
                let next = match token.as_str() {
                    "OFF" => Disposition::Off,
                    "CANCEL" => Disposition::Cancel,
                    "REQUEUE" => Disposition::Requeue,
                    _ => Disposition::Suspend, // exhaustive-ok: filtered above
                };
                if mode.replace(next).is_some_and(|prev| prev != next) {
                    return Err(format!("Conflicting PreemptMode values: {value}"));
                }
            }
            _ => return Err(format!("Invalid PreemptMode value: {value}")),
        }
    }
    if !any {
        return Err(format!("Invalid PreemptMode value: {value}"));
    }
    Ok((mode, gang))
}

/// Parses all `scontrol update PartitionName=...` key/value pairs into `(name, state_only, patch)`.
pub(super) fn parse_partition_update(
    pairs: &[Pair<'_>],
) -> Result<(String, Option<PartitionState>, PartitionOverride), String> {
    let mut name = None;
    let mut state_only = None;
    let mut has_config = false;
    let mut ov = PartitionOverride::default();
    let bad_dur = |e: grammar::Bad| e.to_string();

    for pair in pairs {
        let val = pair.value;
        match pair.key.as_str() {
            "partitionname" => name = Some(val.to_owned()),
            "state" => {
                let parsed = match val.to_ascii_lowercase().as_str() {
                    "up" => PartitionState::Up,
                    "down" => PartitionState::Down,
                    "drain" => PartitionState::Drain,
                    "inactive" => PartitionState::Inactive,
                    _ => return Err("slurm_update error: Invalid partition state".to_owned()),
                };
                state_only = Some(parsed);
                ov.state = Some(parsed);
            }
            "maxtime" => {
                has_config = true;
                ov.max_time = Some(grammar::duration(val).map_err(bad_dur)?);
            }
            "defaulttime" => {
                has_config = true;
                let parsed = if val.eq_ignore_ascii_case("NONE") || val.is_empty() {
                    None
                } else {
                    Some(grammar::duration(val).map_err(bad_dur)?)
                };
                ov.default_time = Some(parsed);
            }
            "maxnodes" => {
                has_config = true;
                let upper = val.to_ascii_uppercase();
                let parsed = if upper == "UNLIMITED" || upper == "INFINITE" {
                    None
                } else {
                    let n = val
                        .parse::<u32>()
                        .ok()
                        .filter(|n| *n > 0)
                        .ok_or_else(|| format!("Invalid MaxNodes value: {val}"))?;
                    Some(n)
                };
                ov.max_nodes = Some(parsed);
            }
            "minnodes" => {
                has_config = true;
                let n = val
                    .parse::<u32>()
                    .map_err(|_| format!("Invalid MinNodes value: {val}"))?;
                ov.min_nodes = Some(n);
            }
            "default" => {
                has_config = true;
                ov.default = Some(parse_bool("Default", val)?);
            }
            "hidden" => {
                has_config = true;
                ov.hidden = Some(parse_bool("Hidden", val)?);
            }
            "prioritytier" => {
                has_config = true;
                let n = val
                    .parse::<u16>()
                    .map_err(|_| format!("Invalid PriorityTier value: {val}"))?;
                ov.priority_tier = Some(n);
            }
            "priorityjobfactor" => {
                has_config = true;
                let n = val
                    .parse::<u16>()
                    .ok()
                    .filter(|n| *n <= 65_533)
                    .ok_or_else(|| format!("Invalid PriorityJobFactor value: {val}"))?;
                ov.priority_factor = Some(n);
            }
            "defmempercpu" => {
                has_config = true;
                ov.def_mem = Some(parse_mem_mb("DefMemPerCPU", val)?.map(MemReq::PerCpu));
            }
            "defmempernode" => {
                has_config = true;
                ov.def_mem = Some(parse_mem_mb("DefMemPerNode", val)?.map(MemReq::PerNode));
            }
            "maxmempercpu" => {
                has_config = true;
                ov.max_mem = Some(parse_mem_mb("MaxMemPerCPU", val)?.map(MemReq::PerCpu));
            }
            "maxmempernode" => {
                has_config = true;
                ov.max_mem = Some(parse_mem_mb("MaxMemPerNode", val)?.map(MemReq::PerNode));
            }
            "gracetime" => {
                has_config = true;
                let secs = val
                    .parse::<u32>()
                    .map_err(|_| format!("Invalid GraceTime value: {val}"))?;
                ov.grace_time = Some(Span::from_secs(i64::from(secs)));
            }
            "allowaccounts" => {
                has_config = true;
                ov.allow_accounts = Some(parse_csv_lower(val, true));
            }
            "denyaccounts" => {
                has_config = true;
                ov.deny_accounts = Some(parse_csv_lower(val, false));
            }
            "allowqos" => {
                has_config = true;
                ov.allow_qos = Some(parse_csv_lower(val, true));
            }
            "denyqos" => {
                has_config = true;
                ov.deny_qos = Some(parse_csv_lower(val, false));
            }
            "qos" => {
                has_config = true;
                let upper = val.to_ascii_uppercase();
                let parsed = (upper != "N/A" && upper != "NONE" && !val.is_empty())
                    .then(|| val.to_ascii_lowercase());
                ov.qos = Some(parsed);
            }
            "nodes" => {
                has_config = true;
                let nodes = if val.eq_ignore_ascii_case("ALL") {
                    vec!["ALL".to_owned()]
                } else {
                    hostlist::patterns(val, 1 << 16, false)
                        .ok_or_else(|| format!("Invalid node list: {val}"))?
                };
                ov.nodes = Some(nodes);
            }
            "oversubscribe" => {
                has_config = true;
                ov.exclusive = Some(parse_oversubscribe(val)?);
            }
            "preemptmode" => {
                has_config = true;
                let (mode, gang) = parse_preempt_mode(val)?;
                if let Some(m) = mode {
                    ov.preempt = Some(m);
                }
                ov.preempt_gang = Some(gang);
            }
            _ => {
                return Err(format!(
                    "Update of this parameter is not supported: {}\nRequest aborted",
                    pair.word
                ));
            }
        }
    }

    let Some(name) = name else {
        return Err("No partition name specified".to_owned());
    };
    if !has_config && state_only.is_none() {
        return Err("No changes specified".to_owned());
    }
    if has_config {
        Ok((name, None, ov))
    } else {
        Ok((name, state_only, PartitionOverride::default()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(
        words: &[&str],
    ) -> Result<(String, Option<PartitionState>, PartitionOverride), String> {
        let pairs: Vec<Pair<'_>> = words
            .iter()
            .filter_map(|w| {
                let (k, v) = w.split_once('=')?;
                Some(Pair {
                    key: k.to_ascii_lowercase(),
                    value: v,
                    word: w,
                })
            })
            .collect();
        parse_partition_update(&pairs)
    }

    #[test]
    fn parses_all_mutable_partition_fields() {
        let (name, state_only, ov) = parse(&[
            "PartitionName=main",
            "State=DRAIN",
            "MaxTime=00:30:00",
            "DefaultTime=00:10:00",
            "MaxNodes=4",
            "MinNodes=1",
            "Default=YES",
            "Hidden=NO",
            "PriorityTier=2",
            "PriorityJobFactor=500",
            "DefMemPerCPU=2048",
            "MaxMemPerNode=64G",
            "GraceTime=60",
            "AllowAccounts=Physics,Chem",
            "DenyAccounts=guest",
            "AllowQos=high,normal",
            "DenyQos=low",
            "QOS=batch",
            "Nodes=n[1-2]",
            "OverSubscribe=EXCLUSIVE",
            "PreemptMode=REQUEUE,GANG",
        ])
        .ok()
        .unwrap_or_default();
        assert_eq!(name, "main");
        assert_eq!(state_only, None);
        assert_eq!(ov.state, Some(PartitionState::Drain));
        assert_eq!(ov.max_time, Some(Span::from_mins(30)));
        assert_eq!(ov.default_time, Some(Some(Span::from_mins(10))));
        assert_eq!(ov.max_nodes, Some(Some(4)));
        assert_eq!(ov.min_nodes, Some(1));
        assert_eq!(ov.default, Some(true));
        assert_eq!(ov.hidden, Some(false));
        assert_eq!(ov.priority_tier, Some(2));
        assert_eq!(ov.priority_factor, Some(500));
        assert_eq!(ov.def_mem, Some(Some(MemReq::PerCpu(2048))));
        assert_eq!(ov.max_mem, Some(Some(MemReq::PerNode(65_536))));
        assert_eq!(ov.grace_time, Some(Span::from_secs(60)));
        assert_eq!(
            ov.allow_accounts,
            Some(vec!["physics".to_owned(), "chem".to_owned()])
        );
        assert_eq!(ov.deny_accounts, Some(vec!["guest".to_owned()]));
        assert_eq!(
            ov.allow_qos,
            Some(vec!["high".to_owned(), "normal".to_owned()])
        );
        assert_eq!(ov.deny_qos, Some(vec!["low".to_owned()]));
        assert_eq!(ov.qos, Some(Some("batch".to_owned())));
        assert_eq!(ov.nodes, Some(vec!["n1".to_owned(), "n2".to_owned()]));
        assert_eq!(ov.exclusive, Some(true));
        assert_eq!(ov.preempt, Some(Disposition::Requeue));
        assert_eq!(ov.preempt_gang, Some(true));
    }

    #[test]
    fn state_only_uses_legacy_path_and_all_resets_lists() {
        let (name, state_only, ov) = parse(&["PartitionName=main", "State=DOWN"])
            .ok()
            .unwrap_or_default();
        assert_eq!(
            (name.as_str(), state_only),
            ("main", Some(PartitionState::Down))
        );
        assert!(ov.is_empty());

        let (_, _, reset) = parse(&[
            "PartitionName=main",
            "MaxTime=INFINITE",
            "DefaultTime=NONE",
            "MaxNodes=UNLIMITED",
            "AllowAccounts=ALL",
            "AllowQos=ALL",
            "QOS=NONE",
            "Nodes=ALL",
            "OverSubscribe=FORCE:4",
            "DefMemPerNode=UNLIMITED",
        ])
        .ok()
        .unwrap_or_default();
        assert_eq!(reset.max_time, Some(Span::UNLIMITED));
        assert_eq!(reset.default_time, Some(None));
        assert_eq!(reset.max_nodes, Some(None));
        assert_eq!(reset.allow_accounts, Some(Vec::new()));
        assert_eq!(reset.allow_qos, Some(Vec::new()));
        assert_eq!(reset.qos, Some(None));
        assert_eq!(reset.nodes, Some(vec!["ALL".to_owned()]));
        assert_eq!(reset.exclusive, Some(false));
        assert_eq!(reset.def_mem, Some(None));
    }

    #[test]
    fn rejects_invalid_partition_updates() {
        for bad in [
            &["PartitionName=main"][..],
            &["PartitionName=main", "State=BROKEN"][..],
            &["PartitionName=main", "MaxNodes=0"][..],
            &["PartitionName=main", "PriorityJobFactor=65534"][..],
            &["PartitionName=main", "Default=MAYBE"][..],
            &["PartitionName=main", "OverSubscribe=FORCE:0"][..],
            &["PartitionName=main", "PreemptMode=CANCEL,REQUEUE"][..],
            &["PartitionName=main", "PreemptMode=BOGUS"][..],
            &["PartitionName=main", "GraceTime=-5"][..],
            &["PartitionName=main", "UnknownKey=1"][..],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }
}
