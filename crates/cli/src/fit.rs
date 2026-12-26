//! `purr fit`: what jobs asked for against what they used, from the history.

use std::collections::BTreeMap;
use std::fmt::Write;
use std::sync::Arc;

use purr_conf::grammar;
use purr_core::job::{Job, JobState};
use purr_core::time::{Span, Time};
use purr_core::view::{ClusterView, HistoryFilter, JobsView};

use crate::agent;
use crate::args::{self, Args};
use crate::ctl::{Controller, CtlError};
use crate::facts::People;
use crate::json::Json;
use crate::{Stop, text};

const OPTIONS: &str = "start=S user=u all:a json? help:h version:V";

const HELP: &str = "\
Usage: purr fit [-S start] [-u user | -a] [--json]

Shows what jobs asked for and what they used, so that the next run of the same work can ask
for less: good values for -c, --mem, --gres and -t. One line for each user and job name: what
the latest such job asked for, then what the jobs used, at the 95th percentile and at the
most. CPUs are those kept busy on average over a run; GPU time is the part of the run in which
the GPUs computed. Jobs that ran for less than a minute, and jobs that failed, are not counted;
a note says how many ran out of memory or time. The lines are sorted by what was held and left
unused, times how long, in cluster-hours: 1 is the whole cluster for one hour.

  -S, --start=time   jobs since then (default: now-7days)
  -u, --user=name    jobs of this user (default: yourself)
  -a, --all          jobs of everybody
      --json         JSON
";

/// Runs shorter than this say little about what a program needs.
const BRIEF: Span = Span::from_secs(60);

/// One finished run: what it held and what it used.
#[derive(Clone, Copy, Debug, Default)]
struct Run {
    cpus: (f64, f64),
    /// On its largest node, in MB.
    mem: (f64, f64),
    /// On its largest node, in MB, where it held GPUs.
    gpu_mem: Option<(f64, f64)>,
    /// GPUs held, shares counting as parts, and the percentage of the time they computed.
    gpus: Option<(f64, f64)>,
    /// The time limit in seconds, if any, and how long it ran.
    time: (Option<f64>, f64),
    /// Cluster-hours held and not used.
    unused: f64,
}

/// What the cluster has in all, to weigh one kind of resource against another.
struct Totals {
    cpus: f64,
    mem_mb: f64,
    gpus: f64,
}

/// The runs of one user under one name.
#[derive(Default)]
struct Group {
    runs: Vec<Run>,
    /// When the run whose requests are shown was submitted.
    latest: Time,
    asked: Run,
    out_of_memory: u32,
    out_of_time: u32,
}

/// The card memory of a device of a node, and the node's GPUs in cards.
fn card(cluster: &ClusterView, node: u32, device: usize) -> (f64, f64) {
    let Some(view) = cluster.nodes.iter().find(|n| n.node.0 == node) else {
        return (0.0, 1.0);
    };
    let found = view.hardware.as_ref().map_or(&[][..], |h| &h.gpus[..]);
    let Some(config) = view.config.devices.get(device) else {
        return (0.0, 1.0);
    };
    let position = view.config.devices[..device]
        .iter()
        .filter(|d| d.kind == "gpu")
        .count();
    let gpu = match &config.file {
        Some(file) => found.iter().find(|g| g.file == *file),
        None => found.get(position),
    };
    let mem = gpu.map_or(0, |g| g.mem_mb);
    (mem as f64, f64::from(config.units.max(1)))
}

