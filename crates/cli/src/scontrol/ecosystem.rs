//! Formatting and query helpers for `scontrol show bbstat`/`burstbuffer`,
//! `scontrol show power`, and `sacctmgr show wckey`.

use std::fmt;

use purr_core::acct::wckey::{WckeyBook, WckeyId};
use purr_core::cluster::ClusterConfig;
use purr_core::machine::burst_buffer::BbPhase;
use purr_core::machine::ecosystem::{BurstBufferStatusView, PowerNodeStatus, PowerSaveStatusView};
use purr_core::machine::power_save::PowerState;
use purr_core::view::ClusterView;

use crate::json::{Json, Num};
use crate::sacctmgr::table;
use crate::text;

/// Canonical label for a burst-buffer claim lifecycle phase.
#[must_use]
pub const fn bb_phase_name(phase: BbPhase) -> &'static str {
    match phase {
        BbPhase::Reserved => "Reserved",
        BbPhase::StagingIn => "StagingIn",
        BbPhase::Ready => "Ready",
        BbPhase::StageInFailed => "StageInFailed",
        BbPhase::StagingOut => "StagingOut",
        BbPhase::StageOutFailed => "StageOutFailed",
        BbPhase::Released => "Released",
    }
}

/// Canonical uppercase label for a node power state.
#[must_use]
pub const fn power_state_name(state: PowerState) -> &'static str {
    match state {
        PowerState::Awake => "AWAKE",
        PowerState::Suspending => "SUSPENDING",
        PowerState::Suspended => "SUSPENDED",
        PowerState::Resuming => "RESUMING",
    }
}

/// Render a [`BurstBufferStatusView`] in Slurm-style text (`-o` joins each record onto one line).
#[must_use]
pub fn format_bbstat(view: &BurstBufferStatusView, oneliner: bool) -> String {
    if view.plugin_type.is_none() && view.pools.is_empty() && view.claims.is_empty() {
        return "No burst buffers configured\n".to_owned();
    }
    let sep = if oneliner { " " } else { "\n    " };
    let mut records = Vec::new();
    if let Some(plugin) = &view.plugin_type {
        records.push(format!("BurstBufferType={}", text::safe(plugin)));
    }
    for pool in &view.pools {
        records.push(format!(
            "Name={}{sep}TotalSpace={}G UsedSpace={}G FreeSpace={}G",
            text::safe(&pool.name),
            pool.total_gib,
            pool.used_gib,
            pool.free_gib
        ));
    }
    for claim in &view.claims {
        records.push(format!(
            "JobId={}{sep}Pool={} Capacity={}G State={}",
            claim.job,
            text::safe(&claim.pool),
            claim.gib,
            bb_phase_name(claim.phase)
        ));
    }
    let mut out = records.join("\n");
    out.push('\n');
    out
}

fn write_bbstat_fields(j: &mut Json, view: &BurstBufferStatusView) {
    j.str("plugin_type", view.plugin_type.as_deref().unwrap_or(""));
    j.arr("pools", |j| {
        for pool in &view.pools {
            j.obj("", |j| {
                j.str("name", &pool.name);
                j.raw("total_gib", pool.total_gib);
                j.raw("used_gib", pool.used_gib);
                j.raw("free_gib", pool.free_gib);
            });
        }
    });
    j.arr("claims", |j| {
        for claim in &view.claims {
            j.obj("", |j| {
                j.raw("job_id", claim.job.0);
                j.str("pool", &claim.pool);
                j.raw("gib", claim.gib);
                j.str("phase", bb_phase_name(claim.phase));
            });
        }
    });
}

/// Render a [`BurstBufferStatusView`] as a Slurm `--json` document.
#[must_use]
pub fn bbstat_json(view: &BurstBufferStatusView, cluster: &str, command: &[&str]) -> String {
    Json::document(|j| {
        j.obj("burst_buffers", |j| write_bbstat_fields(j, view));
        j.trailer(command, cluster);
    })
}

/// Render a [`BurstBufferStatusView`] as compact single-line JSON for agent mode.
#[must_use]
pub fn bbstat_compact(view: &BurstBufferStatusView) -> String {
    Json::compact(|j| write_bbstat_fields(j, view))
}

