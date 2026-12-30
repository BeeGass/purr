//! Zero-`Job`-allocation `squeue` renderer backed by [`QueueView`].
//!
//! When an invocation asks only for text columns, sort keys, and filters that
//! [`QueueRow`] and [`StringPool`] represent directly, rows are filtered,
//! folded, sorted, and formatted without materializing `Job` or `JobSpec`.

use std::borrow::Cow;
use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Arc;

use purr_core::cluster::ClusterConfig;
use purr_core::ids::{JobId, PartIdx};
use purr_core::job::JobState;
use purr_core::license;
use purr_core::queue_view::{
    EMPTY_STR, QueueNodeAlloc, QueueRow, QueueView, StringInterner, StringPool,
};
use purr_core::spec::{JobKind, Per};
use purr_core::time::{Span, Time};
use purr_core::view::JobsView;

use super::options::{Options, SortBy};
use super::print::{header_line, shuts_out};
use crate::facts::{self, People};
use crate::text::{self, TimeStyle};
use crate::{glob, nodes};

const MAX_FAST_ROWS: usize = purr_core::queue_view::MAX_PREALLOC_ROWS;

/// True if every requested column, sort key, and output mode can be answered
/// directly from [`QueueView`] with byte-identical formatting to `Query::Jobs`.
pub(super) fn can_use_queue_fast_path(options: &Options) -> bool {
    if options.json || options.agent || options.steps {
        return false;
    }
    options.layout.keys().all(|col| supports_column(col.name))
        && options
            .sort
            .iter()
            .all(|(letter, name, _)| supports_sort(*letter, name))
}

fn supports_column(name: &str) -> bool {
    matches!(
        name,
        "Account"
            | "JobID"
            | "JobArrayId"
            | "ArrayJobId"
            | "ArrayTaskId"
            | "tres-per-node"
            | "Gres"
            | "BatchHost"
            | "MinCPUs"
            | "NumCPUs"
            | "Contiguous"
            | "NumNodes"
            | "EndTime"
            | "Feature"
            | "GroupName"
            | "GroupId"
            | "OverSubscribe"
            | "Shared"
            | "Name"
            | "Comment"
            | "TimeLimit"
            | "TimeLeft"
            | "TimeUsed"
            | "ReqNodes"
            | "ExcNodes"
            | "NodeList"
            | "Priority"
            | "PriorityLong"
            | "Partition"
            | "QOS"
            | "Reason"
            | "ReasonList"
            | "Reservation"
            | "Licenses"
            | "SLUID"
            | "WCKey"
            | "Container"
            | "ContainerId"
            | "StartTime"
            | "StateCompact"
            | "State"
            | "UserName"
            | "UserId"
            | "SubmitTime"
            | "Nice"
            | "WorkDir"
            | "MinTime"
            | "DelayBoot"
            | "NumTasks"
            | "BatchFlag"
            | "EligibleTime"
            | "Deadline"
            | "CoreSpec"
            | "tres-per-socket"
            | "tres-bind"
            | "tres-freq"
            | "LastSchedEval"
            | "PendingTime"
            | "RestartCnt"
            | "exit_code"
            | "cpus-per-task"
            | "CPUsPerTask"
            | "Cluster"
    )
}

fn supports_sort(letter: char, name: &str) -> bool {
    match letter {
        'i' | 'C' | 'c' | 'D' | 'l' | 'L' | 'M' | 'p' | 'Q' | 'S' | 'e' | 'V' | 'U' | 'G' | 'd'
        | 'H' | 'I' | 'J' | 'z' | 'P' | 't' | 'T' | 'j' => true,
        'm' => false,
        _ => supports_column(name),
    }
}

/// Caches resolved login names for a single [`QueueView`] without touching `facts.rs`.
struct UserCache<'a> {
    users: &'a [(u32, String)],
    people: &'a People,
    cache: RefCell<HashMap<u32, Arc<str>>>,
}

impl<'a> UserCache<'a> {
    fn new(view: &'a QueueView, people: &'a People) -> Self {
        Self {
            users: &view.users,
            people,
            cache: RefCell::new(HashMap::new()),
        }
    }

    fn resolve(&self, uid: u32) -> Arc<str> {
        if let Some(name) = self.cache.borrow().get(&uid) {
            return Arc::clone(name);
        }
        let name = self
            .users
            .iter()
            .find(|(known, _)| *known == uid)
            .map_or_else(|| self.people.user(uid), |(_, n)| Arc::from(n.as_str()));
        self.cache.borrow_mut().insert(uid, Arc::clone(&name));
        name
    }

    fn with_name(&self, uid: u32, f: impl FnOnce(&str)) {
        if !self.users.is_empty()
            && let Some((_, name)) = self.users.iter().find(|(known, _)| *known == uid)
        {
            f(name);
            return;
        }
        let mut cache = self.cache.borrow_mut();
        let entry = cache.entry(uid).or_insert_with(|| self.people.user(uid));
        f(entry);
    }
}

