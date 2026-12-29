//! A few numbers about the cluster: what waits and runs, what was submitted, started and
//! finished since the export began, the nodes, and what the GPUs do.

use std::collections::BTreeMap;

use purr_core::cluster::NodeAdmin;
use purr_core::job::{Job, JobState};
use purr_core::time::Time;
use purr_core::view::ClusterView;

use super::json::{self, nanos, text};
use crate::json::Json;

/// What the events have counted since the export began.
#[derive(Clone, Debug, Default)]
pub(super) struct Counters {
    pub(super) submitted: u64,
    pub(super) started: u64,
    /// By final state.
    pub(super) finished: BTreeMap<&'static str, u64>,
    /// (observations, microseconds), keyed only by a fixed phase name.
    phases: BTreeMap<&'static str, (u64, u64)>,
    omitted: u64,
}

impl Counters {
    /// Called as histories are consumed, never when retrying a POST.
    pub(super) fn record(&mut self, trace: &purr_core::trace::Trace) {
        for item in &trace.intervals {
            let (n, us) = self.phases.entry(item.kind.name()).or_default();
            *n = n.saturating_add(1);
            *us = us.saturating_add(item.us);
        }
        self.omitted = self.omitted.saturating_add(u64::from(trace.omitted));
    }

    fn phase_counts(&self, j: &mut Json, times: &Times) {
        if !self.phases.is_empty() {
            for (i, key) in ["purr.phase.count", "purr.phase.duration_us"]
                .into_iter()
                .enumerate()
            {
                let points: Vec<_> = self
                    .phases
                    .iter()
                    .map(|(&name, &(n, us))| Point {
                        of: vec![("purr.phase", name.to_owned())],
                        value: if i == 0 { n } else { us },
                    })
                    .collect();
                count(j, key, times, &points);
            }
        }
        if self.omitted != 0 {
            count(j, "purr.phase.omitted", times, &[Point::all(self.omitted)]);
        }
    }
}

/// One value, with what it is about.
struct Point {
    of: Vec<(&'static str, String)>,
    value: u64,
}

impl Point {
    fn all(value: u64) -> Self {
        Self {
            of: Vec::new(),
            value,
        }
    }
}

struct Times {
    since: Time,
    now: Time,
}

fn points(j: &mut Json, times: &Times, points: &[Point], counted: bool) {
    j.arr("dataPoints", |j| {
        for point in points {
            j.obj("", |j| {
                if counted {
                    j.str("startTimeUnixNano", &nanos(times.since));
                }
                j.str("timeUnixNano", &nanos(times.now));
                j.str("asInt", &point.value.min(i64::MAX as u64).to_string());
                if !point.of.is_empty() {
                    j.arr("attributes", |j| {
                        for (key, value) in &point.of {
                            text(j, key, value);
                        }
                    });
                }
            });
        }
    });
}

/// A value as it is now.
fn gauge(j: &mut Json, name: &str, times: &Times, values: &[Point]) {
    j.obj("", |j| {
        j.str("name", name);
        j.obj("gauge", |j| points(j, times, values, false));
    });
}

/// A count that only grows.
fn count(j: &mut Json, name: &str, times: &Times, values: &[Point]) {
    j.obj("", |j| {
        j.str("name", name);
        if name == "purr.phase.duration_us" {
            j.str("unit", "us");
        }
        j.obj("sum", |j| {
            // Cumulative since the export began.
            j.raw("aggregationTemporality", 2);
            j.raw("isMonotonic", true);
            points(j, times, values, true);
        });
    });
}

fn jobs_in(jobs: &[std::sync::Arc<Job>], state: JobState) -> u64 {
    jobs.iter().filter(|j| j.state == state).count() as u64
}

/// The nodes and what they have: by state, CPUs and GPUs.
fn machines(j: &mut Json, times: &Times, cluster: &ClusterView) {
    let mut states: BTreeMap<&str, u64> = BTreeMap::new();
    let (mut cpus, mut busy_cpus, mut gpus, mut busy, mut memory) =
        (0, 0, 0, Vec::new(), Vec::new());
    for node in &cluster.nodes {
        let state = match node.status.admin {
            _ if !node.responding => "not_responding",
            NodeAdmin::Up => "up",
            NodeAdmin::Drain => "drained",
            NodeAdmin::Down => "down",
            NodeAdmin::Soak => "soak",
            NodeAdmin::Quarantine => "quarantine",
        };
        *states.entry(state).or_default() += 1;
        cpus += u64::from(node.config.cpus());
        busy_cpus += u64::from(node.alloc_cpus);
        gpus += node
            .config
            .devices
            .iter()
            .filter(|d| d.kind == "gpu")
            .count() as u64;
        let measured = node.gpus.iter().flat_map(|g| &g.devices).enumerate();
        for (index, state) in measured.filter_map(|(i, s)| Some((i, (*s)?))) {
            let of = || {
                vec![
                    ("purr.node", node.config.name.clone()),
                    ("purr.gpu", index.to_string()),
                ]
            };
            let percent = u64::from(state.owners) + u64::from(state.guests);
            busy.push(Point {
                of: of(),
                value: percent.min(100),
            });
            memory.push(Point {
                of: of(),
                value: state.used_mb,
            });
        }
    }
    let states: Vec<Point> = states
        .into_iter()
        .map(|(state, value)| Point {
            of: vec![("purr.node.state", state.to_owned())],
            value,
        })
        .collect();
    gauge(j, "purr.nodes", times, &states);
    gauge(j, "purr.cpus.total", times, &[Point::all(cpus)]);
    gauge(j, "purr.cpus.allocated", times, &[Point::all(busy_cpus)]);
    gauge(j, "purr.gpus.total", times, &[Point::all(gpus)]);
    if !busy.is_empty() {
        gauge(j, "purr.gpu.busy_percent", times, &busy);
        gauge(j, "purr.gpu.memory_used_mb", times, &memory);
    }
}

/// The document with all of them.
pub(super) fn document(
    name: &str,
    since: Time,
    now: Time,
    counters: &Counters,
    jobs: &[std::sync::Arc<Job>],
    cluster: &ClusterView,
) -> String {
    let times = Times { since, now };
    let finished: Vec<Point> = counters
        .finished
        .iter()
        .map(|(state, &value)| Point {
            of: vec![("purr.job.state", (*state).to_owned())],
            value,
        })
        .collect();
    Json::compact(|j| {
        j.arr("resourceMetrics", |j| {
            j.obj("", |j| {
                json::resource(j, name);
                j.arr("scopeMetrics", |j| {
                    j.obj("", |j| {
                        json::scope(j);
                        j.arr("metrics", |j| {
                            let pending = jobs_in(jobs, JobState::Pending);
                            let running = jobs_in(jobs, JobState::Running);
                            gauge(j, "purr.jobs.pending", &times, &[Point::all(pending)]);
                            gauge(j, "purr.jobs.running", &times, &[Point::all(running)]);
                            let submitted = [Point::all(counters.submitted)];
                            count(j, "purr.jobs.submitted", &times, &submitted);
                            let started = [Point::all(counters.started)];
                            count(j, "purr.jobs.started", &times, &started);
                            if !finished.is_empty() {
                                count(j, "purr.jobs.finished", &times, &finished);
                            }
                            counters.phase_counts(j, &times);
                            machines(j, &times, cluster);
                        });
                    });
                });
            });
        });
    })
}
