//! The table of `sacct`: its lines, their order and how each field is fitted in its column.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;

use purr_core::job::{Job, Step};

use super::Cluster;
use super::fields::{Field, Line};
use super::options::{Options, Part, names, selected};
use crate::facts::{self, Facts, People, Row};
use crate::table::{among, pad};
use crate::text::{self, TimeStyle};

/// Numbers and times, which overflow a narrow column instead of being cut.
const NEVER_CUT: &str = "AllocCPUS AllocNodes AssocID AveCPU ConsumedEnergyRaw CPUTime \
CPUTimeRAW DBIndex Elapsed ElapsedRaw Eligible End GID MinCPU NCPUS NNodes NTasks Planned \
PlannedCPU PlannedCPURAW Priority QOSRAW ReqCPUS ReqNodes Restarts Start Submit Suspended \
SystemCPU Timelimit TimelimitRaw TotalCPU UID UserCPU WCKeyID";

/// How a value that is wider than its column is treated.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Cut {
    /// Cut, with `+` as the last character.
    Marked,
    /// Cut, as header words are.
    Plain,
    Never,
}

/// What a field may put on the terminal. Names and comments are other people's text; the
/// submitted line is copied to submit the job again, so it keeps its line breaks and tabs.
fn printable(field: &Field, value: String) -> String {
    let clean = if field.name == "SubmitLine" {
        text::safe_lines
    } else {
        text::safe
    };
    match clean(&value) {
        Cow::Owned(cleaned) => cleaned,
        Cow::Borrowed(_) => value,
    }
}

/// Writes one line of the table.
fn write_line(out: &mut String, options: &Options, mut value: impl FnMut(&Field) -> (String, Cut)) {
    if let Some((delimiter, trailing)) = &options.parsable {
        for (i, field) in options.fields.iter().enumerate() {
            if i > 0 {
                out.push_str(delimiter);
            }
            out.push_str(&printable(field, value(field).0));
        }
        if *trailing {
            out.push_str(delimiter);
        }
    } else {
        for field in &options.fields {
            let (text, cut) = value(field);
            let text = printable(field, text);
            let long = field.width > 0 && text.chars().count() > field.width;
            if long && cut == Cut::Marked {
                out.extend(text.chars().take(field.width - 1));
                out.push('+');
            } else {
                pad(out, &text, field.width, field.right, cut == Cut::Plain);
            }
            out.push(' ');
        }
    }
    out.push('\n');
}

fn header(out: &mut String, options: &Options) {
    write_line(out, options, |f| (f.name.to_owned(), Cut::Plain));
    if options.parsable.is_none() {
        for field in &options.fields {
            out.extend(std::iter::repeat_n('-', field.width));
            out.push(' ');
        }
        out.push('\n');
    }
}

/// The jobs of all clusters that pass the filters, in the order of submission.
pub(super) fn chosen<'a>(
    clusters: &'a [Cluster],
    people: &'a People,
    options: &Options,
) -> Vec<(Facts<'a>, Row<'a>)> {
    let mut all = Vec::new();
    for cluster in clusters {
        let facts = Facts {
            view: &cluster.view,
            config: cluster.config.as_deref(),
            people,
        };
        // Without `--duplicates` only the last attempt of a job counts.
        let mut kept: Vec<&Arc<Job>> = Vec::new();
        for job in cluster
            .view
            .jobs
            .iter()
            .filter(|j| selected(j, &facts, options))
        {
            match kept.last_mut() {
                Some(before) if before.id == job.id && !options.duplicates => *before = job,
                _ => kept.push(job),
            }
        }
        let rows = facts::rows(kept, !options.array);
        all.extend(rows.into_iter().map(|row| (facts, row)));
    }
    all.sort_by_key(|(_, row)| {
        let job = row.job;
        let array = job.array.map_or((job.id, 0), |a| (a.base, a.task));
        (job.submit, array, job.id, job.attempt)
    });
    all
}

/// The numbers of the QOS of the cluster that facts are of.
fn ids_of<'a>(clusters: &'a [Cluster], facts: &Facts<'_>) -> Option<&'a BTreeMap<String, u32>> {
    let found = clusters
        .iter()
        .find(|c| std::ptr::eq(&raw const c.view, facts.view));
    found.map(|c| &c.qos)
}

pub(super) fn render(
    clusters: &[Cluster],
    people: &People,
    options: &Options,
    style: &TimeStyle,
) -> String {
    let mut out = String::new();
    if options.header {
        header(&mut out, options);
    }
    for (facts, row) in &chosen(clusters, people, options) {
        let asked = |part: Part| {
            let mut entries = options.jobs.iter();
            entries.any(|(sel, p)| *p == part && names(sel, row.job))
        };
        let whole = options.jobs.is_empty() || asked(Part::Whole);
        let steps = facts::steps(row.job, facts.view.now);
        let wanted = |s: &&Cow<'_, Step>| whole && !options.allocations || asked(Part::Step(s.id));
        let lines = whole.then_some(None).into_iter();
        let lines = lines.chain(steps.iter().filter(wanted).map(|s| Some(&**s)));
        for step in lines {
            let line = Line {
                facts: *facts,
                row,
                step,
                options,
                style,
                qos_ids: ids_of(clusters, facts),
            };
            write_line(&mut out, options, |f| {
                let never = among(NEVER_CUT, f.name);
                let cut = if never { Cut::Never } else { Cut::Marked };
                (line.value(f.name), cut)
            });
        }
    }
    out
}