#[derive(Clone, Copy)]
struct QueueLook<'a> {
    view: &'a QueueView,
    style: &'a TimeStyle,
    users: &'a UserCache<'a>,
    people: &'a People,
    set_limit: usize,
}

impl QueueLook<'_> {
    fn stamp(&self, t: Option<Time>) -> Cow<'static, str> {
        t.map_or("N/A".into(), |t| self.style.show(t, self.view.now).into())
    }
}

struct FoldedRow<'a> {
    row: &'a QueueRow,
    folded: Option<(Vec<u32>, Vec<&'a str>)>,
}

fn fold_rows<'a>(
    view: &'a QueueView,
    rows: impl IntoIterator<Item = &'a QueueRow>,
    fold: bool,
) -> Vec<FoldedRow<'a>> {
    let mut out: Vec<FoldedRow<'a>> = Vec::new();
    let mut groups: HashMap<(JobId, &'a str, &'a [PartIdx]), usize> = HashMap::new();
    for row in rows {
        let waits = row.state == JobState::Pending && row.attempt == 0 && !row.is_completing();
        if !(fold && waits && row.has_array()) {
            out.push(FoldedRow { row, folded: None });
            continue;
        }
        let key = (row.array_base, view.pool.get(row.name), view.row_parts(row));
        let at = *groups.entry(key).or_insert_with(|| {
            out.push(FoldedRow {
                row,
                folded: Some((Vec::new(), Vec::new())),
            });
            out.len() - 1
        });
        if let Some((tasks, reasons)) = &mut out[at].folded {
            tasks.push(row.array_task);
            let why = row.reason_text(&view.pool);
            if !reasons.contains(&why) {
                reasons.push(why);
            }
        }
    }
    out
}

fn partitions_cow<'a>(view: &'a QueueView, row: &'a QueueRow) -> Cow<'a, str> {
    let names = &view.names.partitions;
    match view.row_parts(row) {
        [] => Cow::Borrowed(""),
        [one] => Cow::Borrowed(names.get(one.idx()).map_or("", String::as_str)),
        many => {
            let mut out = String::new();
            for p in many {
                if let Some(name) = names.get(p.idx()) {
                    if !out.is_empty() {
                        out.push(',');
                    }
                    out.push_str(name);
                }
            }
            Cow::Owned(out)
        }
    }
}

fn qos_str<'a>(pool: &'a StringPool, row: &QueueRow) -> &'a str {
    pool.get_opt(row.qos).unwrap_or(facts::QOS)
}

fn batch_host<'a>(view: &'a QueueView, row: &QueueRow) -> Option<&'a str> {
    let first = view.row_allocs(row).first()?;
    view.names.nodes.get(first.node.idx()).map(String::as_str)
}

fn node_list_string(view: &QueueView, row: &QueueRow) -> String {
    let mut out = String::new();
    write_node_list(view, row, &mut out);
    out
}

fn write_node_list(view: &QueueView, row: &QueueRow, out: &mut String) {
    let allocs = view.row_allocs(row);
    if allocs.is_empty() {
        return;
    }
    let names = &view.names.nodes;
    if allocs.len() == 1 {
        if let Some(name) = names.get(allocs[0].node.idx()) {
            out.push_str(name);
        }
        return;
    }
    let list: Vec<&str> = allocs
        .iter()
        .filter_map(|n| names.get(n.node.idx()).map(String::as_str))
        .collect();
    out.push_str(&text::node_list(&list));
}

fn id_text(entry: &FoldedRow<'_>, set_limit: usize) -> String {
    let row = entry.row;
    match &entry.folded {
        Some((tasks, _)) if row.has_array() => {
            let set = text::task_set(tasks, row.throttle(), set_limit);
            format!("{}_[{set}]", row.array_base.0)
        }
        _ if row.has_array() => format!("{}_{}", row.array_base.0, row.array_task),
        _ => row.id.0.to_string(),
    }
}

fn or_null(value: Option<&str>) -> Cow<'_, str> {
    value.filter(|v| !v.is_empty()).unwrap_or("(null)").into()
}

fn or_na(value: Option<&str>) -> Cow<'_, str> {
    value.filter(|v| !v.is_empty()).unwrap_or("N/A").into()
}

fn reasons(pool: &StringPool, entry: &FoldedRow<'_>) -> String {
    match &entry.folded {
        Some((_, all)) => all.join(","),
        None => entry.row.reason_text(pool).to_owned(),
    }
}