/// What a job that ran held and used; `None` if it does not count.
fn measure(job: &Job, view: &JobsView, cluster: &ClusterView, totals: &Totals) -> Option<Run> {
    let counted = matches!(
        job.state,
        JobState::Completed | JobState::Timeout | JobState::Cancelled
    );
    let alloc = job.alloc.as_ref().filter(|_| counted)?;
    let ran = job.elapsed(view.now);
    if job.start.is_none() || ran < BRIEF {
        return None;
    }
    let seconds = ran.secs() as f64;
    let usage = job.usage;
    let cpus = f64::from(alloc.cpus());
    let busy = (usage.user_us + usage.sys_us) as f64 / 1e6 / seconds;
    let mem = alloc.nodes.iter().map(|n| n.mem_mb).max().unwrap_or(0) as f64;
    let used = usage.max_rss_kb as f64 / 1024.0;
    // Cards held and their memory, on the node that holds the most of them.
    let (mut gpus, mut gpu_mem) = (0.0, 0.0_f64);
    for node in &alloc.nodes {
        let mut here = 0.0;
        for held in &node.devices {
            let (mb, units) = card(cluster, node.node.0, usize::from(held.device));
            let kind = view.names.gres.get(usize::from(held.kind.0));
            let part = if kind.is_some_and(|k| k != "gpu") {
                f64::from(held.units) / units
            } else {
                1.0
            };
            gpus += part;
            here += part * mb;
        }
        gpu_mem = gpu_mem.max(here);
    }
    let gpu_busy = (gpus > 0.0).then(|| {
        let cards: usize = alloc.nodes.iter().map(|n| n.devices.len()).sum();
        usage.gpu_us as f64 / 1e4 / seconds / cards as f64
    });
    let limit = (!job.limit.is_unlimited()).then(|| job.limit.secs() as f64);
    let share = |asked: f64, used: f64, total: f64| {
        if total > 0.0 {
            (asked - used).max(0.0) / total
        } else {
            0.0
        }
    };
    let idle = share(gpus, gpus * gpu_busy.unwrap_or(0.0) / 100.0, totals.gpus);
    let unused = share(cpus, busy, totals.cpus)
        .max(share(
            mem * alloc.nodes.len() as f64,
            used * alloc.nodes.len() as f64,
            totals.mem_mb,
        ))
        .max(idle);
    Some(Run {
        cpus: (cpus, busy),
        mem: (mem, used),
        gpu_mem: (gpus > 0.0).then_some((gpu_mem, usage.gpu_mem_mb as f64)),
        gpus: gpu_busy.map(|busy| (gpus, busy)),
        time: (limit, seconds),
        unused: unused * seconds / 3600.0,
    })
}

/// The 95th percentile and the highest of the values.
fn typical_and_most(values: impl Iterator<Item = f64>) -> (f64, f64) {
    let mut values: Vec<f64> = values.collect();
    values.sort_by(f64::total_cmp);
    let rank = (values.len() * 95).div_ceil(100);
    let typical = values.get(rank.saturating_sub(1));
    let most = values.last();
    (
        typical.copied().unwrap_or(0.0),
        most.copied().unwrap_or(0.0),
    )
}

/// One line of the report.
struct Line {
    user: Arc<str>,
    name: String,
    jobs: usize,
    out_of_memory: u32,
    out_of_time: u32,
    asked: Run,
    cpus: (f64, f64),
    mem: (f64, f64),
    gpu_mem: (f64, f64),
    gpu_busy: (f64, f64),
    time: (f64, f64),
    unused: f64,
}

