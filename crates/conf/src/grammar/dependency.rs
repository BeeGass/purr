//! Dependency clauses and array task selections.

use purr_core::ids::JobId;
use purr_core::jobenv;
use purr_core::msg::JobSel;
use purr_core::outcome::{self, Condition};
use purr_core::spec::{ArraySpec, DepJob, DepTerm, Dependency};
use purr_core::time::Span;

use super::{Bad, bad, job_sel, number};

/// Commas and colons within a numeric job's task list are part of the selection.
/// Brackets in an outcome value do not change the meaning of its separators.
fn fields(text: &str, sep: char) -> impl Iterator<Item = &str> {
    let (mut numeric, mut underscore, mut tasks) = (true, false, false);
    text.split(move |c: char| {
        match c {
            '[' if underscore => tasks = true,
            ']' => tasks = false,
            _ => {}
        }
        underscore = numeric && c == '_';
        numeric =
            matches!(c, ':' | ',' | '?') || numeric && (c.is_ascii_digit() || c.is_whitespace());
        !tasks && c == sep
    })
}

/// A job, an array (`_*` says the same), or one task of it.
fn dep_job(s: &str) -> Result<DepJob, Bad> {
    let (id, task) = match s.split_once('_') {
        None => (s, Some(None)),
        Some((id, "*")) => (id, Some(None)),
        Some((id, task)) => (id, number::<u32>(task).map(Some)),
    };
    let job = number::<u32>(id).filter(|n| *n > 0).map(JobId);
    match (job, task) {
        (Some(job), Some(task)) => Ok(DepJob { job, task }),
        _ => bad(format!("Job dependency problem: invalid job id \"{s}\"")),
    }
}

fn too_many() -> Bad {
    Bad(format!(
        "Job dependency problem: too many terms, the limit is {}",
        Dependency::MAX_TERMS
    ))
}

struct Terms {
    list: Vec<DepTerm>,
    /// Only an expansion can multiply a small input into a large environment variable.
    bytes_left: Option<usize>,
}

impl Terms {
    fn push(&mut self, term: DepTerm) -> Result<(), Bad> {
        if self.list.len() >= Dependency::MAX_TERMS {
            return Err(too_many());
        }
        if let Some(left) = &mut self.bytes_left {
            // One byte for the separator, or the final NUL when this is the last term.
            let bytes = jobenv::dependency_term(&term).len() + 1;
            *left = left.checked_sub(bytes).ok_or_else(|| {
                Bad(
                    "Job dependency problem: expansion exceeds 128 KiB for SLURM_JOB_DEPENDENCY"
                        .to_owned(),
                )
            })?;
        }
        self.list.push(term);
        Ok(())
    }

    /// Keep the same terms as if the user had named every task separately.
    fn jobs(&mut self, id: &str, make: impl Fn(DepJob) -> DepTerm) -> Result<(), Bad> {
        if !id.contains("_[") {
            return self.push(make(dep_job(id)?));
        }
        let remaining = Dependency::MAX_TERMS - self.list.len();
        // Bound the number of ranges before collecting them, then the indices they cover.
        if id.matches(',').count() >= remaining {
            return Err(too_many());
        }
        let Ok(JobSel {
            job,
            tasks: Some(ranges),
        }) = job_sel(id)
        else {
            return bad(format!(
                "Job dependency problem: invalid array task selection \"{id}\""
            ));
        };
        let array = ArraySpec {
            ranges,
            max_running: None,
        };
        for task in array.tasks(remaining).ok_or_else(too_many)? {
            self.push(make(DepJob {
                job,
                task: Some(task),
            }))?;
        }
        Ok(())
    }

    fn after_if(&mut self, item: &str, rest: &str) -> Result<(), Bad> {
        let mut parts = fields(rest, ':');
        let id = parts.next().unwrap_or_default();
        let conditions: Option<Vec<Condition>> = parts
            .take(outcome::MOST + 1)
            .map(Condition::parse)
            .collect();
        let Some(conditions) = conditions.filter(|c| !c.is_empty()) else {
            return bad(format!(
                "Job dependency problem: \"{item}\" is not afterif:JOB:NAME.lt.VALUE (or .le. .gt. \
                 .ge. .eq. .ne.)"
            ));
        };
        if conditions.len() > outcome::MOST {
            return bad(format!(
                "Job dependency problem: at most {} conditions per job",
                outcome::MOST
            ));
        }
        self.jobs(id, |job| DepTerm::AfterIf(job, conditions.clone()))
    }
}

/// `--dependency` takes `type:job[:job...]` items joined by `,` (all) or `?` (any),
/// `singleton`, or bare job ids which mean `afterany`. `12_[1-5:2,8]` selects tasks
/// 1, 3, 5 and 8. An empty value or `0` clears the dependency.
///
/// # Errors
///
/// Returns `Bad` if `,` and `?` are mixed, a dependency type is unknown or
/// unsupported, a job id, array selection, delay, or `afterif` condition is
/// invalid, or expansion exceeds `Dependency::MAX_TERMS` or the 128 KiB
/// `SLURM_JOB_DEPENDENCY` limit.
pub fn dependency(s: &str) -> Result<Option<Dependency>, Bad> {
    let t = s.trim();
    if t.is_empty() || t == "0" {
        return Ok(None);
    }
    let any = t.contains('?');
    if any && fields(t, ',').nth(1).is_some() {
        return bad("Job dependency problem: \",\" and \"?\" cannot be mixed");
    }
    let mut terms = Terms {
        list: Vec::new(),
        bytes_left: t
            .contains("_[")
            .then_some((128 << 10) - "SLURM_JOB_DEPENDENCY=".len()),
    };
    for item in fields(t, if any { '?' } else { ',' }).map(str::trim) {
        if item.eq_ignore_ascii_case("singleton") {
            terms.push(DepTerm::Singleton)?;
            continue;
        }
        let (kind, ids) = match item.split_once(':') {
            Some((kind, ids)) if kind.starts_with(|c: char| c.is_ascii_alphabetic()) => {
                (kind.to_ascii_lowercase(), ids)
            }
            _ => ("afterany".to_owned(), item),
        };
        if kind == "afterif" {
            terms.after_if(item, ids)?;
            continue;
        }
        for id in fields(ids, ':') {
            let (id, delay) = match id.split_once('+') {
                Some((id, minutes)) if kind == "after" => {
                    let minutes = super::minute_count(minutes)
                        .and_then(|m| u32::try_from(m).ok())
                        .ok_or_else(|| Bad(format!("Job dependency problem: \"{item}\"")))?;
                    (id, Span::from_mins(i64::from(minutes)))
                }
                _ => (id, Span(0)),
            };
            match kind.as_str() {
                "after" => terms.jobs(id, |job| DepTerm::After(job, delay))?,
                "afterany" => terms.jobs(id, DepTerm::AfterAny)?,
                "afterok" => terms.jobs(id, DepTerm::AfterOk)?,
                "afternotok" => terms.jobs(id, DepTerm::AfterNotOk)?,
                "aftercorr" => terms.jobs(id, DepTerm::AfterCorr)?,
                "afterburstbuffer" | "expand" => {
                    return bad(format!("dependency type \"{kind}\" is not supported"));
                }
                _ => return bad(format!("Job dependency problem: unknown type \"{kind}\"")),
            }
        }
    }
    Ok(Some(Dependency {
        all: !any,
        terms: terms.list,
    }))
}