fn row_value<'a>(name: &str, entry: &FoldedRow<'a>, look: &QueueLook<'a>) -> (Cow<'a, str>, bool) {
    let view = look.view;
    let pool = &view.pool;
    let row = entry.row;
    let now = view.now;
    let base = if row.has_array() {
        row.array_base
    } else {
        row.id
    };
    let text: Cow<'a, str> = match name {
        "Account" => or_null(pool.get_opt(row.account)),
        "JobID" => if entry.folded.is_some() { base } else { row.id }
            .to_string()
            .into(),
        "JobArrayId" => id_text(entry, look.set_limit).into(),
        "ArrayJobId" => base.to_string().into(),
        "ArrayTaskId" => match &entry.folded {
            Some((tasks, _)) if row.has_array() => {
                text::task_set(tasks, row.throttle(), look.set_limit).into()
            }
            _ if row.has_array() => row.array_task.to_string().into(),
            _ => "N/A".into(),
        },
        "tres-per-node" | "Gres" => or_na(pool.get_opt(row.gres)),
        "BatchHost" if row.kind().is_interactive() => pool.get(row.submit_host).into(),
        "BatchHost" => batch_host(view, row).unwrap_or("n/a").into(),
        "MinCPUs" => row.asked_node_cpus.to_string().into(),
        "NumCPUs" => view.row_cpus(row).to_string().into(),
        "Contiguous" => u8::from(row.is_contiguous()).to_string().into(),
        "NumNodes" => view.row_nodes(row).to_string().into(),
        "EndTime" => match row.effective_end(now) {
            None if row.state == JobState::Running && row.limit.is_unlimited() => "NONE".into(),
            end => look.stamp(end),
        },
        "Feature" => or_null(pool.get_opt(row.features)),
        "GroupName" => look.people.group(row.gid).to_string().into(),
        "GroupId" => row.gid.to_string().into(),
        "OverSubscribe" | "Shared" => if row.is_exclusive() { "NO" } else { "OK" }.into(),
        "Name" => pool.get(row.name).into(),
        "Comment" => or_null(pool.get_opt(row.comment)),
        "TimeLimit" => {
            return (
                text::short_limit(row.limit).into(),
                !row.limit.is_unlimited(),
            );
        }
        "TimeLeft" if row.limit.is_unlimited() => "UNLIMITED".into(),
        "TimeLeft" => {
            let left = row.limit.secs() - row.elapsed(now).secs();
            if left < 0 {
                "INVALID".into()
            } else {
                return (text::short_duration(left).into(), true);
            }
        }
        "TimeUsed" => return (text::short_duration(row.elapsed(now).secs()).into(), true),
        "ReqNodes" => return (pool.get(row.req_nodelist).into(), true),
        "ExcNodes" => return (pool.get(row.exclude).into(), true),
        "NodeList" => return (node_list_string(view, row).into(), true),
        "Priority" => {
            let share = f64::from(row.shown_priority()) / f64::from(u32::MAX);
            format!("{share:.14}").into()
        }
        "PriorityLong" => row.shown_priority().to_string().into(),
        "Partition" => partitions_cow(view, row),
        "QOS" => qos_str(pool, row).into(),
        "Reason" => reasons(pool, entry).into(),
        "ReasonList" => {
            let waits = matches!(
                row.state,
                JobState::Pending
                    | JobState::Timeout
                    | JobState::OutOfMemory
                    | JobState::Deadline
                    | JobState::Failed
            );
            if waits && !row.is_completing() {
                format!("({})", reasons(pool, entry)).into()
            } else {
                return (node_list_string(view, row).into(), true);
            }
        }
        "Reservation" => or_null(pool.get_opt(row.reservation)),
        "Licenses" => or_null(pool.get_opt(row.licenses)),
        "WCKey" => or_null(pool.get_opt(row.wckey)),
        "SLUID" | "Container" | "ContainerId" => "(null)".into(),
        "StartTime" => look.stamp(row.effective_start(now)),
        "StateCompact" => row.state_pair().1.into(),
        "State" => row.state_pair().0.into(),
        "UserName" => look.users.resolve(row.uid).to_string().into(),
        "UserId" => row.uid.to_string().into(),
        "SubmitTime" => look.stamp(Some(row.submit)),
        "Nice" => row.nice.to_string().into(),
        "WorkDir" => pool.get(row.work_dir).into(),
        "MinTime" => text::short_duration(row.time_min.secs()).into(),
        "DelayBoot" => "0:00".into(),
        "NumTasks" => view.row_tasks(row).to_string().into(),
        "BatchFlag" => u8::from(row.kind() == JobKind::Batch).to_string().into(),
        "EligibleTime" => look.stamp(row.effective_eligible()),
        "Deadline" => look.stamp(row.deadline),
        "CoreSpec" => row
            .core_spec
            .map_or_else(|| "N/A".into(), |count| count.to_string().into()),
        "tres-per-socket" | "tres-bind" | "tres-freq" => "N/A".into(),
        "LastSchedEval" => look.stamp(row.start.or(Some(row.submit))),
        "PendingTime" => {
            let waited = row.start.unwrap_or(now) - row.submit;
            waited.secs().max(0).to_string().into()
        }
        "RestartCnt" => row.attempt.to_string().into(),
        "exit_code" => text::exit_pair(row.exit).into(),
        "cpus-per-task" | "CPUsPerTask" => row.asked_cpus_per_task.to_string().into(),
        "Cluster" => view.names.cluster.as_str().into(),
        _ => "".into(), // exhaustive-ok: unsupported column names are gated by can_use_queue_fast_path
    };
    (text, false)
}

