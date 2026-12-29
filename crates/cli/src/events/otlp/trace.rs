//! The life of an attempt at a job as a trace: a span for the whole and one for each of
//! waiting, starting, running and ending.

use purr_core::job::{Job, JobState};
use purr_core::outcome;
use purr_core::time::Time;
use purr_core::view::Names;

use super::json::{self, double, hash, int, nanos, text};
use crate::json::Json;
use crate::phases;

/// What is known of a job beside its record.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Seen {
    /// The last reason that it waited for.
    pub(super) waited_for: Option<&'static str>,
    /// When its end was ordered, and why.
    pub(super) ending: Option<(Time, &'static str)>,
}

/// Every measurement is a sibling. The local clocks of different
/// machines need not agree, and phases can overlap. Repeated operations
/// are distinct even with the same measured wall-clock millisecond.
fn measured(j: &mut Json, trace: &str, root: u64, job: &Job) {
    let Some(report) = &job.trace else { return };
    let standard =
        ["waiting", "starting", "running", "ending"].map(|s| hash(root, s.as_bytes()).max(1));
    let mut id = root;
    for item in &report.intervals {
        loop {
            id = id.wrapping_add(1).max(1);
            if id != root && !standard.contains(&id) {
                break;
            }
        }
        let (start, end) = item.nanos();
        j.obj("", |j| {
            j.str("traceId", trace);
            j.str("spanId", &format!("{id:016x}"));
            j.str("parentSpanId", &format!("{root:016x}"));
            j.str("name", item.kind.name());
            j.raw("kind", 1);
            j.str("startTimeUnixNano", &start.to_string());
            j.str("endTimeUnixNano", &end.to_string());
            j.arr("attributes", |j| {
                int(j, "purr.job.id", job.id.0);
                int(j, "purr.duration_us", item.us.min(i64::MAX as u64));
                if let Some(rank) = item.rank {
                    int(j, "purr.node.rank", rank);
                }
                if let Some(step) = item.step {
                    text(j, "purr.step", &phases::step(step));
                }
            });
            j.obj("status", |j| j.raw("code", if item.ok { 1 } else { 2 }));
        });
    }
}

struct Span<'a> {
    name: &'a str,
    from: Time,
    until: Time,
}

fn span(j: &mut Json, trace: &str, root: u64, span: &Span<'_>, rest: impl FnOnce(&mut Json)) {
    // The root has the id that the others name as their parent.
    let id = if span.name.starts_with("job ") {
        root
    } else {
        hash(root, span.name.as_bytes()).max(1)
    };
    j.obj("", |j| {
        j.str("traceId", trace);
        j.str("spanId", &format!("{id:016x}"));
        if id != root {
            j.str("parentSpanId", &format!("{root:016x}"));
        }
        j.str("name", span.name);
        j.raw("kind", 1);
        j.str("startTimeUnixNano", &nanos(span.from));
        j.str("endTimeUnixNano", &nanos(span.until.max(span.from)));
        rest(j);
    });
}

/// The attributes of the whole job: who and where, how it ended and what it used.
fn about(j: &mut Json, job: &Job, names: &Names, user: &str) {
    int(j, "purr.job.id", job.id.0);
    if let Some(trace) = &job.trace {
        int(j, "purr.trace.omitted", trace.omitted);
        for (key, value) in phases::attributes(job) {
            text(j, &format!("purr.provenance.{key}"), &value);
        }
    } else {
        text(j, "purr.job.name", &job.spec.name);
        text(j, "purr.user", user);
    }
    int(j, "purr.job.attempt", job.attempt);
    if let Some(array) = job.array {
        int(j, "purr.job.array_job_id", array.base.0);
        int(j, "purr.job.array_task_id", array.task);
    }
    let partition = job
        .parts
        .first()
        .and_then(|p| names.partitions.get(p.idx()));
    if let Some(partition) = partition {
        text(j, "purr.partition", partition);
    }
    if job.trace.is_none() {
        if let Some(scope) = &job.spec.scope {
            text(j, "purr.scope", scope);
        }
        for (name, value) in &job.spec.labels {
            let key = name.strip_prefix(outcome::PREFIX).map_or_else(
                || format!("purr.label.{name}"),
                |name| format!("purr.outcome.{name}"),
            );
            text(j, &key, value);
        }
    }
    text(j, "purr.job.state", job.state.name());
    if job.reason != purr_core::job::Reason::None {
        text(j, "purr.job.reason", job.reason.name());
    }
    int(j, "purr.job.exit_code", job.exit.code);
    int(j, "purr.job.signal", job.exit.signal);
    let Some(alloc) = &job.alloc else {
        return;
    };
    let nodes: Vec<&str> = alloc
        .nodes
        .iter()
        .filter_map(|n| names.nodes.get(n.node.idx()).map(String::as_str))
        .collect();
    text(j, "purr.nodes", &purr_core::hostlist::compress(&nodes));
    int(j, "purr.cpus", alloc.cpus());
    int(j, "purr.memory_mb", alloc.mem_mb());
    int(
        j,
        "purr.gpus",
        alloc.nodes.iter().map(|n| n.devices.len()).sum::<usize>(),
    );
    let used = job.usage;
    let seconds = |us: u64| us as f64 / 1e6;
    let cpu = used.user_us.saturating_add(used.sys_us);
    double(j, "purr.used.cpu_seconds", seconds(cpu));
    int(j, "purr.used.max_rss_mb", used.max_rss_kb / 1024);
    int(j, "purr.used.read_bytes", used.read_bytes);
    int(j, "purr.used.write_bytes", used.write_bytes);
    if used.gpu_us > 0 || used.gpu_mem_mb > 0 {
        double(j, "purr.used.gpu_seconds", seconds(used.gpu_us));
        int(j, "purr.used.gpu_memory_mb", used.gpu_mem_mb);
    }
}

