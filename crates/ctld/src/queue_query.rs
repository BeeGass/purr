//! Columnar queue projection for [`purr_core::view::Query::Queue`].
//!
//! Produces a compact [`QueueView`] with interned strings and flat scalar rows
//! while enforcing the same visibility rules, absent-node notes, planned start
//! times, and array throttles as [`crate::query::jobs`].

use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;
use std::sync::Arc;

use purr_core::ids::{JobId, PartIdx};
use purr_core::job::Job;
use purr_core::queue_view::{
    EMPTY_STR, MAX_PREALLOC_ROWS, QueueFilter, QueueNodeAlloc, QueueRow, QueueView, StringInterner,
};
use purr_core::spec::Per;
use purr_core::time::{Span, Time};

use crate::absent::Absent;
use crate::query::{Context, in_partition, in_scope, named};
use crate::sight::Viewer;

/// Splits a node name immediately before its trailing ASCII digits.
fn tail(name: &str) -> (&str, &str) {
    let digits = name.bytes().rev().take_while(u8::is_ascii_digit).count();
    name.split_at(name.len() - digits)
}

/// Compresses node names identically to `purr_cli::text::node_list`.
fn compress_nodes<'a>(names: &'a [String], scratch: &mut Vec<&'a str>, out: &mut String) {
    type Run<'a> = (&'a str, &'a str, u64);

    fn flush(out: &mut String, prefix: &str, runs: &mut Vec<Run<'_>>) {
        if runs.is_empty() {
            return;
        }
        if !out.is_empty() {
            out.push(',');
        }
        out.push_str(prefix);
        let single = runs.len() == 1 && runs[0].0 == runs[0].1;
        if !single {
            out.push('[');
        }
        for (i, (first, last, _)) in runs.drain(..).enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(first);
            if first != last {
                let ok = write!(out, "-{last}");
                debug_assert!(ok.is_ok());
            }
        }
        if !single {
            out.push(']');
        }
    }

    out.clear();
    if names.is_empty() {
        return;
    }
    scratch.clear();
    scratch.extend(names.iter().map(String::as_str));
    if scratch.len() > 1 {
        scratch.sort_by_key(|n| {
            let (prefix, digits) = tail(n);
            (prefix, digits.parse::<u64>().ok(), *n)
        });
        scratch.dedup();
    }

    let padded = |s: &str| s.len() > 1 && s.starts_with('0');
    let mut group = "";
    let mut runs: Vec<Run<'_>> = Vec::new();
    for &name in scratch.iter() {
        let (prefix, digits) = tail(name);
        let Ok(n) = digits.parse::<u64>() else {
            flush(out, group, &mut runs);
            if !out.is_empty() {
                out.push(',');
            }
            out.push_str(name);
            continue;
        };
        if prefix != group {
            flush(out, group, &mut runs);
            group = prefix;
        }
        match runs.last_mut() {
            Some((first, last, end))
                if *end + 1 == n
                    && (digits.len() == last.len() || (!padded(first) && !padded(digits))) =>
            {
                *last = digits;
                *end = n;
            }
            _ => runs.push((digits, digits, n)),
        }
    }
    flush(out, group, &mut runs);
}

/// Formats per-node GRES identically to `purr_cli::facts::gres_per(job, Per::Node)`.
fn format_gres_per_node(job: &Job, out: &mut String) {
    out.clear();
    let sockets = job
        .spec
        .res
        .socket_placement()
        .is_some_and(|s| s.gpu_sockets > 0);
    for g in &job.spec.res.gres {
        if g.per != Per::Node || (sockets && g.kind == "gpu") {
            continue;
        }
        if !out.is_empty() {
            out.push(',');
        }
        let ok = match &g.model {
            Some(model) => write!(out, "gres/{}:{model}:{}", g.kind, g.count),
            None => write!(out, "gres/{}:{}", g.kind, g.count),
        };
        debug_assert!(ok.is_ok());
    }
}