fn write_row_value(
    name: &str,
    entry: &FoldedRow<'_>,
    look: &QueueLook<'_>,
    buffer: &mut String,
) -> bool {
    let view = look.view;
    let pool = &view.pool;
    let row = entry.row;
    let now = view.now;
    match name {
        "JobArrayId" if entry.folded.is_none() => {
            let ok = if row.has_array() {
                write!(buffer, "{}_{}", row.array_base.0, row.array_task)
            } else {
                write!(buffer, "{}", row.id.0)
            };
            debug_assert!(ok.is_ok());
            false
        }
        "JobID" => {
            let id = if entry.folded.is_some() && row.has_array() {
                row.array_base
            } else {
                row.id
            };
            let ok = write!(buffer, "{}", id.0);
            debug_assert!(ok.is_ok());
            false
        }
        "Partition" => {
            match partitions_cow(view, row) {
                Cow::Borrowed(s) => buffer.push_str(s),
                Cow::Owned(s) => buffer.push_str(&s),
            }
            false
        }
        "Name" => {
            buffer.push_str(pool.get(row.name));
            false
        }
        "UserName" => {
            look.users.with_name(row.uid, |u| buffer.push_str(u));
            false
        }
        "UserId" => {
            let ok = write!(buffer, "{}", row.uid);
            debug_assert!(ok.is_ok());
            false
        }
        "StateCompact" => {
            buffer.push_str(row.state_pair().1);
            false
        }
        "State" => {
            buffer.push_str(row.state_pair().0);
            false
        }
        "TimeUsed" => {
            text::write_short_duration(buffer, row.elapsed(now).secs());
            true
        }
        "TimeLimit" => {
            if row.limit.is_unlimited() {
                buffer.push_str("UNLIMITED");
                false
            } else {
                text::write_short_duration(buffer, row.limit.secs());
                true
            }
        }
        "TimeLeft" => {
            if row.limit.is_unlimited() {
                buffer.push_str("UNLIMITED");
                false
            } else {
                let left = row.limit.secs() - row.elapsed(now).secs();
                if left < 0 {
                    buffer.push_str("INVALID");
                    false
                } else {
                    text::write_short_duration(buffer, left);
                    true
                }
            }
        }
        "NumNodes" => {
            let ok = write!(buffer, "{}", view.row_nodes(row));
            debug_assert!(ok.is_ok());
            false
        }
        "NumCPUs" => {
            let ok = write!(buffer, "{}", view.row_cpus(row));
            debug_assert!(ok.is_ok());
            false
        }
        "MinCPUs" => {
            let ok = write!(buffer, "{}", row.asked_node_cpus);
            debug_assert!(ok.is_ok());
            false
        }
        "PriorityLong" => {
            let ok = write!(buffer, "{}", row.shown_priority());
            debug_assert!(ok.is_ok());
            false
        }
        "Reason" if entry.folded.is_none() => {
            buffer.push_str(row.reason_text(pool));
            false
        }
        "ReasonList" => {
            let waits = matches!(
                row.state,
                JobState::Pending
                    | JobState::Timeout
                    | JobState::OutOfMemory
                    | JobState::Deadline
                    | JobState::Failed
            );
            if waits && !row.is_completing() {
                buffer.push('(');
                match &entry.folded {
                    None => buffer.push_str(row.reason_text(pool)),
                    Some((_, all)) => {
                        for (i, why) in all.iter().enumerate() {
                            if i > 0 {
                                buffer.push(',');
                            }
                            buffer.push_str(why);
                        }
                    }
                }
                buffer.push(')');
                false
            } else {
                write_node_list(view, row, buffer);
                true
            }
        }
        "NodeList" => {
            write_node_list(view, row, buffer);
            true
        }
        "Account" => {
            buffer.push_str(
                pool.get_opt(row.account)
                    .filter(|v| !v.is_empty())
                    .unwrap_or("(null)"),
            );
            false
        }
        "QOS" => {
            buffer.push_str(qos_str(pool, row));
            false
        }
        "Comment" => {
            buffer.push_str(
                pool.get_opt(row.comment)
                    .filter(|v| !v.is_empty())
                    .unwrap_or("(null)"),
            );
            false
        }
        "Reservation" => {
            buffer.push_str(
                pool.get_opt(row.reservation)
                    .filter(|v| !v.is_empty())
                    .unwrap_or("(null)"),
            );
            false
        }
        "WorkDir" => {
            buffer.push_str(pool.get(row.work_dir));
            false
        }
        _ => {
            let (text, keep) = row_value(name, entry, look);
            buffer.push_str(&text);
            keep
        }
    }
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum SortKey<'a> {
    Number(i64),
    Text(Cow<'a, str>),
}

fn sort_key<'a>(by: &SortBy, entry: &FoldedRow<'a>, look: &QueueLook<'a>) -> SortKey<'a> {
    let view = look.view;
    let row = entry.row;
    let at = |t: Option<Time>| t.map_or(i64::MAX, |t| t.0);
    SortKey::Number(match by.0 {
        'i' => {
            let (base, task) = if row.has_array() {
                (row.array_base, row.array_task)
            } else {
                (row.id, 0)
            };
            i64::from(base.0) << 32 | i64::from(task)
        }
        'C' => view.row_cpus(row).into(),
        'c' => row.asked_node_cpus.into(),
        'D' => view.row_nodes(row).into(),
        'l' => row.limit.0,
        'L' => row.limit.0.saturating_sub(row.elapsed(view.now).0),
        'M' => row.elapsed(view.now).0,
        'p' | 'Q' => row.shown_priority().into(),
        'S' => at(row.effective_start(view.now)),
        'e' => at(row.effective_end(view.now)),
        'V' => row.submit.0,
        'U' => row.uid.into(),
        'G' => row.gid.into(),
        'd' | 'H' | 'I' | 'J' | 'z' => 0,
        'P' => return SortKey::Text(partitions_cow(view, row)),
        't' => return SortKey::Text(Cow::Borrowed(row.state_pair().1)),
        'T' => return SortKey::Text(Cow::Borrowed(row.state_pair().0)),
        'j' => return SortKey::Text(Cow::Borrowed(view.pool.get(row.name))),
        _ => return SortKey::Text(row_value(by.1, entry, look).0),
    })
}

type Tiebreak = (Option<Time>, u32);
type FixedKeyedRow<'a> = ([SortKey<'a>; 3], Tiebreak, FoldedRow<'a>);
type DynKeyedRow<'a> = (Vec<SortKey<'a>>, Tiebreak, FoldedRow<'a>);