/// The report, most wasteful first.
fn lines(view: &JobsView, cluster: &ClusterView, people: &People) -> Vec<Line> {
    let totals = Totals {
        cpus: cluster
            .nodes
            .iter()
            .map(|n| f64::from(n.config.cpus()))
            .sum(),
        mem_mb: cluster.nodes.iter().map(|n| n.config.mem_mb as f64).sum(),
        gpus: cluster
            .nodes
            .iter()
            .flat_map(|n| &n.config.devices)
            .filter(|d| d.kind == "gpu")
            .count() as f64,
    };
    let mut groups: BTreeMap<(u32, &str), Group> = BTreeMap::new();
    for job in &view.jobs {
        let key = (job.spec.cred.uid, job.spec.name.as_str());
        match job.state {
            JobState::OutOfMemory => groups.entry(key).or_default().out_of_memory += 1,
            JobState::Timeout => groups.entry(key).or_default().out_of_time += 1,
            _ => {}
        }
        let Some(run) = measure(job, view, cluster, &totals) else {
            continue;
        };
        let group = groups.entry(key).or_default();
        if job.submit >= group.latest {
            (group.latest, group.asked) = (job.submit, run);
        }
        group.runs.push(run);
    }
    let each = groups.into_iter().filter(|(_, g)| !g.runs.is_empty());
    let mut lines: Vec<Line> = each
        .map(|((uid, name), g)| {
            let of = |pick: fn(&Run) -> f64| typical_and_most(g.runs.iter().map(pick));
            Line {
                user: people.user(uid),
                name: name.to_owned(),
                jobs: g.runs.len(),
                out_of_memory: g.out_of_memory,
                out_of_time: g.out_of_time,
                asked: g.asked,
                cpus: of(|r| r.cpus.1),
                mem: of(|r| r.mem.1),
                gpu_mem: of(|r| r.gpu_mem.map_or(0.0, |m| m.1)),
                gpu_busy: of(|r| r.gpus.map_or(0.0, |g| g.1)),
                time: of(|r| r.time.1),
                unused: g.runs.iter().map(|r| r.unused).sum(),
            }
        })
        .collect();
    lines.sort_by(|a, b| b.unused.total_cmp(&a.unused));
    lines
}

fn render(lines: &[Line]) -> String {
    let mem = |mb: f64| text::mem(mb.round() as u64);
    let lasted = |s: f64| text::long_duration(s.round() as i64);
    let mut rows = vec![
        [
            "USER",
            "NAME",
            "JOBS",
            "CPUS",
            "MEMORY",
            "GPU MEMORY",
            "GPU TIME",
            "TIME LIMIT",
            "UNUSED",
            "",
        ]
        .map(str::to_owned),
    ];
    rows.push(
        [
            "",
            "",
            "",
            "asked/95%/most",
            "asked/95%/most",
            "asked/95%/most",
            "gpus/95%/most",
            "asked/95%/most",
            "cluster-h",
            "",
        ]
        .map(str::to_owned),
    );
    for l in lines {
        let gpu_mem = l.asked.gpu_mem.map_or("-".to_owned(), |(asked, _)| {
            format!("{}/{}/{}", mem(asked), mem(l.gpu_mem.0), mem(l.gpu_mem.1))
        });
        let gpus = l.asked.gpus.map_or("-".to_owned(), |(asked, _)| {
            let asked = (asked * 100.0).round() / 100.0;
            format!("{asked}/{:.0}%/{:.0}%", l.gpu_busy.0, l.gpu_busy.1)
        });
        let limit = l.asked.time.0.map_or("UNLIMITED".to_owned(), lasted);
        let mut notes = Vec::new();
        if l.out_of_memory > 0 {
            notes.push(format!("{} out of memory", l.out_of_memory));
        }
        if l.out_of_time > 0 {
            notes.push(format!("{} out of time", l.out_of_time));
        }
        rows.push([
            l.user.to_string(),
            l.name.clone(),
            l.jobs.to_string(),
            format!("{}/{:.1}/{:.1}", l.asked.cpus.0, l.cpus.0, l.cpus.1),
            format!("{}/{}/{}", mem(l.asked.mem.0), mem(l.mem.0), mem(l.mem.1)),
            gpu_mem,
            gpus,
            format!("{limit}/{}/{}", lasted(l.time.0), lasted(l.time.1)),
            format!("{:.2}", l.unused),
            notes.join(", "),
        ]);
    }
    let width = |column: usize| rows.iter().map(|r| r[column].len()).max().unwrap_or(0);
    let widths: Vec<usize> = (0..10).map(width).collect();
    let mut out = String::new();
    for row in &rows {
        let mut line = String::new();
        for (cell, width) in row.iter().zip(&widths) {
            let _ = write!(line, "{cell:<width$}  ");
        }
        out.push_str(&text::safe(line.trim_end()));
        out.push('\n');
    }
    out
}