/// Computes derived requested counts identically to `purr_cli::facts::Facts::asked`.
fn asked_counts(job: &Job) -> (u32, u32, u32, u32, u32) {
    let res = &job.spec.res;
    let cpus_per_task = res.cpus_per_task.unwrap_or(1).max(1);
    let least = res.min_nodes.max(1);
    let each = res.ntasks_per_node.unwrap_or(1).max(1);
    let tasks = res
        .ntasks
        .unwrap_or_else(|| least.saturating_mul(each))
        .max(1);
    let nodes = match res.ntasks_per_node {
        Some(n) if n > 0 => least.max(tasks.div_ceil(n)),
        _ => least,
    };
    let gpu_cpus = res.gpu_cpus(u64::from(nodes), u64::from(tasks));
    let cpus = tasks
        .saturating_mul(cpus_per_task)
        .max(nodes)
        .max(nodes.saturating_mul(res.min_cpus()))
        .max(u32::try_from(gpu_cpus).unwrap_or(u32::MAX));
    let node_cpus = res
        .ntasks_per_node
        .unwrap_or(1)
        .max(1)
        .saturating_mul(cpus_per_task)
        .max(res.min_cpus())
        .max(u32::try_from(gpu_cpus.div_ceil(u64::from(nodes))).unwrap_or(u32::MAX));
    (nodes, tasks, cpus, node_cpus, cpus_per_task)
}

/// Resolves login names for guest callers from another cluster, matching `query::users`.
fn guest_users(rows: &[QueueRow], viewer: &Viewer) -> Vec<(u32, String)> {
    if !viewer.guest {
        return Vec::new();
    }
    let uids: BTreeSet<u32> = rows.iter().map(|row| row.uid).collect();
    uids.into_iter()
        .filter_map(|uid| Some((uid, purr_sys::user::by_uid(uid)?.name)))
        .collect()
}