fn cmp_tiebreak(a: Tiebreak, b: Tiebreak) -> Ordering {
    match (a.0, b.0) {
        (Some(x), Some(y)) => y.cmp(&x).then(a.1.cmp(&b.1)),
        (None, None) => b.1.cmp(&a.1),
        (x, y) => y.is_some().cmp(&x.is_some()),
    }
}

fn sort_rows<'a>(rows: &mut Vec<FoldedRow<'a>>, look: &QueueLook<'a>, sort: &[SortBy]) {
    if rows.len() <= 1 {
        return;
    }
    let now = look.view.now;
    let has_planned = look.view.has_planned;
    let tiebreak = |entry: &FoldedRow<'_>| {
        let row = entry.row;
        let t = if row.start.is_some() || row.state != JobState::Pending {
            row.start
        } else if !has_planned {
            row.begin.filter(|t| *t > now)
        } else {
            row.effective_start(now).map(|t| t.max(now))
        };
        (t, row.id.0)
    };
    if sort.len() <= 3 {
        let dummy = || SortKey::Number(0);
        let mut keyed: Vec<FixedKeyedRow<'a>> = std::mem::take(rows)
            .into_iter()
            .map(|entry| {
                let tb = tiebreak(&entry);
                let k0 = sort
                    .first()
                    .map_or_else(dummy, |by| sort_key(by, &entry, look));
                let k1 = sort
                    .get(1)
                    .map_or_else(dummy, |by| sort_key(by, &entry, look));
                let k2 = sort
                    .get(2)
                    .map_or_else(dummy, |by| sort_key(by, &entry, look));
                ([k0, k1, k2], tb, entry)
            })
            .collect();
        keyed.sort_unstable_by(|a, b| {
            for (i, (_, _, descending)) in sort.iter().enumerate() {
                let ord = if *descending {
                    b.0[i].cmp(&a.0[i])
                } else {
                    a.0[i].cmp(&b.0[i])
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            cmp_tiebreak(a.1, b.1)
        });
        rows.extend(keyed.into_iter().map(|(_, _, entry)| entry));
        return;
    }
    let mut keyed: Vec<DynKeyedRow<'a>> = std::mem::take(rows)
        .into_iter()
        .map(|entry| {
            let tb = tiebreak(&entry);
            let keys = sort.iter().map(|by| sort_key(by, &entry, look)).collect();
            (keys, tb, entry)
        })
        .collect();
    keyed.sort_unstable_by(|a, b| {
        let pairs = a.0.iter().zip(&b.0).zip(sort);
        let mut orders = pairs.map(
            |((x, y), (_, _, descending))| {
                if *descending { y.cmp(x) } else { x.cmp(y) }
            },
        );
        orders
            .find(|o| *o != Ordering::Equal)
            .unwrap_or_else(|| cmp_tiebreak(a.1, b.1))
    });
    rows.extend(keyed.into_iter().map(|(_, _, entry)| entry));
}

fn asks_for(request: Option<&str>, listed: &[String]) -> bool {
    let request = request.and_then(license::parse);
    let mut items = request.iter().flat_map(|r| &r.items);
    items.any(|(name, _)| glob::any(listed, name))
}

fn select_rows<'a>(
    view: &'a QueueView,
    config: Option<&ClusterConfig>,
    options: &Options,
    look: &QueueLook<'a>,
) -> Vec<FoldedRow<'a>> {
    let now = view.now;
    let hidden: Vec<&str> = match config {
        Some(c) if shuts_out(options) => c
            .partitions
            .iter()
            .filter(|p| nodes::closed(p))
            .map(|p| p.name.as_str())
            .collect(),
        _ => Vec::new(),
    };
    let part_names = &view.names.partitions;
    let node_names = &view.names.nodes;
    let pool = &view.pool;
    let keep = |row: &QueueRow| {
        let state = match &options.states {
            None => !row.state.is_final() || row.is_completing(),
            Some(wanted) => wanted.is_empty() || wanted.iter().any(|w| w.matches_row(row)),
        };
        let mut parts = view
            .row_parts(row)
            .iter()
            .filter_map(|p| part_names.get(p.idx()));
        let same = |wanted: &[String], found: &str| {
            wanted.is_empty() || wanted.iter().any(|w| glob::matches(w, found, true))
        };
        let elapsed = row.elapsed(now);
        let running = row.state == JobState::Running;
        state
            && options.uids.as_ref().is_none_or(|u| {
                view.asked_for(u, row.uid)
                    || !options.user_masks.is_empty()
                        && glob::any(&options.user_masks, &look.users.resolve(row.uid))
            })
            && !(options.not_me && row.uid == view.me)
            && (options.partitions.is_empty()
                || parts.clone().any(|p| glob::any(&options.partitions, p)))
            && (hidden.is_empty() || !parts.all(|p| hidden.contains(&p.as_str())))
            && same(&options.names, pool.get(row.name))
            && same(&options.accounts, pool.get(row.account))
            && same(&options.qos, qos_str(pool, row))
            && same(&options.reservations, pool.get(row.reservation))
            && (options.licenses.is_empty()
                || asks_for(pool.get_opt(row.licenses), &options.licenses))
            && options.over.is_none_or(|t| running && elapsed > t)
            && options.under.is_none_or(|t| running && elapsed < t)
            && (options.nodes.is_empty()
                || view
                    .row_allocs(row)
                    .iter()
                    .filter_map(|n| node_names.get(n.node.idx()))
                    .any(|n| glob::any(&options.nodes, n)))
    };
    let kept = view.rows.iter().filter(|r| keep(r));
    let mut rows = fold_rows(view, kept, !options.array && !options.steps);
    sort_rows(&mut rows, look, &options.sort);
    rows
}

