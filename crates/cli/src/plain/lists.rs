//! `purr queue` and `purr history`: what runs and waits, and what has run.

use std::cmp::Reverse;
use std::fmt::Write as _;
use std::sync::Arc;

use purr_conf::grammar;
use purr_core::job::{Job, JobState, Reason};
use purr_core::spec::MemReq;
use purr_core::time::{Span, Time};
use purr_core::view::{HistoryFilter, JobFilter, JobsView, ME};

use super::{cluster, failed};
use crate::args::Args;
use crate::facts::{self, Facts, People, Row};
use crate::text::{self, TimeStyle};
use crate::{Stop, agent, sacct, squeue, table};

/// Generic resources as they are asked for: `gpu:1`, `shard:24`.
fn gpus(facts: &Facts<'_>, job: &Job) -> String {
    let held = facts.requested(job).gres;
    let each = held.iter().filter_map(|(name, n)| {
        let name = name.strip_prefix("gres/")?;
        // Counted again under the name of the model.
        (!name.contains(':')).then(|| format!("{name}:{n}"))
    });
    each.collect::<Vec<_>>().join(",")
}

fn limit(job: &Job) -> String {
    if job.limit.is_unlimited() {
        "none".to_owned()
    } else {
        text::typed_duration(job.limit)
    }
}

/// True if one of the jobs is somebody else's, so that it has to be said whose each one is.
fn mixed<'a>(view: &JobsView, mut jobs: impl Iterator<Item = &'a Job>) -> bool {
    jobs.any(|job| job.spec.cred.uid != view.me)
}

/// Lays out rows; the second column is the name, which says whose the job is if that is not
/// clear.
fn listing(
    head: &[&str],
    rows: Vec<(Arc<str>, Vec<String>)>,
    whose: bool,
    right: &[&str],
) -> String {
    let mut head: Vec<&str> = head.to_vec();
    // GUARDRAIL-ALLOW(DA-RS-UNTRUSTED-PREALLOC): owner=ALLOC-AUDIT reason=bounded by already-materialized rows.len() + 1
    let mut all = Vec::with_capacity(rows.len() + 1);
    if whose {
        head.insert(1, "USER");
    }
    all.push(head.iter().map(|h| (*h).to_owned()).collect());
    for (user, mut row) in rows {
        if whose {
            row.insert(1, user.to_string());
        }
        all.push(row);
    }
    let right: Vec<usize> = (0..head.len())
        .filter(|i| right.contains(&head[*i]))
        .collect();
    table::fitted(&all, &right)
}

// --- queue ------------------------------------------------------------------------------

const QUEUE: &str = "\
Usage: purr queue [--me] [-M cluster] [--json]

What runs, and below it what waits, in the order of its turn. The last column says where a job
runs, or what it waits for and within what time it starts, if nobody submits anything more
important and every job takes as long as it may:

  (Resources)    what it needs is in use, often a GPU
  (Priority)     other jobs that wait are before it
  (Dependency)   another job has to end first
  (JobHeldUser)  somebody holds it back; scontrol release JOB lets it go

All of this is normal: do not submit a waiting job again. purr why JOB says more about one.

      --me    only your own jobs
      --json  as squeue --json has it
";

/// Where a job stands: what runs first, then what waits for its turn, what waits for something
/// else, and what is held.
fn standing(job: &Job) -> (u8, i64, u32) {
    let id = job.id.0;
    match job.start {
        Some(start) if job.holds_resources() => (0, start.0, id),
        _ if job.hold.is_some() => (3, 0, id),
        _ if matches!(
            job.reason,
            Reason::Dependency | Reason::DependencyNeverSatisfied | Reason::BeginTime
        ) =>
        {
            (2, 0, id)
        }
        _ => (1, -i64::from(facts::priority(job)), id),
    }
}

/// `n1`, or `(Resources) within 2h5m`.
fn place(facts: &Facts<'_>, row: &Row<'_>) -> String {
    let job = row.job;
    if job.holds_resources() {
        return facts.node_list(job);
    }
    let reasons = row.folded.as_ref().map(|folded| folded.1.join(","));
    let mut said = format!("({})", reasons.as_deref().unwrap_or(facts::reason(job)));
    let now = facts.view.now;
    if let Some(start) = facts.start(job).filter(|start| *start > now) {
        let minutes = (start - now).secs().unsigned_abs().div_ceil(60);
        let within = text::typed_duration(Span::from_mins(minutes.max(1) as i64));
        let _ = write!(said, " within {within}");
    }
    said
}

