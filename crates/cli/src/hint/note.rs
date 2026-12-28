//! What the note says.

use std::cmp::Reverse;
use std::sync::Arc;

use purr_core::job::{Job, JobState};
use purr_core::time::{Span, Time};

use crate::text;

/// The runs looked at, at most and at least.
const MOST: usize = 20;
const LEAST: usize = 3;
/// Shorter runs say little about what a program needs.
const BRIEF: Span = Span::from_secs(60);
/// How much has to be left unused to be worth saying.
const MEMORY_MB: u64 = 1024;
const TIME_SECS: i64 = 30 * 60;

/// How much a run of a job that is over used of memory, in MB, and how long it ran.
fn used(job: &Job) -> (u64, i64) {
    let memory = job
        .usage
        .max_rss_kb
        .max(job.usage.mem_peak_kb)
        .div_ceil(1024);
    (memory, job.elapsed(Time(0)).secs())
}

/// Memory, rounded up: `9G`, `8.9G`, `512M`.
fn memory(mb: u64) -> String {
    if mb < 1024 {
        return format!("{mb}M");
    }
    let tenths = mb.saturating_mul(10).div_ceil(1024);
    match (tenths / 10, tenths % 10) {
        (whole, 0) => format!("{whole}G"),
        (whole, tenth) => format!("{whole}.{tenth}G"),
    }
}

/// A time in words, rounded up: `41 minutes`, `2 hours`, `1 day`.
fn lasted(secs: i64) -> String {
    let (number, unit) = if secs > 0 && secs % 86_400 == 0 {
        (secs / 86_400, "day")
    } else if secs >= 90 * 60 {
        ((secs + 3599) / 3600, "hour")
    } else {
        ((secs + 59) / 60, "minute")
    };
    let s = if number == 1 { "" } else { "s" };
    format!("{number} {unit}{s}")
}

/// What the request of this job is far above, after the last runs of its name: the memory it
/// asks for on a node and its time limit. Only runs that completed count, and nothing is said
/// of what others of the last ones ran out of.
pub(super) fn about(job: &Job, asked_mb: Option<u64>, runs: &[Arc<Job>]) -> Option<String> {
    let mut before: Vec<&Job> = runs
        .iter()
        .map(|r| &**r)
        .filter(|r| r.id != job.id && r.end.is_some())
        .collect();
    before.sort_by_key(|r| Reverse((r.end, r.id)));
    before.truncate(MOST);
    let done: Vec<(u64, i64)> = before
        .iter()
        .filter(|r| r.state == JobState::Completed && r.elapsed(Time(0)) >= BRIEF)
        .map(|r| used(r))
        .collect();
    if done.len() < LEAST {
        return None;
    }
    let ran_out = |of: JobState| before.iter().any(|r| r.state == of);
    let mut over = Vec::new();
    let most = done.iter().map(|d| d.0).max()?;
    if let Some(asked) = asked_mb
        && most > 0
        && most.saturating_mul(2) < asked
        && asked - most >= MEMORY_MB
        && !ran_out(JobState::OutOfMemory)
    {
        let asked = text::mem(asked);
        over.push(format!("{} of memory (asks for {asked})", memory(most)));
    }
    let longest = done.iter().map(|d| d.1).max()?;
    let limit = job.limit;
    if !limit.is_unlimited()
        && longest.saturating_mul(4) < limit.secs()
        && limit.secs() - longest >= TIME_SECS
        && !ran_out(JobState::Timeout)
    {
        let asked = lasted(limit.secs());
        over.push(format!("{} (asks for {asked})", lasted(longest)));
    }
    // A name alone does not establish that the same program and arguments
    // held the same CPU and GPU shape. Unknown counters are not zero use.
    let comparable = before
        .iter()
        .copied()
        .filter(|r| {
            r.state == JobState::Completed
                && r.elapsed(Time(0)) >= BRIEF
                && job.spec.script.is_some()
                && job.spec.script == r.spec.script
                && job.spec.argv == r.spec.argv
                && job.spec.res.gres == r.spec.res.gres
                && job.spec.res.cpus_per_task == r.spec.res.cpus_per_task
                && job.spec.res.ntasks == r.spec.res.ntasks
        })
        .collect::<Vec<_>>();
    if comparable.len() == done.len() {
        let cpu = comparable
            .iter()
            .map(|run| {
                let ms = run.elapsed(Time(0)).0 as u64;
                let spent = run.usage.user_us.checked_add(run.usage.sys_us)?;
                (spent > 0).then(|| spent.div_ceil(ms))
            })
            .collect::<Option<Vec<_>>>();
        let cpus = job
            .spec
            .res
            .ntasks
            .unwrap_or(1)
            .saturating_mul(job.spec.res.cpus_per_task.unwrap_or(1));
        if let Some(busy) = cpu.and_then(|runs| runs.into_iter().max())
            && cpus >= 2
            && busy < u64::from(cpus) * 500
        {
            over.push(format!(
                "{}.{:03} busy CPUs on average (asks for {cpus})",
                busy / 1000,
                busy % 1000
            ));
        }
        let gpu = job.spec.res.gres.iter().any(|g| g.kind == "gpu");
        if gpu
            && comparable
                .iter()
                .all(|r| r.usage.gpu_mem_mb > 0 && r.usage.gpu_us > 0)
        {
            let vram = comparable.iter().map(|r| r.usage.gpu_mem_mb).max()?;
            let fraction = comparable
                .iter()
                .map(|r| r.usage.gpu_us.div_ceil(r.elapsed(Time(0)).0 as u64))
                .max()?;
            if fraction < 250 {
                over.push(format!(
                    "{vram} MiB of GPU memory and {}% of one GPU's time",
                    fraction.div_ceil(10)
                ));
            }
        }
    }
    if over.is_empty() {
        return None;
    }
    let count = done.len();
    let name = text::safe(&job.spec.name);
    let over = over.join(" and ");
    Some(format!(
        "the last {count} runs of \"{name}\" used at most {over}"
    ))
}