/// Render a [`PowerSaveStatusView`] in Slurm-style text (`-o` joins each record onto one line).
#[must_use]
pub fn format_power(view: &PowerSaveStatusView, oneliner: bool) -> String {
    let sep = if oneliner { " " } else { "\n    " };
    let suspend_time = match view.suspend_time {
        None => "NONE".to_owned(),
        Some(span) if span.is_unlimited() => "INFINITE".to_owned(),
        Some(span) => format!("{}s", span.secs()),
    };
    let mut header = format!(
        "SuspendTime={suspend_time}{sep}ResumeTimeout={}s SuspendRate={} ResumeRate={}",
        view.resume_timeout.secs(),
        view.suspend_rate,
        view.resume_rate
    );
    if let Some(prog) = &view.suspend_program {
        header.push_str(sep);
        header.push_str("SuspendProgram=");
        header.push_str(&text::safe(prog));
    }
    if let Some(prog) = &view.resume_program {
        header.push_str(sep);
        header.push_str("ResumeProgram=");
        header.push_str(&text::safe(prog));
    }
    let mut records = vec![header];
    if view.nodes.is_empty() {
        records.push("No nodes configured".to_owned());
    } else {
        for node in &view.nodes {
            let idle = node
                .idle_secs
                .map_or_else(|| "N/A".to_owned(), |s| s.to_string());
            let mut line = format!(
                "NodeName={}{sep}PowerState={} ActiveRuns={} IdleSecs={idle}",
                text::safe(&node.name),
                power_state_name(node.state),
                node.active_runs
            );
            if let Some(fault) = &node.fault {
                line.push_str(sep);
                line.push_str("Fault=");
                line.push_str(&text::safe(fault));
            }
            records.push(line);
        }
    }
    let mut out = records.join("\n");
    out.push('\n');
    out
}

fn write_power_fields(j: &mut Json, view: &PowerSaveStatusView) {
    let suspend_secs = view
        .suspend_time
        .filter(|s| !s.is_unlimited())
        .map(purr_core::time::Span::secs);
    j.num("suspend_time_s", Num::from(suspend_secs));
    j.raw("resume_timeout_s", view.resume_timeout.secs());
    j.raw("suspend_rate", view.suspend_rate);
    j.raw("resume_rate", view.resume_rate);
    j.str(
        "suspend_program",
        view.suspend_program.as_deref().unwrap_or(""),
    );
    j.str(
        "resume_program",
        view.resume_program.as_deref().unwrap_or(""),
    );
    j.arr("nodes", |j| {
        for node in &view.nodes {
            j.obj("", |j| {
                j.str("name", &node.name);
                j.raw("node_idx", node.node.0);
                j.str("state", power_state_name(node.state));
                j.raw("active_runs", node.active_runs);
                j.num("idle_secs", Num::from(node.idle_secs));
                j.str("fault", node.fault.as_deref().unwrap_or(""));
            });
        }
    });
}

/// Render a [`PowerSaveStatusView`] as a Slurm `--json` document.
#[must_use]
pub fn power_json(view: &PowerSaveStatusView, cluster: &str, command: &[&str]) -> String {
    Json::document(|j| {
        j.obj("power", |j| write_power_fields(j, view));
        j.trailer(command, cluster);
    })
}

/// Render a [`PowerSaveStatusView`] as compact single-line JSON for agent mode.
#[must_use]
pub fn power_compact(view: &PowerSaveStatusView) -> String {
    Json::compact(|j| write_power_fields(j, view))
}

/// Derive a live [`PowerSaveStatusView`] from a controller [`ClusterView`] snapshot.
#[must_use]
pub fn power_view_from_cluster(
    cluster: &ClusterView,
    config: Option<&ClusterConfig>,
) -> PowerSaveStatusView {
    let timeout_secs = config
        .and_then(|c| c.params.node.resume_timeout)
        .unwrap_or(60);
    let nodes = cluster
        .nodes
        .iter()
        .map(|node| PowerNodeStatus {
            node: node.node,
            name: node.config.name.clone(),
            state: PowerState::Awake,
            active_runs: node.jobs,
            idle_secs: None,
            fault: None,
        })
        .collect();
    PowerSaveStatusView {
        suspend_time: None,
        resume_timeout: purr_core::time::Span::from_secs(i64::from(timeout_secs)),
        suspend_rate: 0,
        resume_rate: 0,
        suspend_program: None,
        resume_program: None,
        nodes,
    }
}

