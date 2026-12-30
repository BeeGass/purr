//! The listing of `squeue`: the jobs that pass the filters, their order, and how they are
//! written.

use std::borrow::Cow;
use std::cmp::Ordering;

use purr_core::job::{Job, JobState, StepId};
use purr_core::license;
use purr_core::time::Time;

use super::columns::{Look, job_value, write_job_value};
use super::options::{Options, SortBy};
use crate::facts::{self, Row};
use crate::table::{Heading, Layout};
use crate::{nodes, text};

/// Writes the header line of a layout; node lists keep their header words.
pub(super) fn header_line(layout: &Layout<Heading>, out: &mut String) {
    layout.line(out, |column, buffer| {
        buffer.push_str(column.header);
        matches!(
            column.name,
            "NodeList" | "ReasonList" | "SchedNodes" | "Nodes"
        )
    });
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum SortKey<'a> {
    Number(i64),
    Text(Cow<'a, str>),
}

fn sort_key<'a>(by: &SortBy, row: &Row<'a>, look: &Look<'a>) -> SortKey<'a> {
    let facts = look.facts;
    let job: &'a Job = row.job;
    let at = |t: Option<Time>| t.map_or(i64::MAX, |t| t.0);
    SortKey::Number(match by.0 {
        'i' => {
            let (base, task) = job.array.map_or((job.id, 0), |a| (a.base, a.task));
            i64::from(base.0) << 32 | i64::from(task)
        }
        'C' => facts.cpus(job).into(),
        'c' => facts.asked(job).node_cpus.into(),
        'D' => facts.nodes(job).into(),
        'm' => i64::try_from(facts.min_memory(job).1).unwrap_or(i64::MAX),
        'l' => job.limit.0,
        'L' => job.limit.0.saturating_sub(job.elapsed(facts.view.now).0),
        'M' => job.elapsed(facts.view.now).0,
        'p' | 'Q' => facts::priority(job).into(),
        'S' => at(facts.start(job)),
        'e' => at(facts.end(job)),
        'V' => job.submit.0,
        'U' => job.spec.cred.uid.into(),
        'G' => job.spec.cred.gid.into(),
        'd' | 'H' | 'I' | 'J' | 'z' => 0,
        'P' => return SortKey::Text(facts.partitions_cow(job)),
        't' => return SortKey::Text(Cow::Borrowed(facts::state(job).1)),
        'T' => return SortKey::Text(Cow::Borrowed(facts::state(job).0)),
        'j' => return SortKey::Text(Cow::Borrowed(&job.spec.name)),
        _ => {
            return SortKey::Text(job_value(by.1, row, look).0);
        }
    })
}

type Tiebreak = (Option<Time>, u32);
type FixedKeyedRow<'a> = ([SortKey<'a>; 3], Tiebreak, Row<'a>);
type DynKeyedRow<'a> = (Vec<SortKey<'a>>, Tiebreak, Row<'a>);

fn cmp_tiebreak(a: Tiebreak, b: Tiebreak) -> Ordering {
    match (a.0, b.0) {
        (Some(x), Some(y)) => y.cmp(&x).then(a.1.cmp(&b.1)),
        (None, None) => b.1.cmp(&a.1),
        (x, y) => y.is_some().cmp(&x.is_some()),
    }
}