/// Renders one cluster's columnar [`QueueView`] identically to `print::render`.
pub(super) fn render_queue(
    view: &QueueView,
    config: Option<&ClusterConfig>,
    options: &Options,
    style: &TimeStyle,
    people: &People,
    set_limit: usize,
) -> Result<String, i32> {
    if options.jobs.len() == 1 && !view.missing.is_empty() {
        eprintln!("slurm_load_jobs error: Invalid job id specified");
        return Err(1);
    }
    let unknown = options
        .nodes
        .iter()
        .find(|n| !glob::magic(n) && !view.names.nodes.contains(n));
    if let Some(node) = unknown {
        crate::complain!("squeue", "Invalid node name {node}");
        return Err(1);
    }
    let users = UserCache::new(view, people);
    let look = QueueLook {
        view,
        style,
        users: &users,
        people,
        set_limit,
    };
    let rows = select_rows(view, config, options, &look);
    let mut out = String::with_capacity(rows.len().min(MAX_FAST_ROWS).saturating_mul(84) + 128);
    if options.banner {
        out.push_str(&text::date_banner(view.now));
        out.push('\n');
    }
    if options.header {
        header_line(&options.layout, &mut out);
    }
    let mut scratch = String::with_capacity(128);
    for entry in &rows {
        options
            .layout
            .line_with(&mut out, &mut scratch, |column, buffer| {
                write_row_value(column.name, entry, &look, buffer)
            });
    }
    Ok(out)
}

