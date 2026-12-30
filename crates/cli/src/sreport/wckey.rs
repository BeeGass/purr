//! Workload characterization key (`wckey`) rendering for `sreport` and `sacctmgr` (`T11.1.2`).
//!
//! Formats [`purr_core::acct::wckey::WckeyBook`] usage rollups in Slurm's pipe-delimited
//! (`-P` / `-p`) and aligned table formats across `WCKeyUtilizationByUser`,
//! `UserUtilizationByWCKey`, and `SizesByWckey`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use purr_core::acct::wckey::{WckeyBook, WckeyUsage};
use purr_core::ids::JobId;
use purr_core::job::Job;
use purr_core::view::EcosystemView;

use super::Unit;
use crate::sacctmgr::table;

/// Supported `sreport` workload characterization report shapes.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WckeyReportKind {
    /// `sreport cluster WCKeyUtilizationByUser`
    ByWckey,
    /// `sreport cluster UserUtilizationByWCKey`
    ByUser,
    /// `sreport job SizesByWckey`
    SizesByWckey,
}

impl WckeyReportKind {
    /// Match a `(report_type, report_name)` pair (prefix-abbreviated, case-insensitive).
    #[must_use]
    pub fn parse(kind: &str, name: &str) -> Option<Self> {
        let kind = kind.to_ascii_lowercase();
        let name = name.to_ascii_lowercase();
        let fits = |full: &str, word: &str| !word.is_empty() && full.starts_with(word);
        if fits("cluster", &kind) && fits("wckeyutilizationbyuser", &name) {
            Some(Self::ByWckey)
        } else if fits("cluster", &kind) && fits("userutilizationbywckey", &name) {
            Some(Self::ByUser)
        } else if fits("job", &kind)
            && (fits("sizesbywckey", &name) || fits("sizesbyaccountandwckey", &name))
        {
            Some(Self::SizesByWckey)
        } else {
            None
        }
    }
}

fn secs_u64(u: WckeyUsage) -> u64 {
    u64::try_from(u.cpu_secs).unwrap_or(u64::MAX)
}

/// Render a `wckey` utilization or job-size table for `cluster`.
#[must_use]
pub fn render_wckey_report(
    book: &WckeyBook,
    cluster: &str,
    kind: WckeyReportKind,
    unit: Unit,
    header: bool,
    parsable: Option<bool>,
) -> String {
    render_by_key(&book.report_by_key(), cluster, kind, unit, header, parsable)
}

/// Merge durable [`EcosystemView`] WCKey rollups with job history records whose ids are not
/// already present in `eco.accrued_wckey_jobs`.
#[must_use]
pub fn merge_job_wckeys(eco: &EcosystemView, history: &[Arc<Job>]) -> BTreeMap<String, WckeyUsage> {
    let mut by_key: BTreeMap<String, WckeyUsage> = BTreeMap::new();
    for row in &eco.wckeys {
        let entry = by_key.entry(row.name.to_ascii_lowercase()).or_default();
        entry.jobs = entry.jobs.saturating_add(row.jobs);
        entry.cpu_secs = entry.cpu_secs.saturating_add(row.cpu_secs);
    }
    let accrued: BTreeSet<JobId> = eco.accrued_wckey_jobs.iter().copied().collect();
    for job in history {
        if accrued.contains(&job.id) {
            continue;
        }
        let Some(raw) = &job.spec.wckey else {
            continue;
        };
        let key = raw.trim().to_ascii_lowercase();
        if key.is_empty() {
            continue;
        }
        let cpu_secs = job.alloc.as_ref().map_or(0_u128, |alloc| {
            let cpus: u128 = alloc.nodes.iter().map(|n| u128::from(n.cpus)).sum();
            if cpus == 0 {
                return 0;
            }
            let elapsed_ms = job.elapsed(job.end.unwrap_or(job.submit)).0.max(0) as u128;
            let cpu_ms = elapsed_ms.saturating_mul(cpus);
            if cpu_ms == 0 {
                1
            } else {
                cpu_ms.div_ceil(1000)
            }
        });
        let entry = by_key.entry(key).or_default();
        entry.jobs = entry.jobs.saturating_add(1);
        entry.cpu_secs = entry.cpu_secs.saturating_add(cpu_secs);
    }
    by_key
}