pub(super) fn render_queue(facts: &Facts<'_>) -> String {
    let there = |job: &&Arc<Job>| !job.state.is_final() || job.ending.is_some();
    let mut rows = facts::rows(facts.view.jobs.iter().filter(there), true);
    if rows.is_empty() {
        return "Nothing runs and nothing waits.\n".to_owned();
    }
    rows.sort_by_key(|row| standing(row.job));
    let whose = mixed(facts.view, rows.iter().map(|row| row.job));
    let line = |row: &Row<'_>| {
        let job = row.job;
        let elapsed = job.start.map_or_else(
            || "-".to_owned(),
            |_| text::short_duration(job.elapsed(facts.view.now).secs()),
        );
        let user = facts.user(job.spec.cred.uid);
        let cells = vec![
            facts.id_text(row, 40),
            job.spec.name.clone(),
            facts::state(job).0.to_owned(),
            elapsed,
            limit(job),
            facts.cpus(job).to_string(),
            text::mem(facts.requested(job).mem_mb),
            gpus(facts, job),
            place(facts, row),
        ];
        (user, cells)
    };
    let head = [
        "JOB", "NAME", "STATE", "TIME", "LIMIT", "CPUS", "MEMORY", "GPU", "WHERE",
    ];
    let right = ["JOB", "TIME", "LIMIT", "CPUS", "MEMORY"];
    listing(&head, rows.iter().map(line).collect(), whose, &right)
}

/// `purr queue`.
#[must_use]
pub fn queue(args: Vec<String>) -> i32 {
    const CMD: &str = "purr queue";
    let options = "clusters=M help:h json? me: version:V";
    let read = Args::command(CMD, options, QUEUE, args, &[]);
    let read = read.and_then(|args| nothing_else(CMD, args));
    let args = match read {
        Ok(args) => args,
        Err(stop) => return stop.report(),
    };
    if args.has("json") || agent::on() {
        let mut line: Vec<String> = Vec::new();
        line.extend(args.has("json").then(|| "--json".to_owned()));
        line.extend(args.has("me").then(|| "--me".to_owned()));
        line.extend(args.get("clusters").map(|c| format!("--clusters={c}")));
        return squeue::run(line);
    }
    let home = match cluster(CMD, &args) {
        Ok(home) => home,
        Err(status) => return status,
    };
    let filter = JobFilter {
        uids: args.has("me").then_some(ME).into_iter().collect(),
        brief: true,
        ..JobFilter::default()
    };
    let answer = home
        .connect()
        .and_then(|mut ctl| Ok((ctl.jobs(filter)?, ctl.config()?)));
    match answer {
        Ok((view, config)) => {
            let facts = Facts {
                view: &view,
                config: Some(&config),
                people: &People::default(),
            };
            crate::emit(&render_queue(&facts));
            0
        }
        Err(why) => failed(CMD, why),
    }
}

fn nothing_else(cmd: &str, args: Args) -> Result<Args, Stop> {
    match args.operands.first() {
        Some(word) => Err(Stop::error(
            cmd,
            format_args!("What is \"{word}\"? See {cmd} --help"),
        )),
        None => Ok(args),
    }
}

// --- history ----------------------------------------------------------------------------

const HISTORY: &str = "\
Usage: purr history [-n count] [--name text] [--failed] [-S time] [-a] [-M cluster] [--json]

Your jobs that have ended, the latest at the bottom.

  -n, --count=N     so many (default: 20)
      --name=TEXT   with this in their name, in upper or lower case
      --failed      that went wrong by themselves, not those that were cancelled
  -S, --since=TIME  that ended since then (default: now-7days)
  -a, --all         those of everybody
      --json        as sacct --json has it

MEMORY is the most that a job used, of what it had. purr why JOB says what would have helped one
that ran out of time or memory, and purr logs JOB what it printed.
";

/// What the options of `purr history` ask for.
#[derive(Debug, PartialEq)]
pub(super) struct Wanted {
    pub(super) count: usize,
    /// In lower case.
    pub(super) name: Option<Vec<String>>,
    pub(super) failed: bool,
    pub(super) since: Time,
}

pub(super) fn wanted(args: &Args, now: Time) -> Result<Wanted, String> {
    let count = args.get("count").unwrap_or("20");
    let since = args.get("since").unwrap_or("now-7days");
    Ok(Wanted {
        count: count
            .parse()
            .map_err(|_| format!("--count takes a number, not \"{count}\""))?,
        name: args
            .get("name")
            .map(|value| crate::glob::list(Some(&value.to_lowercase())))
            .transpose()?,
        failed: args.has("failed"),
        since: grammar::instant(since, now, true).map_err(|_| {
            format!("--since is written as in 2026-12-24 or now-2days, not as \"{since}\"")
        })?,
    })
}

/// The jobs to show, the latest last.
pub(super) fn chosen<'a>(view: &'a JobsView, wanted: &Wanted) -> Vec<&'a Job> {
    let broke = |job: &Job| {
        use JobState::{BootFail, Deadline, Failed, NodeFail, OutOfMemory, Preempted, Timeout};
        matches!(
            job.state,
            Failed | Timeout | OutOfMemory | NodeFail | BootFail | Preempted | Deadline
        )
    };
    let keep = |job: &&Job| {
        let called = |part: &String| {
            if crate::glob::magic(part) {
                crate::glob::matches(part, &job.spec.name, true)
            } else {
                job.spec.name.to_lowercase().contains(part)
            }
        };
        job.end.is_some()
            && job.ending.is_none()
            && (!wanted.failed || broke(job))
            && wanted
                .name
                .as_ref()
                .is_none_or(|names| names.iter().any(called))
    };
    let mut jobs: Vec<&Job> = view.jobs.iter().map(|j| &**j).filter(keep).collect();
    jobs.sort_by_key(|job| Reverse((job.end, job.id)));
    jobs.truncate(wanted.count);
    jobs.reverse();
    jobs
}