/// Projects a [`JobsView`] into an equivalent columnar [`QueueView`].
#[must_use]
pub fn project_jobs_view(jview: &JobsView) -> QueueView {
    let mut interner = StringInterner::new();
    let mut parts = Vec::new();
    let mut allocs = Vec::new();
    let mut rows = Vec::with_capacity(jview.jobs.len().min(MAX_FAST_ROWS));
    let mut has_planned = false;
    for job in &jview.jobs {
        let spec = &*job.spec;
        let cpus_per_task = spec.res.cpus_per_task.unwrap_or(1).max(1);
        let least = spec.res.min_nodes.max(1);
        let each = spec.res.ntasks_per_node.unwrap_or(1).max(1);
        let tasks = spec
            .res
            .ntasks
            .unwrap_or_else(|| least.saturating_mul(each))
            .max(1);
        let nodes = match spec.res.ntasks_per_node {
            Some(n) if n > 0 => least.max(tasks.div_ceil(n)),
            _ => least,
        };
        let gpu_cpus = spec.res.gpu_cpus(u64::from(nodes), u64::from(tasks));
        let asked_cpus = tasks
            .saturating_mul(cpus_per_task)
            .max(nodes)
            .max(nodes.saturating_mul(spec.res.min_cpus()))
            .max(u32::try_from(gpu_cpus).unwrap_or(u32::MAX));
        let asked_node_cpus = spec
            .res
            .ntasks_per_node
            .unwrap_or(1)
            .max(1)
            .saturating_mul(cpus_per_task)
            .max(spec.res.min_cpus())
            .max(u32::try_from(gpu_cpus.div_ceil(u64::from(nodes))).unwrap_or(u32::MAX));
        let planned_start = jview
            .planned
            .binary_search_by_key(&job.id, |p| p.0)
            .ok()
            .map(|i| jview.planned[i].1);
        has_planned |= planned_start.is_some();
        let (array_base, array_task, array_throttle) = match job.array {
            Some(a) => (
                a.base,
                a.task,
                jview
                    .throttles
                    .iter()
                    .find(|t| t.0 == a.base)
                    .map_or(0, |t| t.1),
            ),
            None => (JobId(0), 0, 0),
        };
        let (part_inline, part_start, part_len) = match job.parts.as_slice() {
            [] => (PartIdx(0), 0, 0),
            [one] => (*one, 0, 1),
            many => {
                let st = u32::try_from(parts.len()).unwrap_or(0);
                parts.extend_from_slice(many);
                (PartIdx(0), st, u16::try_from(many.len()).unwrap_or(0))
            }
        };
        let (alloc_start, alloc_len) = match &job.alloc {
            Some(alloc) => {
                let st = u32::try_from(allocs.len()).unwrap_or(0);
                allocs.extend(alloc.nodes.iter().map(|n| QueueNodeAlloc {
                    node: n.node,
                    cpus: n.cpus,
                    tasks: n.tasks,
                    mem_mb: n.mem_mb,
                }));
                (st, u32::try_from(alloc.nodes.len()).unwrap_or(0))
            }
            None => (0, 0),
        };
        let gres = if spec.res.gres.is_empty() {
            EMPTY_STR
        } else {
            interner.intern(&facts::gres_per(job, Per::Node))
        };
        let req_nodelist = if spec.res.nodelist.is_empty() {
            EMPTY_STR
        } else {
            interner.intern(&text::node_list(&spec.res.nodelist))
        };
        let exclude = if spec.res.exclude.is_empty() {
            EMPTY_STR
        } else {
            interner.intern(&text::node_list(&spec.res.exclude))
        };
        let features = spec
            .res
            .constraint
            .as_ref()
            .map_or(EMPTY_STR, |c| interner.intern(&c.to_string()));
        rows.push(QueueRow {
            id: job.id,
            array_base,
            array_task,
            array_throttle,
            state: job.state,
            reason: job.reason,
            uid: spec.cred.uid,
            gid: spec.cred.gid,
            priority: job.priority,
            nice: spec.nice,
            attempt: job.attempt,
            submit: job.submit,
            eligible: job.eligible,
            start: job.start,
            end: job.end,
            planned_start,
            begin: spec.begin,
            deadline: spec.deadline,
            suspended: job.suspended,
            suspended_for: job.suspended_for,
            limit: job.limit,
            time_min: spec.res.time_min().unwrap_or(Span(0)),
            min_nodes: spec.res.min_nodes,
            max_nodes: spec.res.max_nodes,
            asked_tasks: tasks,
            asked_nodes: nodes,
            asked_cpus,
            asked_node_cpus,
            asked_cpus_per_task: cpus_per_task,
            mem_req: spec.res.mem,
            core_spec: spec
                .res
                .specialization()
                .map(purr_core::specialization::Request::count),
            exit: job.exit,
            part_inline,
            part_start,
            part_len,
            alloc_start,
            alloc_len,
            flags: QueueRow::flags_for_job(job),
            name: interner.intern(&spec.name),
            account: interner.intern_opt(spec.account.as_deref()),
            qos: interner.intern_opt(spec.qos.as_deref()),
            wckey: EMPTY_STR,
            reservation: interner.intern_opt(spec.res.reservation.as_deref()),
            comment: interner.intern_opt(spec.comment.as_deref()),
            work_dir: interner.intern(&spec.cwd),
            submit_host: interner.intern(&spec.submit_host),
            note: interner.intern_opt(job.note.as_deref()),
            dependency: EMPTY_STR,
            licenses: interner.intern_opt(spec.res.licenses()),
            gres,
            req_nodelist,
            exclude,
            features,
        });
    }
    QueueView {
        now: jview.now,
        names: jview.names.clone(),
        threads: Arc::clone(&jview.threads),
        pool: interner.finish(),
        parts,
        allocs,
        rows,
        missing: jview.missing.clone(),
        me: jview.me,
        users: jview.users.clone(),
        has_planned,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use purr_core::ids::NodeIdx;
    use purr_core::job::{Alloc, Exit, Hold, NodeAlloc, Reason};
    use purr_core::spec::{Constraint, GresReq, JobSpec, MemReq};

    use crate::facts::Facts;
    use crate::facts::fixture::{NOW, config, job, start, task, view};
    use crate::squeue::columns::Look;
    use crate::squeue::options::parse;
    use crate::squeue::print::render;

    fn project(jview: &JobsView) -> QueueView {
        project_jobs_view(jview)
    }

    fn fixture_jobs() -> JobsView {
        let mut run = job(10, JobState::Running);
        start(&mut run, 0, NOW - 95);
        run.priority = 500;
        let mut run_spec = JobSpec::clone(&run.spec);
        run_spec.name = "train".into();
        run_spec.account = Some("ml".into());
        run_spec.qos = Some("high".into());
        run_spec.comment = Some("epoch1".into());
        run_spec.cwd = "/work/ml".into();
        run_spec.res.mem = Some(MemReq::PerNode(2048));
        run_spec.res.gres = vec![GresReq {
            kind: "gpu".into(),
            model: Some("h100".into()),
            count: 2,
            per: Per::Node,
        }];
        run_spec.res.constraint = Some(Constraint::Has("nvlink".into()));
        run_spec
            .res
            .set_extras(|e| e.licenses = Some("matlab:1".into()));
        run.spec = Arc::new(run_spec);
        run.alloc = Some(Arc::new(Alloc {
            nodes: vec![
                NodeAlloc {
                    node: NodeIdx(1),
                    cpus: 4,
                    tasks: 1,
                    mem_mb: 2048,
                    ..NodeAlloc::default()
                },
                NodeAlloc {
                    node: NodeIdx(0),
                    cpus: 4,
                    tasks: 1,
                    mem_mb: 2048,
                    ..NodeAlloc::default()
                },
            ],
            ..Alloc::default()
        }));

        let mut held = job(11, JobState::Pending);
        held.hold = Some(Hold::User);
        held.reason = Reason::JobHeldUser;
        held.priority = 999;
        let mut held_spec = JobSpec::clone(&held.spec);
        held_spec.name = "holdme".into();
        held_spec.res.reservation = Some("maint".into());
        held.spec = Arc::new(held_spec);

        let mut t1 = task(20, 1);
        t1.reason = Reason::JobArrayTaskLimit;
        let mut t2 = task(20, 2);
        t2.reason = Reason::Resources;
        let mut t3 = task(20, 3);
        t3.reason = Reason::Resources;
        t3.exit = Exit { code: 0, signal: 0 };

        let mut jview = view(vec![run, held, t1, t2, t3]);
        jview.planned = vec![(JobId(11), Time::from_secs(NOW + 120))];
        jview.throttles = vec![(JobId(20), 2)];
        jview
    }

    #[test]
    fn fast_path_matches_full_render_byte_for_byte() -> Result<(), String> {
        let jview = fixture_jobs();
        let qview = project(&jview);
        let cfg = config();
        let people = People::of(&[(1000, "alice"), (0, "root")]);
        let style = TimeStyle::Standard;
        let cases: &[&[&str]] = &[
            &[],
            &["-l"],
            &["-r"],
            &["-a"],
            &[
                "-o",
                "%i|%A|%F|%K|%P|%j|%u|%U|%T|%t|%M|%l|%L|%D|%C|%R|%N|%r|%Q|%p|%a|%q|%w|%S|%V|%e|%f|%b|%k|%v|%Z",
            ],
            &[
                "-O",
                "JobID,Partition,Name,UserName,State,TimeUsed,NumNodes,NumCPUs,ReasonList,Account,QOS,Licenses,WorkDir",
            ],
            &["-S", "-p,i"],
            &["-S", "S,i"],
            &["-S", "P,t,j,u"],
            &["-t", "PD"],
            &["-u", "alice"],
            &["-u", "root"],
            &["-p", "main"],
            &["-A", "ml"],
            &["-q", "high"],
            &["-n", "train"],
            &["-L", "matlab"],
            &["--me"],
            &["--notme"],
            &["-w", "n1"],
        ];
        for args in cases {
            let owned = args.iter().map(|s| (*s).to_owned()).collect();
            let options = parse(owned, &|_| None).map_err(|s| format!("{s:?}"))?;
            assert!(
                can_use_queue_fast_path(&options),
                "expected fast path for {args:?}"
            );
            let look = Look {
                facts: Facts {
                    view: &jview,
                    config: Some(&cfg),
                    people: &people,
                },
                style: &style,
                options: &options,
                set_limit: 63,
            };
            let full = render(&look);
            let fast = render_queue(&qview, Some(&cfg), &options, &style, &people, 63)
                .map_err(|code| format!("fast render failed with {code} for {args:?}"))?;
            assert_eq!(fast, full, "mismatch for args {args:?}");
        }
        let dep_opts =
            parse(vec!["-o".into(), "%i %E".into()], &|_| None).map_err(|s| format!("{s:?}"))?;
        assert!(!can_use_queue_fast_path(&dep_opts));
        let start_opts = parse(vec!["--start".into()], &|_| None).map_err(|s| format!("{s:?}"))?;
        assert!(!can_use_queue_fast_path(&start_opts));
        let mem_sort =
            parse(vec!["-S".into(), "m".into()], &|_| None).map_err(|s| format!("{s:?}"))?;
        assert!(!can_use_queue_fast_path(&mem_sort));
        let json_opts = parse(vec!["--json".into()], &|_| None).map_err(|s| format!("{s:?}"))?;
        assert!(!can_use_queue_fast_path(&json_opts));
        Ok(())
    }
}