/// Parsed options for `sacctmgr show wckey`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WckeyQueryOpts {
    /// Glob patterns restricting usernames.
    pub users: Vec<String>,
    /// Glob patterns restricting WCKey names.
    pub names: Vec<String>,
    /// Glob patterns restricting cluster names.
    pub clusters: Vec<String>,
    /// Optional `Format=col[%width],...` override.
    pub format: Option<String>,
    /// Whether `WithDeleted` was requested.
    pub with_deleted: bool,
    /// Deleted WCKey entries included only when `with_deleted` is true.
    pub deleted_ids: Vec<WckeyId>,
}

/// Default column order for `sacctmgr show wckey`.
const WCKEY_DEFAULT_FORMAT: &str = "wckey,cluster,user";

/// Supported columns for `sacctmgr show wckey`: `(canonical_name, header, default_width)`.
const WCKEY_COLUMNS: &[(&str, &str, i32)] = &[
    ("wckey", "WCKey", 15),
    ("cluster", "Cluster", 10),
    ("user", "User", 12),
    ("isdefault", "IsDef", 5),
    ("deleted", "Deleted", 7),
    ("jobs", "Jobs", 8),
    ("cpusecs", "CPUSecs", 12),
    ("used", "Used", 10),
];

/// Error returned while parsing `sacctmgr show wckey` filters or format columns.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum WckeyFormatError {
    /// A filter clause or wildcard pattern in `show wckey` was invalid.
    BadPair(String),
    /// A requested `Format=` column name or width was invalid or ambiguous.
    UnknownColumn(String),
}

impl fmt::Display for WckeyFormatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadPair(msg) | Self::UnknownColumn(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for WckeyFormatError {}

/// Parse `(key, value, is_set)` triples from `sacctmgr show wckey`.
///
/// # Errors
///
/// Returns [`WckeyFormatError::BadPair`] if `set` clauses, unknown keys, or invalid
/// wildcard patterns are supplied.
pub fn parse_wckey_pairs<'a>(
    pairs: impl IntoIterator<Item = (&'a str, &'a str, bool)>,
) -> Result<WckeyQueryOpts, WckeyFormatError> {
    let mut opts = WckeyQueryOpts::default();
    for (key, value, is_set) in pairs {
        if is_set {
            return Err(WckeyFormatError::BadPair(
                "Unsupported 'set' clause in show wckey".to_owned(),
            ));
        }
        match key {
            "format" => opts.format = Some(value.to_owned()),
            "user" | "users" => opts
                .users
                .extend(crate::glob::list(Some(value)).map_err(WckeyFormatError::BadPair)?),
            "name" | "names" | "wckey" | "wckeys" => {
                opts.names
                    .extend(crate::glob::list(Some(value)).map_err(WckeyFormatError::BadPair)?);
            }
            "cluster" | "clusters" => opts
                .clusters
                .extend(crate::glob::list(Some(value)).map_err(WckeyFormatError::BadPair)?),
            "" if value.eq_ignore_ascii_case("withdeleted") => opts.with_deleted = true,
            "" if value.eq_ignore_ascii_case("and") => {}
            "" => opts
                .names
                .extend(crate::glob::list(Some(value)).map_err(WckeyFormatError::BadPair)?),
            other => {
                return Err(WckeyFormatError::BadPair(format!(
                    "Unknown option: {other}={value}"
                )));
            }
        }
    }
    Ok(opts)
}