/// `17:05`, or with the date if that is not today's.
fn moment(at: Time, now: Time) -> String {
    let show = |format: &str| TimeStyle::Format(format.to_owned()).show(at, now);
    let day = |t: Time| TimeStyle::Format("%F".to_owned()).show(t, now);
    if day(at) == day(now) {
        show("%H:%M")
    } else {
        show("%e %b %H:%M").trim_start().to_owned()
    }
}

pub(super) fn render_history(facts: &Facts<'_>, jobs: &[&Job]) -> String {
    if jobs.is_empty() {
        return "There are no such jobs.\n".to_owned();
    }
    let whose = mixed(facts.view, jobs.iter().copied());
    let line = |job: &&Job| {
        let job = *job;
        let now = facts.view.now;
        // On the node where it had most, which is where it is measured.
        let had = job.alloc.iter().flat_map(|a| &a.nodes);
        let had = had.map(|n| n.mem_mb).max();
        let asked = match job.spec.res.mem {
            Some(MemReq::PerNode(mb)) => Some(mb),
            _ => had,
        };
        let used = job.usage.max_rss_kb.div_ceil(1024);
        let memory = match (used, had.or(asked)) {
            (_, None) => "-".to_owned(),
            (0, Some(had)) => format!("- of {}", text::mem(had)),
            (used, Some(had)) => format!("{} of {}", text::mem(used), text::mem(had)),
        };
        let exit = match job.exit {
            exit if exit.signal > 0 => grammar::signal_name(exit.signal.into())
                .map_or_else(|| exit.signal.to_string(), |name| format!("SIG{name}")),
            exit => exit.code.to_string(),
        };
        let ran = job.start.map_or_else(
            || "-".to_owned(),
            |_| text::short_duration(job.elapsed(now).secs()),
        );
        let cells = vec![
            facts.id_text(&Row { job, folded: None }, 0),
            job.spec.name.clone(),
            facts::state(job).0.to_owned(),
            job.end.map_or_else(String::new, |at| moment(at, now)),
            ran,
            limit(job),
            facts.cpus(job).to_string(),
            memory,
            gpus(facts, job),
            exit,
        ];
        (facts.user(job.spec.cred.uid), cells)
    };
    let head = [
        "JOB", "NAME", "STATE", "ENDED", "TIME", "LIMIT", "CPUS", "MEMORY", "GPU", "EXIT",
    ];
    let right = ["JOB", "ENDED", "TIME", "LIMIT", "CPUS", "MEMORY"];
    listing(&head, jobs.iter().map(line).collect(), whose, &right)
}

/// `purr history`.
#[must_use]
pub fn history(args: Vec<String>) -> i32 {
    const CMD: &str = "purr history";
    let options = "all:a clusters=M count=n failed: help:h json? name= since=S version:V";
    let read = Args::command(CMD, options, HISTORY, args, &[]);
    let read = read.and_then(|args| nothing_else(CMD, args));
    let read = read.and_then(|args| {
        let wanted = wanted(&args, text::now()).map_err(|why| Stop::error(CMD, why))?;
        Ok((args, wanted))
    });
    let (args, wanted) = match read {
        Ok(read) => read,
        Err(stop) => return stop.report(),
    };
    let home = match cluster(CMD, &args) {
        Ok(home) => home,
        Err(status) => return status,
    };
    let filter = HistoryFilter {
        uids: (!args.has("all")).then_some(ME).into_iter().collect(),
        since: Some(wanted.since),
        ..HistoryFilter::default()
    };
    let view = match home.connect().and_then(|mut ctl| ctl.history(filter)) {
        Ok(view) => view,
        Err(why) => return failed(CMD, why),
    };
    let jobs = chosen(&view, &wanted);
    if args.has("json") || agent::on() {
        let ids: Vec<String> = jobs.iter().map(|job| job.id.to_string()).collect();
        let mut line: Vec<String> = Vec::new();
        line.extend(args.has("json").then(|| "--json".to_owned()));
        line.extend(args.get("clusters").map(|c| format!("--clusters={c}")));
        line.push("--allusers".to_owned());
        // No list at all would mean every job of today.
        line.push(format!(
            "--jobs={}",
            if ids.is_empty() {
                "0".into()
            } else {
                ids.join(",")
            }
        ));
        return sacct::run(line);
    }
    let facts = Facts {
        view: &view,
        config: None,
        people: &People::default(),
    };
    crate::emit(&render_history(&facts, &jobs));
    0
}