/// Render a live `wckey` report combining durable [`EcosystemView`] rows with non-accrued job
/// history records.
#[must_use]
pub fn render_live_wckey_report(
    eco: &EcosystemView,
    history: &[Arc<Job>],
    cluster: &str,
    kind: WckeyReportKind,
    unit: Unit,
    header: bool,
    parsable: Option<bool>,
) -> String {
    let by_key = merge_job_wckeys(eco, history);
    render_by_key(&by_key, cluster, kind, unit, header, parsable)
}

fn render_by_key(
    by_key: &BTreeMap<String, WckeyUsage>,
    cluster: &str,
    kind: WckeyReportKind,
    unit: Unit,
    header: bool,
    parsable: Option<bool>,
) -> String {
    let total_secs: u64 = by_key
        .values()
        .fold(0_u64, |acc, u| acc.saturating_add(secs_u64(*u)));
    match kind {
        WckeyReportKind::ByWckey | WckeyReportKind::ByUser => {
            let headers = [
                ("Cluster", 10),
                ("WCKey", 15),
                ("Proper Name", 15),
                ("Used", 10),
            ];
            let rows: Vec<Vec<String>> = by_key
                .iter()
                .map(|(wckey, usage)| {
                    vec![
                        cluster.to_owned(),
                        wckey.clone(),
                        String::new(),
                        unit.show(secs_u64(*usage), total_secs),
                    ]
                })
                .collect();
            table(&headers, &rows, header, parsable)
        }
        WckeyReportKind::SizesByWckey => {
            let headers = [("Cluster", 10), ("WCKey", 15), ("Jobs", 8), ("Used", 10)];
            let rows: Vec<Vec<String>> = by_key
                .iter()
                .map(|(wckey, usage)| {
                    vec![
                        cluster.to_owned(),
                        wckey.clone(),
                        usage.jobs.to_string(),
                        unit.show(secs_u64(*usage), total_secs),
                    ]
                })
                .collect();
            table(&headers, &rows, header, parsable)
        }
    }
}

/// Render `sacctmgr show wckey -P` rows (`WCKey|Cluster|User`) for registered users.
#[must_use]
pub fn render_sacctmgr_wckeys(
    book: &WckeyBook,
    cluster: &str,
    users: &[&str],
    keys: &[&str],
    header: bool,
    parsable: Option<bool>,
) -> String {
    let headers = [("WCKey", 15), ("Cluster", 10), ("User", 12)];
    let mut rows = Vec::new();
    for &user in users {
        for &key in keys {
            if let Some(resolved) = book.resolve(user, Some(key)) {
                rows.push(vec![
                    resolved,
                    cluster.to_owned(),
                    user.to_ascii_lowercase(),
                ]);
            }
        }
    }
    rows.sort();
    rows.dedup();
    table(&headers, &rows, header, parsable)
}

#[cfg(test)]
mod tests {
    use purr_core::acct::wckey::WckeyError;

    use super::*;

    #[test]
    fn renders_sreport_wckey_utilization_and_sacctmgr_listing() -> Result<(), WckeyError> {
        let mut book = WckeyBook::default();
        book.add("alice", "llm-pretrain", true)?;
        book.add("bob", "llm-pretrain", false)?;
        book.add("alice", "eval-sweep", false)?;
        book.charge("alice", "llm-pretrain", 3_600)?;
        book.charge("bob", "llm-pretrain", 7_200)?;
        book.charge("alice", "eval-sweep", 1_800)?;

        assert_eq!(
            WckeyReportKind::parse("cluster", "WCKeyUtil"),
            Some(WckeyReportKind::ByWckey)
        );
        assert_eq!(
            WckeyReportKind::parse("job", "SizesByW"),
            Some(WckeyReportKind::SizesByWckey)
        );

        let util = render_wckey_report(
            &book,
            "lab",
            WckeyReportKind::ByWckey,
            Unit::Minutes,
            false,
            Some(false),
        );
        assert_eq!(util, "lab|eval-sweep||30\nlab|llm-pretrain||180\n");

        let sizes = render_wckey_report(
            &book,
            "lab",
            WckeyReportKind::SizesByWckey,
            Unit::Hours,
            false,
            Some(false),
        );
        assert_eq!(sizes, "lab|eval-sweep|1|1\nlab|llm-pretrain|2|3\n");

        let listed = render_sacctmgr_wckeys(
            &book,
            "lab",
            &["alice", "bob"],
            &["llm-pretrain", "eval-sweep"],
            true,
            Some(false),
        );
        assert_eq!(
            listed,
            "WCKey|Cluster|User\n\
             eval-sweep|lab|alice\n\
             llm-pretrain|lab|alice\n\
             llm-pretrain|lab|bob\n"
        );
        Ok(())
    }
}