fn json(lines: &[Line], compact: bool) -> String {
    Json::shaped(compact, |j| {
        j.arr("jobs", |j| {
            for l in lines {
                j.obj("", |j| {
                    j.str("user", &l.user);
                    j.str("name", &l.name);
                    j.raw("jobs", l.jobs);
                    j.raw("out_of_memory", l.out_of_memory);
                    j.raw("out_of_time", l.out_of_time);
                    let mut figures = |key: &str, asked: Option<f64>, (typical, most)| {
                        j.obj(key, |j| {
                            match asked {
                                Some(asked) => j.raw("asked", format_args!("{asked:.2}")),
                                None => j.raw("asked", "null"),
                            }
                            j.raw("typical", format_args!("{typical:.2}"));
                            j.raw("most", format_args!("{most:.2}"));
                        });
                    };
                    figures("cpus", Some(l.asked.cpus.0), l.cpus);
                    figures("memory_mb", Some(l.asked.mem.0), l.mem);
                    figures("seconds", l.asked.time.0, l.time);
                    if let Some((asked, _)) = l.asked.gpu_mem {
                        figures("gpu_memory_mb", Some(asked), l.gpu_mem);
                    }
                    if let Some((asked, _)) = l.asked.gpus {
                        figures("gpu_busy_percent", Some(100.0), l.gpu_busy);
                        j.raw("gpus", format_args!("{asked:.2}"));
                    }
                    j.raw("unused_cluster_hours", format_args!("{:.3}", l.unused));
                });
            }
        });
    })
}

struct Options {
    uid: Option<u32>,
    since: Time,
    json: bool,
}

fn parse(args: Vec<String>, now: Time) -> Result<Options, Stop> {
    let args = Args::command("purr fit", OPTIONS, HELP, args, &[])?;
    let fail = |m: String| Stop::error("purr fit", m);
    if let Some(word) = args.operands.first() {
        return Err(fail(format!("unexpected argument: {word}")));
    }
    let start = args.get("start").unwrap_or("now-7days");
    let since = grammar::instant(start, now, true).map_err(|e| fail(e.to_string()))?;
    let uid = if args.has("all") {
        None
    } else if let Some(user) = args.get("user") {
        let uid = args::uid(user);
        Some(uid.ok_or_else(|| fail(format!("Invalid user id: {user}")))?)
    } else {
        Some(rustix::process::getuid().as_raw())
    };
    Ok(Options {
        uid,
        since,
        json: args.has("json"),
    })
}

fn ask(options: &Options) -> Result<(JobsView, ClusterView), CtlError> {
    let mut controller = Controller::connect()?;
    let filter = HistoryFilter {
        uids: options.uid.into_iter().collect(),
        since: Some(options.since),
        ..HistoryFilter::default()
    };
    Ok((controller.history(filter)?, controller.cluster()?))
}

/// Runs the command and returns its exit status.
pub fn run(args: Vec<String>) -> i32 {
    let options = match parse(args, text::now()) {
        Ok(options) => options,
        Err(stop) => return stop.report(),
    };
    if options.json {
        agent::as_slurm();
    }
    let compact = agent::on() && !options.json;
    match ask(&options) {
        Ok((view, cluster)) => {
            let lines = lines(&view, &cluster, &People::default());
            if options.json || compact {
                crate::emit(&json(&lines, compact));
            } else if lines.is_empty() {
                crate::emit("No finished jobs of a minute or more since then.\n");
            } else {
                crate::emit(&render(&lines));
            }
            0
        }
        Err(why) => {
            crate::complain!("purr fit", "{why}");
            1
        }
    }
}

#[cfg(test)]
mod tests;