fn resolve_wckey_columns(
    format: Option<&str>,
) -> Result<Vec<(&'static str, &'static str, i32)>, WckeyFormatError> {
    let spec = format.unwrap_or(WCKEY_DEFAULT_FORMAT);
    let mut cols = Vec::new();
    for raw in spec.split(',').filter(|s| !s.is_empty()) {
        let (name, width) = match raw.split_once('%') {
            Some((n, w)) => {
                let parsed = w.parse::<i32>().map_err(|_| {
                    WckeyFormatError::UnknownColumn(format!("Invalid width '{w}' for field '{n}'"))
                })?;
                (n, Some(parsed))
            }
            None => (raw, None),
        };
        let needle = match name.to_ascii_lowercase().as_str() {
            "default" => "isdefault".to_owned(),
            other => other.to_owned(),
        };
        let exact = WCKEY_COLUMNS.iter().find(|c| c.0 == needle);
        let chosen = if let Some(col) = exact {
            *col
        } else {
            let mut matches = WCKEY_COLUMNS.iter().filter(|c| c.0.starts_with(&needle));
            let first = matches
                .next()
                .filter(|_| !needle.is_empty())
                .ok_or_else(|| {
                    WckeyFormatError::UnknownColumn(format!("Unknown field '{name}'"))
                })?;
            if matches.next().is_some() {
                return Err(WckeyFormatError::UnknownColumn(format!(
                    "Ambiguous field '{name}'"
                )));
            }
            *first
        };
        cols.push((chosen.0, chosen.1, width.unwrap_or(chosen.2)));
    }
    Ok(cols)
}

fn matches_any(patterns: &[String], value: &str) -> bool {
    patterns.is_empty()
        || patterns
            .iter()
            .any(|p| crate::glob::matches(p, value, true))
}

fn collect_wckey_rows(
    book: &WckeyBook,
    cluster: &str,
    members: &[WckeyId],
    opts: &WckeyQueryOpts,
    cols: &[(&'static str, &'static str, i32)],
) -> Vec<Vec<String>> {
    if !matches_any(&opts.clusters, cluster) {
        return Vec::new();
    }
    let mut items: Vec<(&WckeyId, bool)> = members.iter().map(|id| (id, false)).collect();
    if opts.with_deleted {
        items.extend(opts.deleted_ids.iter().map(|id| (id, true)));
    }
    items.sort_by(|a, b| a.0.cmp(b.0).then(a.1.cmp(&b.1)));
    items.dedup();
    let mut rows = Vec::new();
    for (id, deleted) in items {
        if !matches_any(&opts.users, &id.user) || !matches_any(&opts.names, &id.name) {
            continue;
        }
        let is_default =
            !deleted && book.resolve(&id.user, None).as_deref() == Some(id.name.as_str());
        let usage = book.usage(&id.user, &id.name);
        let row = cols
            .iter()
            .map(|(col, _, _)| match *col {
                "wckey" => id.name.clone(),
                "cluster" => cluster.to_owned(),
                "user" => id.user.clone(),
                "isdefault" => u8::from(is_default).to_string(),
                "deleted" => u8::from(deleted).to_string(),
                "jobs" => usage.jobs.to_string(),
                "cpusecs" | "used" => usage.cpu_secs.to_string(),
                _ => String::new(),
            })
            .collect();
        rows.push(row);
    }
    rows
}

/// Format `sacctmgr show wckey` output using aligned columns or `-p`/`-P` delimiters.
///
/// # Errors
///
/// Returns [`WckeyFormatError::UnknownColumn`] if `opts.format` names an unknown or ambiguous
/// column or invalid width.
pub fn format_sacctmgr_wckeys(
    book: &WckeyBook,
    cluster: &str,
    members: &[WckeyId],
    opts: &WckeyQueryOpts,
    header: bool,
    parsable: Option<bool>,
) -> Result<String, WckeyFormatError> {
    let cols = resolve_wckey_columns(opts.format.as_deref())?;
    let rows = collect_wckey_rows(book, cluster, members, opts, &cols);
    let headers: Vec<(&str, i32)> = cols.iter().map(|(_, h, w)| (*h, *w)).collect();
    Ok(table(&headers, &rows, header, parsable))
}

