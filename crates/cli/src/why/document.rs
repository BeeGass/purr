//! A report for a program: the object of `--json`, which agent mode writes on one line.

use purr_core::job::{Job, Reason};
use purr_core::sched::Change;
use purr_core::spec::MemReq;

use super::{Report, World};
use crate::json::Json;
use crate::text;

impl World<'_> {
    pub(super) fn json(&self, j: &mut Json, r: &Report) {
        j.raw("job_id", r.job);
        j.str("label", &r.label);
        j.str("name", &r.name);
        j.str("user", &r.user);
        j.str("state", r.state);
        j.str("outcome", r.over.as_deref().unwrap_or(""));
        j.str("advice", r.advice.as_deref().unwrap_or(""));
        j.strs("holds", &r.holds);
        match r.begin {
            Some(t) => j.raw("begin", t.secs()),
            None => j.raw("begin", "null"),
        }
        let (name, next) = match &r.reservation {
            Some((name, next)) => (name.as_str(), *next),
            None => ("", None),
        };
        j.str("reservation", name);
        match next.filter(|(from, _)| *from > self.facts.view.now) {
            Some((from, _)) => j.raw("reservation_begins", from.secs()),
            None => j.raw("reservation_begins", "null"),
        }
        j.arr("kept_away_by", |j| {
            for kept in &r.kept {
                j.obj("", |j| {
                    j.str("reservation", &kept.name);
                    j.str("nodes", &kept.nodes);
                    j.raw("from", kept.from.secs());
                    j.raw("until", kept.until.secs());
                });
            }
        });
        if let Some(asked) = self.job(r.job).and_then(|job| job.uncut) {
            j.raw("time_limit_cut_from_minutes", asked.secs() / 60);
        }
        j.str("dependencies_needed", if r.any { "any" } else { "all" });
        j.arr("dependencies", |j| {
            for need in &r.needs {
                j.obj("", |j| {
                    j.str("type", need.kind);
                    j.str("job", &need.on);
                    j.str("state", &need.state);
                    j.raw("failed", need.failed);
                });
            }
        });
        let job = self.job(r.job);
        j.arr("partitions", |j| {
            for e in &r.parts {
                j.obj("", |j| {
                    j.str("partition", self.partition(e.part));
                    let blocked = e.blocked.map(Reason::name);
                    j.str("blocked", blocked.unwrap_or(""));
                    if e.blocked == Some(Reason::ReqNodeNotAvail) {
                        j.arr("nodes_out_of_service", |j| {
                            for missing in self.missing(e) {
                                j.obj("", |j| {
                                    j.str("nodes", &text::node_list(&missing.nodes));
                                    j.str("state", missing.state);
                                    j.str("reason", missing.reason);
                                });
                            }
                        });
                    }
                    j.raw("guest", e.guest);
                    j.raw("jobs_ahead", e.ahead);
                    if let Some((constraint, fit)) = job.and_then(|job| self.allowed(job, e.part)) {
                        j.str("constraint", &constraint);
                        j.strs("allowed_nodes", fit);
                    }
                    match e.start.as_ref() {
                        Some(start) => j.raw("expected_start", start.0.secs()),
                        None => j.raw("expected_start", "null"),
                    }
                    let nodes = e.start.iter().flat_map(|start| self.nodes(&start.1));
                    j.strs("nodes", nodes);
                    j.arr("after_jobs", |j| {
                        for id in &e.after {
                            j.raw("", id);
                        }
                    });
                    j.arr("changes", |j| {
                        for change in &e.changes {
                            let Some(job) = job else { break };
                            let Some(words) = self.change(job, *change) else {
                                continue;
                            };
                            let (what, most) = measure(job, *change);
                            j.obj("", |j| {
                                j.str("change", &what);
                                j.raw("at_most", most);
                                j.str("text", &words);
                            });
                        }
                    });
                });
            }
        });
    }
}

/// What a change is about and the most it allows, for `--json`.
fn measure(job: &Job, change: Change) -> (String, u64) {
    let (what, most) = match change {
        Change::Limit(limit) => ("time_limit_minutes", limit.secs().unsigned_abs() / 60),
        Change::Memory(MemReq::PerNode(m)) => ("memory_mb_per_node", m),
        Change::Memory(MemReq::PerCpu(m)) => ("memory_mb_per_cpu", m),
        Change::Memory(MemReq::PerGpu(m)) => ("memory_mb_per_gpu", m),
        Change::Memory(MemReq::WholeNode) => ("memory_mb_per_node", 0),
        Change::CpusPerTask(n) => ("cpus_per_task", n.into()),
        Change::Tasks(n) => ("tasks", n.into()),
        Change::Nodes(n) => ("nodes", n.into()),
        Change::Gres(at, n) => {
            let kind = job.spec.res.gres.get(usize::from(at)).map(|g| &g.kind);
            let kind = kind.map_or_else(String::new, |k| format!("gres/{k}"));
            return (kind, n.into());
        }
        Change::Shared => ("shared_node", 1),
    };
    (what.to_owned(), most)
}