/// Writes the spans of an attempt that is over into the list of a document. `now` stands in
/// for an end that is not known.
pub(super) fn spans(
    j: &mut Json,
    cluster: &str,
    job: &Job,
    names: &Names,
    user: &str,
    seen: Seen,
    now: Time,
) {
    let (trace, root) = phases::ids(cluster, job);
    let end = job.end.unwrap_or(now);
    let name = if job.trace.is_some() {
        format!("job {}", job.id)
    } else {
        format!("job {}", job.spec.name)
    };
    let whole = Span {
        name: &name,
        from: job.submit,
        until: end,
    };
    span(j, &trace, root, &whole, |j| {
        j.arr("attributes", |j| about(j, job, names, user));
        j.obj("status", |j| match job.state {
            JobState::Completed => j.raw("code", 1),
            JobState::Failed | JobState::Timeout | JobState::OutOfMemory | JobState::NodeFail => {
                j.raw("code", 2);
                let why = format!("{}: {}", job.state.name(), job.reason.name());
                j.str("message", &why);
            }
            JobState::Pending
            | JobState::Running
            | JobState::Suspended
            | JobState::Cancelled
            | JobState::Preempted
            | JobState::BootFail
            | JobState::Deadline => j.raw("code", 0),
        });
    });
    let started = job.start.filter(|_| job.alloc.is_some());
    let waiting = Span {
        name: "waiting",
        from: job.submit,
        until: started.unwrap_or(end),
    };
    span(j, &trace, root, &waiting, |j| {
        if let Some(reason) = seen.waited_for {
            j.arr("attributes", |j| text(j, "purr.job.reason", reason));
        }
    });
    measured(j, &trace, root, job);
    let Some(started) = started else {
        return;
    };
    // The script or the first step is what runs; before it, the node was being made ready.
    let running = job.steps.iter().map(|s| s.start).min();
    let running = running.filter(|at| *at >= started && *at <= end);
    if let Some(running) = running {
        let starting = Span {
            name: "starting",
            from: started,
            until: running,
        };
        span(j, &trace, root, &starting, |_| {});
    }
    let from = running.unwrap_or(started);
    let ordered = seen.ending.filter(|(at, _)| *at >= from && *at <= end);
    let running = Span {
        name: "running",
        from,
        until: ordered.map_or(end, |(at, _)| at),
    };
    span(j, &trace, root, &running, |_| {});
    if let Some((at, cause)) = ordered {
        let ending = Span {
            name: "ending",
            from: at,
            until: end,
        };
        span(j, &trace, root, &ending, |j| {
            j.arr("attributes", |j| text(j, "purr.job.cause", cause));
        });
    }
}

/// A whole document with the spans that `add` writes.
pub(super) fn document(cluster: &str, add: impl FnOnce(&mut Json)) -> String {
    Json::compact(|j| {
        j.arr("resourceSpans", |j| {
            j.obj("", |j| {
                json::resource(j, cluster);
                j.arr("scopeSpans", |j| {
                    j.obj("", |j| {
                        json::scope(j);
                        j.arr("spans", add);
                    });
                });
            });
        });
    })
}
