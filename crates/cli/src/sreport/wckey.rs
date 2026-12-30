//! Workload characterization key (`wckey`) rendering for `sreport` and `sacctmgr` (`T11.1.2`).
//!
//! Formats [`purr_core::acct::wckey::WckeyBook`] usage rollups in Slurm's pipe-delimited
//! (`-P` / `-p`) and aligned table formats across `WCKeyUtilizationByUser`,
//! `UserUtilizationByWCKey`, and `SizesByWckey`.

use purr_core::acct::wckey::{WckeyBook, WckeyUsage};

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
    let by_key = book.report_by_key();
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
                .into_iter()
                .map(|(wckey, usage)| {
                    vec![
                        cluster.to_owned(),
                        wckey,
                        String::new(),
                        unit.show(secs_u64(usage), total_secs),
                    ]
                })
                .collect();
            table(&headers, &rows, header, parsable)
        }
        WckeyReportKind::SizesByWckey => {
            let headers = [("Cluster", 10), ("WCKey", 15), ("Jobs", 8), ("Used", 10)];
            let rows: Vec<Vec<String>> = by_key
                .into_iter()
                .map(|(wckey, usage)| {
                    vec![
                        cluster.to_owned(),
                        wckey,
                        usage.jobs.to_string(),
                        unit.show(secs_u64(usage), total_secs),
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