/// Answers `Query::Queue` from `candidates`, ordered by increasing job id.
pub(crate) fn queue<'a>(
    cx: &Context,
    candidates: impl Iterator<Item = &'a Arc<Job>>,
    f: &QueueFilter,
    viewer: &Viewer,
) -> QueueView {
    let named_by_id = !f.jobs.is_empty();
    let mut exists = vec![false; f.jobs.len()];
    let cap = if named_by_id {
        f.jobs.len()
    } else {
        candidates.size_hint().0
    }
    .min(MAX_PREALLOC_ROWS);

    let planned_map: HashMap<JobId, Time> = if cx.planned.is_empty() {
        HashMap::new()
    } else {
        cx.planned.iter().copied().collect()
    };
    let throttle_map: HashMap<JobId, u32> = if cx.throttles.is_empty() {
        HashMap::new()
    } else {
        cx.throttles.iter().copied().collect()
    };

    let mut rows = Vec::with_capacity(cap.min(MAX_PREALLOC_ROWS));
    let mut parts = Vec::new();
    let mut allocs = Vec::with_capacity(cap.min(MAX_PREALLOC_ROWS));
    let mut interner = StringInterner::with_capacity((cap / 8).clamp(16, 4096));
    let mut absent = Absent::new(cx.now, &cx.nodes, &cx.layout.names.nodes);
    let mut node_scratch = Vec::new();
    let mut text_scratch = String::new();
    let mut has_planned = false;

    for job in candidates {
        if !viewer.sees(job, named_by_id) {
            continue;
        }
        if !f.jobs.is_empty() {
            let mut selected = false;
            for (sel, seen) in f.jobs.iter().zip(&mut exists) {
                if named(job, sel) {
                    (*seen, selected) = (true, true);
                }
            }
            if !selected {
                continue;
            }
        }
        if !(f.uids.is_empty() || f.uids.contains(&job.spec.cred.uid))
            || !(f.states.is_empty() || f.states.contains(&job.state))
            || !(f.names.is_empty() || f.names.contains(&job.spec.name))
            || !in_partition(job, &f.partitions, &cx.layout.names)
            || !in_scope(job, f.scope.as_deref())
        {
            continue;
        }

        let spec = &*job.spec;
        let (asked_nodes, asked_tasks, asked_cpus, asked_node_cpus, asked_cpus_per_task) =
            asked_counts(job);
        let planned_start = if planned_map.is_empty() {
            None
        } else {
            planned_map.get(&job.id).copied()
        };
        if planned_start.is_some() {
            has_planned = true;
        }
        let (array_base, array_task, array_throttle) = match job.array {
            Some(array) => {
                let throttle = if throttle_map.is_empty() {
                    0
                } else {
                    throttle_map.get(&array.base).copied().unwrap_or(0)
                };
                (array.base, array.task, throttle)
            }
            None => (JobId(0), 0, 0),
        };
        let (part_inline, part_start, part_len) = match job.parts.as_slice() {
            [] => (PartIdx(0), 0, 0),
            [one] => (*one, 0, 1),
            many => {
                let start = u32::try_from(parts.len()).unwrap_or(0);
                let len = u16::try_from(many.len()).unwrap_or(u16::MAX);
                if u32::try_from(parts.len().saturating_add(usize::from(len))).is_ok() {
                    parts.extend(many.iter().take(usize::from(len)).copied());
                    (PartIdx(0), start, len)
                } else {
                    (PartIdx(0), 0, 0)
                }
            }
        };
        let (alloc_start, alloc_len) = if let Some(alloc) = &job.alloc {
            let start = u32::try_from(allocs.len()).ok();
            let len = u32::try_from(alloc.nodes.len()).ok();
            match (start, len) {
                (Some(s), Some(l))
                    if u32::try_from(allocs.len().saturating_add(alloc.nodes.len())).is_ok() =>
                {
                    allocs.extend(alloc.nodes.iter().map(|n| QueueNodeAlloc {
                        node: n.node,
                        cpus: n.cpus,
                        tasks: n.tasks,
                        mem_mb: n.mem_mb,
                    }));
                    (s, l)
                }
                _ => (0, 0),
            }
        } else {
            (0, 0)
        };

        let note_override = absent.note(job);
        let note = interner.intern_opt(note_override.as_deref().or(job.note.as_deref()));

        let gres = if spec.res.gres.is_empty() {
            EMPTY_STR
        } else {
            format_gres_per_node(job, &mut text_scratch);
            interner.intern(&text_scratch)
        };
        let req_nodelist = if spec.res.nodelist.is_empty() {
            EMPTY_STR
        } else {
            compress_nodes(&spec.res.nodelist, &mut node_scratch, &mut text_scratch);
            interner.intern(&text_scratch)
        };
        let exclude = if spec.res.exclude.is_empty() {
            EMPTY_STR
        } else {
            compress_nodes(&spec.res.exclude, &mut node_scratch, &mut text_scratch);
            interner.intern(&text_scratch)
        };
        let features = match &spec.res.constraint {
            Some(constraint) => {
                text_scratch.clear();
                let ok = write!(text_scratch, "{constraint}");
                debug_assert!(ok.is_ok());
                interner.intern(&text_scratch)
            }
            None => EMPTY_STR,
        };

        let flags = QueueRow::flags_for_job(job);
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
            asked_tasks,
            asked_nodes,
            asked_cpus,
            asked_node_cpus,
            asked_cpus_per_task,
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
            flags,
            name: interner.intern(&spec.name),
            account: interner.intern_opt(spec.account.as_deref()),
            qos: interner.intern_opt(spec.qos.as_deref()),
            wckey: EMPTY_STR,
            reservation: interner.intern_opt(spec.res.reservation.as_deref()),
            comment: interner.intern_opt(spec.comment.as_deref()),
            work_dir: interner.intern(&spec.cwd),
            submit_host: interner.intern(&spec.submit_host),
            note,
            dependency: EMPTY_STR,
            licenses: interner.intern_opt(spec.res.licenses()),
            gres,
            req_nodelist,
            exclude,
            features,
        });
    }

    let missing = f
        .jobs
        .iter()
        .zip(exists)
        .filter(|(_, seen)| !*seen)
        .map(|(sel, _)| sel.clone())
        .collect();
    let users = guest_users(&rows, viewer);

    QueueView {
        now: cx.now,
        names: cx.layout.names.clone(),
        threads: Arc::clone(&cx.layout.threads),
        pool: interner.finish(),
        parts,
        allocs,
        rows,
        missing,
        me: viewer.uid,
        users,
        has_planned,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use purr_core::job::{ArrayTask, JobState, Reason};
    use purr_core::machine::Caller;
    use purr_core::msg::JobSel;
    use purr_core::spec::{Constraint, Cred, JobSpec};
    use purr_core::view::Names;

    use crate::query::{self, Layout};

    fn sample_context(
        now: Time,
        planned: Vec<(JobId, Time)>,
        throttles: Vec<(JobId, u32)>,
    ) -> Context {
        Context {
            now,
            layout: Layout {
                names: Names {
                    cluster: "test".into(),
                    nodes: Arc::new(vec!["n1".into(), "n2".into(), "n10".into()]),
                    partitions: Arc::new(vec!["main".into(), "gpu".into()]),
                    gres: Arc::new(vec!["gpu".into()]),
                },
                threads: Arc::new(vec![2, 2, 2]),
            },
            nodes: crate::absent::Nodes::default(),
            planned,
            throttles,
        }
    }

    fn make_job(id: u32, uid: u32, scope: Option<&str>, array: Option<(u32, u32)>) -> Arc<Job> {
        let mut spec = JobSpec {
            name: "train".into(),
            cred: Cred {
                uid,
                gid: uid,
                groups: vec![uid],
            },
            account: Some("research".into()),
            qos: Some("high".into()),
            comment: Some("run1".into()),
            cwd: "/tmp/work".into(),
            submit_host: "login0".into(),
            scope: scope.map(str::to_owned),
            ..JobSpec::default()
        };
        spec.res.nodelist = vec!["n10".into(), "n1".into(), "n2".into()];
        spec.res.constraint = Some(Constraint::Has("a100".into()));
        Arc::new(Job {
            id: JobId(id),
            array: array.map(|(base, task)| ArrayTask {
                base: JobId(base),
                task,
            }),
            spec: Arc::new(spec),
            parts: vec![PartIdx(0), PartIdx(1)],
            state: JobState::Pending,
            ending: None,
            reason: Reason::Resources,
            note: Some("waiting".into()),
            hold: None,
            priority: 42,
            priority_fixed: false,
            submit: Time::from_secs(100),
            eligible: Time::from_secs(100),
            start: None,
            end: None,
            limit: Span::from_mins(30),
            uncut: None,
            attempt: 0,
            launch_failures: 0,
            alloc: None,
            active: purr_core::bits::BitSet::default(),
            exit: purr_core::job::Exit::default(),
            cancelled_by: None,
            usage: purr_core::job::Usage::default(),
            steps: Vec::new(),
            tail: None,
            machines: Vec::new(),
            node_end: purr_core::job::NodeEnd::default(),
            suspended: None,
            suspended_for: Span(0),
            work: None,
            trace: None,
            accrual: None,
            suspend_cause: None,
            resumed_at: None,
        })
    }

    #[test]
    fn queue_matches_query_jobs_visibility_planned_throttles_and_missing() {
        let now = Time::from_secs(200);
        let jobs = [
            make_job(10, 1000, Some("root/team"), Some((10, 0))),
            make_job(11, 1000, Some("root/other"), None),
            make_job(12, 2000, Some("root/team"), None),
        ];
        let cx = sample_context(
            now,
            vec![(JobId(10), Time::from_secs(250))],
            vec![(JobId(10), 2)],
        );
        let scoped_caller = Caller {
            scope: Some("root/team".into()),
            ..Caller::from(Cred {
                uid: 1000,
                gid: 1000,
                groups: vec![1000],
            })
        };
        let viewer = Viewer::new(&scoped_caller, false);
        let filter = QueueFilter {
            jobs: vec![
                JobSel::job(JobId(10)),
                JobSel::job(JobId(11)),
                JobSel::job(JobId(99)),
            ],
            ..QueueFilter::default()
        };
        let qview = queue(&cx, jobs.iter(), &filter, &viewer);
        let jview = query::jobs(&cx, jobs.iter(), &filter.to_job_filter(), &viewer);

        assert_eq!(qview.rows.len(), jview.jobs.len());
        assert_eq!(qview.rows.len(), 1);
        assert_eq!(qview.missing, jview.missing);
        assert!(qview.has_planned);
        assert_eq!(qview.me, jview.me);
        let row = &qview.rows[0];
        assert_eq!(row.id, JobId(10));
        assert_eq!(row.planned_start, Some(Time::from_secs(250)));
        assert_eq!(row.throttle(), Some(2));
        assert_eq!(qview.pool.get(row.name), "train");
        assert_eq!(qview.pool.get(row.account), "research");
        assert_eq!(qview.pool.get(row.qos), "high");
        assert_eq!(qview.pool.get(row.req_nodelist), "n[1-2,10]");
        assert_eq!(qview.pool.get(row.features), "a100");
        assert_eq!(qview.pool.get(row.note), "waiting");
        assert_eq!(qview.row_parts(row), &[PartIdx(0), PartIdx(1)]);
        let mut scratch = Vec::new();
        let mut compressed = String::new();
        compress_nodes(
            &[
                "n10".into(),
                "n2".into(),
                "n1".into(),
                "n2".into(),
                "beta".into(),
            ],
            &mut scratch,
            &mut compressed,
        );
        assert_eq!(compressed, "beta,n[1-2,10]");
    }
}