/// Format `sacctmgr --json show wckey` output as a structured JSON document.
///
/// # Errors
///
/// Returns [`WckeyFormatError::UnknownColumn`] if `opts.format` names an unknown or ambiguous
/// column or invalid width.
pub fn format_sacctmgr_wckeys_json(
    book: &WckeyBook,
    cluster: &str,
    members: &[WckeyId],
    opts: &WckeyQueryOpts,
    command: &[&str],
) -> Result<String, WckeyFormatError> {
    let cols = resolve_wckey_columns(opts.format.as_deref())?;
    let rows = collect_wckey_rows(book, cluster, members, opts, &cols);
    Ok(Json::document(|j| {
        j.arr("wckeys", |j| {
            for row in &rows {
                j.obj("", |j| {
                    for ((col, _, _), cell) in cols.iter().zip(row) {
                        if matches!(*col, "jobs" | "cpusecs" | "used")
                            && let Ok(num) = cell.parse::<u64>()
                        {
                            j.raw(col, num);
                        } else if matches!(*col, "isdefault" | "deleted") {
                            j.raw(col, cell == "1");
                        } else {
                            j.str(col, cell);
                        }
                    }
                });
            }
        });
        j.trailer(command, cluster);
    }))
}

#[cfg(test)]
mod tests {
    use purr_core::ids::{JobId, NodeIdx};
    use purr_core::machine::burst_buffer::BbClaim;
    use purr_core::machine::ecosystem::BurstBufferPoolStatus;
    use purr_core::time::Span;

    use super::*;

    #[test]
    fn formats_bbstat_and_power_views() {
        let empty = BurstBufferStatusView::default();
        assert_eq!(
            format_bbstat(&empty, false),
            "No burst buffers configured\n"
        );

        let bb = BurstBufferStatusView {
            plugin_type: Some("burst_buffer/datawarp".to_owned()),
            pools: vec![BurstBufferPoolStatus {
                name: "nvme".to_owned(),
                total_gib: 200,
                used_gib: 120,
                free_gib: 80,
            }],
            claims: vec![BbClaim {
                job: JobId(42),
                pool: "nvme".to_owned(),
                gib: 120,
                phase: BbPhase::StageOutFailed,
            }],
        };
        let text = format_bbstat(&bb, false);
        assert!(text.contains("BurstBufferType=burst_buffer/datawarp"));
        assert!(text.contains("TotalSpace=200G UsedSpace=120G FreeSpace=80G"));
        assert!(text.contains("JobId=42") && text.contains("State=StageOutFailed"));
        assert!(
            bbstat_json(&bb, "eco", &["scontrol", "show", "bbstat"]).contains("StageOutFailed")
        );

        let power = PowerSaveStatusView {
            suspend_time: Some(Span::from_secs(300)),
            resume_timeout: Span::from_secs(60),
            suspend_rate: 10,
            resume_rate: 20,
            suspend_program: Some("/usr/sbin/suspend".to_owned()),
            resume_program: Some("/usr/sbin/resume".to_owned()),
            nodes: vec![PowerNodeStatus {
                node: NodeIdx(1),
                name: "n1".to_owned(),
                state: PowerState::Suspended,
                active_runs: 0,
                idle_secs: Some(450),
                fault: Some("ResumeTimeout exceeded".to_owned()),
            }],
        };
        let ptext = format_power(&power, true);
        assert!(ptext.contains("SuspendTime=300s"));
        assert!(ptext.contains("NodeName=n1 PowerState=SUSPENDED ActiveRuns=0 IdleSecs=450"));
        assert!(ptext.contains("Fault=ResumeTimeout exceeded"));
        assert!(power_json(&power, "eco", &["scontrol", "show", "power"]).contains("SUSPENDED"));
    }

    #[test]
    fn formats_sacctmgr_wckeys_with_deleted_and_custom_format()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut book = WckeyBook::default();
        let alice = book.add("alice", "ml-run", true)?;
        let bob = book.add("bob", "ml-run", false)?;
        book.charge("alice", "ml-run", 3600)?;

        let mut opts = parse_wckey_pairs([
            ("", "WithDeleted", false),
            ("format", "wckey,user,isdefault,deleted,jobs,used", false),
        ])?;
        opts.deleted_ids.push(WckeyId {
            user: "carol".to_owned(),
            name: "old-proj".to_owned(),
        });

        let out = format_sacctmgr_wckeys(&book, "eco", &[alice, bob], &opts, true, Some(false))?;
        assert_eq!(
            out,
            "WCKey|User|IsDef|Deleted|Jobs|Used\n\
             ml-run|alice|1|0|1|3600\n\
             ml-run|bob|0|0|0|0\n\
             old-proj|carol|0|1|0|0\n"
        );
        Ok(())
    }
}