fn sort_rows<'a>(rows: &mut Vec<Row<'a>>, look: &Look<'a>) {
    if rows.len() <= 1 {
        return;
    }
    let now = look.facts.view.now;
    let has_planned = !look.facts.view.planned.is_empty();
    // Ties are left in the order of the expected start: latest first, unknown last.
    let tiebreak = |r: &Row<'_>| {
        let t = if r.job.start.is_some() || r.job.state != JobState::Pending {
            r.job.start
        } else if !has_planned {
            r.job.spec.begin.filter(|t| *t > now)
        } else {
            look.facts.start(r.job).map(|t| t.max(now))
        };
        (t, r.job.id.0)
    };
    let sort = &look.options.sort;
    if sort.len() <= 3 {
        let dummy = || SortKey::Number(0);
        let mut keyed: Vec<FixedKeyedRow<'a>> = std::mem::take(rows)
            .into_iter()
            .map(|row| {
                let tb = tiebreak(&row);
                let k0 = sort
                    .first()
                    .map_or_else(dummy, |by| sort_key(by, &row, look));
                let k1 = sort
                    .get(1)
                    .map_or_else(dummy, |by| sort_key(by, &row, look));
                let k2 = sort
                    .get(2)
                    .map_or_else(dummy, |by| sort_key(by, &row, look));
                ([k0, k1, k2], tb, row)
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
        rows.extend(keyed.into_iter().map(|(_, _, row)| row));
        return;
    }
    let mut keyed: Vec<DynKeyedRow<'a>> = std::mem::take(rows)
        .into_iter()
        .map(|row| {
            let tb = tiebreak(&row);
            let keys = sort.iter().map(|by| sort_key(by, &row, look)).collect();
            (keys, tb, row)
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
    rows.extend(keyed.into_iter().map(|(_, _, row)| row));
}

/// Whether hidden partitions and those closed to the user are left out. Naming partitions
/// asks for them, and naming jobs sets `all`.
pub(super) fn shuts_out(options: &Options) -> bool {
    !options.all && options.partitions.is_empty()
}

/// The jobs that pass the filters, as sorted rows.
pub(super) fn select<'a>(look: &Look<'a>) -> Vec<Row<'a>> {
    let facts = look.facts;
    let options = look.options;
    let now = facts.view.now;
    let hidden: Vec<&str> = match facts.config {
        Some(c) if shuts_out(options) => {
            let shut = c.partitions.iter().filter(|p| nodes::closed(p));
            shut.map(|p| p.name.as_str()).collect()
        }
        _ => Vec::new(),
    };
    let names = &facts.view.names.partitions;
    let keep = |job: &Job| {
        let spec = &job.spec;
        let state = match &options.states {
            None => !job.state.is_final() || job.ending.is_some(),
            Some(wanted) => wanted.is_empty() || wanted.iter().any(|w| w.matches(job)),
        };
        let mut parts = job.parts.iter().filter_map(|p| names.get(p.idx()));
        let same = |wanted: &[String], found: &str| {
            wanted.is_empty() || wanted.iter().any(|w| crate::glob::matches(w, found, true))
        };
        let elapsed = job.elapsed(now);
        let running = job.state == JobState::Running;
        state
            && options.uids.as_ref().is_none_or(|u| {
                facts.view.asked_for(u, spec.cred.uid)
                    || !options.user_masks.is_empty()
                        && crate::glob::any(
                            &options.user_masks,
                            &facts.people.user_in(facts.view, spec.cred.uid),
                        )
            })
            && !(options.not_me && spec.cred.uid == facts.view.me)
            && (options.partitions.is_empty()
                || parts
                    .clone()
                    .any(|p| crate::glob::any(&options.partitions, p)))
            && (hidden.is_empty() || !parts.all(|p| hidden.contains(&p.as_str())))
            && same(&options.names, &spec.name)
            && same(
                &options.accounts,
                spec.account.as_deref().unwrap_or_default(),
            )
            && same(&options.qos, facts::qos(job))
            && same(
                &options.reservations,
                spec.res.reservation.as_deref().unwrap_or_default(),
            )
            && (options.licenses.is_empty() || asks_for(spec.res.licenses(), &options.licenses))
            && options.over.is_none_or(|t| running && elapsed > t)
            && options.under.is_none_or(|t| running && elapsed < t)
            && (options.nodes.is_empty()
                || facts
                    .node_names(job)
                    .iter()
                    .any(|n| crate::glob::any(&options.nodes, n)))
    };
    let kept = facts.view.jobs.iter().filter(|j| keep(j));
    let mut rows = facts::rows(kept, !options.array && !options.steps);
    if !options.steps {
        sort_rows(&mut rows, look);
    }
    rows
}

/// True if a `--licenses` request names one of the licences listed.
fn asks_for(request: Option<&str>, listed: &[String]) -> bool {
    let request = request.and_then(license::parse);
    let mut items = request.iter().flat_map(|r| &r.items);
    items.any(|(name, _)| crate::glob::any(listed, name))
}

fn step_lines(rows: &[Row<'_>], look: &Look<'_>, out: &mut String) {
    let facts = look.facts;
    for row in rows {
        let job = row.job;
        let steps = facts::steps(job, facts.view.now);
        let holds = matches!(job.state, JobState::Running | JobState::Suspended);
        for step in steps.iter().filter(|s| holds && !s.state.is_final()) {
            let (id, name) = (step.id, &step.name);
            if !look.options.wants_step(job, id) {
                continue;
            }
            look.options.layout.line(out, |column, buffer| {
                let text: Cow<'_, str> = match column.name {
                    "StepId" => {
                        let job = facts.id_text(row, look.set_limit);
                        match id {
                            StepId::Batch => format!("{job}.batch").into(),
                            StepId::Num(n) => format!("{job}.{n}").into(),
                        }
                    }
                    "StepName" => name.as_str().into(),
                    "Nodes" => {
                        return {
                            buffer.push_str(&facts.node_list(job));
                            true
                        };
                    }
                    "TimeLimit" => "UNLIMITED".into(),
                    "NumTasks" => step.tasks.to_string().into(),
                    "NumCPUs" => step.cpus.to_string().into(),
                    "StepState" => step.state.name().into(),
                    "JobId" => job.id.to_string().into(),
                    "TimeUsed" | "Partition" | "UserName" | "UserId" | "StartTime"
                    | "ArrayJobId" | "ArrayTaskId" => job_value(column.name, row, look).0,
                    _ => "".into(), // exhaustive-ok: matching &str step column name
                };
                buffer.push_str(&text);
                false
            });
        }
    }
}

/// The listing of one cluster.
pub(super) fn render(look: &Look<'_>) -> String {
    let options = look.options;
    let rows = select(look);
    let mut out = String::with_capacity(rows.len().saturating_mul(84) + 128);
    if options.banner {
        out.push_str(&text::date_banner(look.facts.view.now));
        out.push('\n');
    }
    if options.header {
        header_line(&options.layout, &mut out);
    }
    if options.steps {
        step_lines(&rows, look, &mut out);
        return out;
    }
    let mut scratch = String::with_capacity(128);
    for row in &rows {
        options
            .layout
            .line_with(&mut out, &mut scratch, |column, buffer| {
                write_job_value(column.name, row, look, buffer)
            });
    }
    out
}
