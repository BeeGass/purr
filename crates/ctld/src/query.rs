//! Answers to questions about the state. Nothing here changes anything, so the large ones are
//! worked out on another thread from a snapshot.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;

use purr_core::ids::{JobId, NodeIdx};
use purr_core::job::Job;
use purr_core::machine::Core;
use purr_core::msg::{ErrorCode, JobSel};
use purr_core::scope::is_within;
use purr_core::state::{JobTable, State};
use purr_core::time::Time;
use purr_core::view::{
    Answer, Bundle, ClusterView, HistoryFilter, JobFilter, JobsView, LicenseView, Names, NodeView,
};
use purr_net::ServerMsg;
use purr_store::{Bundles, History};

use crate::absent::{Absent, Nodes};
use crate::requests::refused;
use crate::sight::Viewer;

/// What answers about jobs say about the cluster. It changes only with the configuration.
#[derive(Clone, Debug, Default)]
pub(crate) struct Layout {
    /// The names behind the indices in job records.
    pub(crate) names: Names,
    /// The threads of each node's cores.
    pub(crate) threads: Arc<Vec<u16>>,
}

impl Layout {
    pub(crate) fn of(core: &Core) -> Self {
        let st = core.state();
        let threads = |i| {
            let config = core.node_config(NodeIdx(i as u32));
            config.map_or(1, |c| c.threads_per_core.max(1))
        };
        Self {
            names: Names {
                cluster: core.config().name.clone(),
                nodes: Arc::new(st.node_names.clone()),
                partitions: Arc::new(st.part_names.clone()),
                gres: Arc::new(st.gres_names.clone()),
            },
            threads: Arc::new((0..st.node_names.len()).map(threads).collect()),
        }
    }
}

/// What every answer about jobs needs besides the jobs, taken at one instant.
pub(crate) struct Context {
    pub(crate) now: Time,
    pub(crate) layout: Layout,
    pub(crate) nodes: Nodes,
    pub(crate) planned: Vec<(JobId, Time)>,
    pub(crate) throttles: Vec<(JobId, u32)>,
}

/// True if a selector names the job.
pub(crate) fn named(job: &Job, sel: &JobSel) -> bool {
    sel.names(job.id, job.array)
}

pub(crate) fn in_partition(job: &Job, partitions: &[String], names: &Names) -> bool {
    partitions.is_empty()
        || job.parts.iter().any(|p| {
            names
                .partitions
                .get(p.idx())
                .is_some_and(|n| partitions.contains(n))
        })
}

pub(crate) fn in_scope(job: &Job, scope: Option<&str>) -> bool {
    scope.is_none_or(|outer| {
        let path = job.spec.scope.as_deref();
        path.is_some_and(|path| is_within(path, outer))
    })
}

/// The names of the users of these jobs, if they are for somebody whose host may not know them.
fn users<'a>(jobs: impl Iterator<Item = &'a Arc<Job>>, viewer: &Viewer) -> Vec<(u32, String)> {
    if !viewer.guest {
        return Vec::new();
    }
    let uids: BTreeSet<u32> = jobs.map(|job| job.spec.cred.uid).collect();
    let name = |uid| Some((uid, purr_sys::user::by_uid(uid)?.name));
    uids.into_iter().filter_map(name).collect()
}

/// Only index a singleton when it cannot be an older array whose metadata
/// has been evicted. Its base can disappear before the remaining tasks.
pub(crate) fn small_selection(st: &State, sel: &JobSel, limit: usize) -> bool {
    if let Some(ids) = st.array_ids(sel.job) {
        return ids.len() <= limit;
    }
    if let Some(row) = st.jobs.get(sel.job) {
        return row.array.is_none_or(|task| task.base != sel.job);
    }
    st.arrays
        .keys()
        .next()
        .is_none_or(|first| sel.job >= *first)
}

/// The jobs of a table that selectors name, without looking at all the others.
pub(crate) fn pick(st: &State, selectors: &[JobSel]) -> Vec<Arc<Job>> {
    let mut picked = BTreeMap::new();
    for sel in selectors {
        let ids = match st.array_ids(sel.job) {
            Some(ids) => ids,
            None => sel.job.0..sel.job.0.saturating_add(1),
        };
        for job in ids.filter_map(|i| st.jobs.get(JobId(i))) {
            if named(job, sel) {
                picked.insert(job.id, Arc::clone(job));
            }
        }
    }
    picked.into_values().collect()
}

/// Answers `Query::Jobs` from `candidates`, which hold at least all the jobs the filter's
/// selectors name, by increasing id.
pub(crate) fn jobs<'a>(
    cx: &Context,
    candidates: impl Iterator<Item = &'a Arc<Job>>,
    f: &JobFilter,
    viewer: &Viewer,
) -> JobsView {
    const MAX_PREALLOC_JOBS: usize = 100_000;
    let named_by_id = !f.jobs.is_empty();
    let mut exists = vec![false; f.jobs.len()];
    let cap = if named_by_id {
        f.jobs.len()
    } else {
        candidates.size_hint().0
    }
    .min(MAX_PREALLOC_JOBS);
    let mut jobs = Vec::with_capacity(cap);
    let mut absent = Absent::new(cx.now, &cx.nodes, &cx.layout.names.nodes);
    for job in candidates {
        // What the caller may not see is not there for it.
        if !viewer.sees(job, named_by_id) {
            continue;
        }
        if !f.jobs.is_empty() {
            let mut selected = false;
            for (sel, exists) in f.jobs.iter().zip(&mut exists) {
                if named(job, sel) {
                    (*exists, selected) = (true, true);
                }
            }
            if !selected {
                continue;
            }
        }
        if (f.uids.is_empty() || f.uids.contains(&job.spec.cred.uid))
            && (f.states.is_empty() || f.states.contains(&job.state))
            && (f.names.is_empty() || f.names.contains(&job.spec.name))
            && in_partition(job, &f.partitions, &cx.layout.names)
            && in_scope(job, f.scope.as_deref())
        {
            // What a listing of the queue shows never includes output.
            let mut shown = viewer.shown(job, named_by_id && !f.brief);
            if let Some(note) = absent.note(job) {
                Arc::make_mut(&mut shown).note = Some(note);
            }
            jobs.push(shown);
        }
    }
    let missing = f.jobs.iter().zip(exists).filter(|(_, e)| !e);
    let mut planned: Vec<_> = if cx.planned.is_empty() {
        Vec::new()
    } else {
        cx.planned
            .iter()
            .copied()
            .filter(|(id, _)| jobs.binary_search_by_key(id, |j| j.id).is_ok())
            .collect()
    };
    planned.sort_unstable();
    let throttles = if cx.throttles.is_empty() {
        Vec::new()
    } else {
        let listed: HashSet<JobId> = jobs.iter().filter_map(|j| Some(j.array?.base)).collect();
        cx.throttles
            .iter()
            .copied()
            .filter(|(id, _)| listed.contains(id))
            .collect()
    };
    JobsView {
        now: cx.now,
        names: cx.layout.names.clone(),
        threads: Arc::clone(&cx.layout.threads),
        missing: missing.map(|(sel, _)| sel.clone()).collect(),
        users: users(jobs.iter(), viewer),
        jobs,
        planned,
        throttles,
        me: viewer.uid,
    }
}

/// Whether a job in memory belongs to the answer of a history question, by the same rules
/// as the store applies to its records.
fn recorded(job: &Job, f: &HistoryFilter, names: &Names) -> bool {
    (f.jobs.is_empty() || f.jobs.iter().any(|sel| named(job, sel)))
        && (f.uids.is_empty() || f.uids.contains(&job.spec.cred.uid))
        && (f.names.is_empty() || f.names.contains(&job.spec.name))
        && in_partition(job, &f.partitions, names)
        && in_scope(job, f.scope.as_deref())
        && f.since.is_none_or(|t| job.end.is_none_or(|end| end >= t))
        && f.until.is_none_or(|t| job.submit < t)
}

/// Answers `Query::Bundle` for a job that has left memory: its record says which script and
/// environment it had, and those of jobs submitted with `--bundle` are kept.
pub(crate) fn bundle(
    job: JobId,
    history: &History,
    bundles: &Bundles,
    names: &Names,
    viewer: &Viewer,
) -> ServerMsg {
    let filter = HistoryFilter {
        jobs: vec![JobSel::job(job)],
        ..HistoryFilter::default()
    };
    let records = match history.query(&filter, names) {
        Ok(records) => records,
        Err(e) => {
            return refused(
                ErrorCode::Internal,
                &format!("the history cannot be read: {e}"),
            );
        }
    };
    let last = records
        .iter()
        .filter(|r| r.id == job)
        .max_by_key(|r| r.attempt);
    let Some(record) = last.filter(|r| viewer.sees(r, true)) else {
        return refused(ErrorCode::InvalidJobId, "");
    };
    if !viewer.may_rerun(record) {
        return refused(ErrorCode::AccessDenied, "");
    }
    let read = |id| bundles.read(id);
    let script = record.spec.script.map(read).transpose();
    match (script, read(record.spec.env)) {
        (Ok(Some(script)), Ok(Some(env))) => {
            let script = Some(script).flatten();
            ServerMsg::Answer(Answer::Bundle(Box::new(Bundle { script, env })))
        }
        (Err(e), _) | (_, Err(e)) => refused(
            ErrorCode::Internal,
            &format!("the job's files cannot be read: {e}"),
        ),
        _ => refused(
            ErrorCode::JobState,
            "its script and environment were not kept: submit with --bundle to keep them",
        ),
    }
}

/// Answers `Query::History`: the stored records, and the jobs still in memory that match. An
/// attempt that is in both is shown once, as it is in memory.
pub(crate) fn history(
    cx: &Context,
    table: &JobTable,
    records: Vec<Arc<Job>>,
    f: &HistoryFilter,
    viewer: &Viewer,
) -> JobsView {
    let named_by_id = !f.jobs.is_empty();
    // Without duplicates the store has kept the last attempt it knows; memory may know a
    // later one, which then hides it even if it does not match itself.
    let superseded =
        |r: &Job| !f.duplicates && table.get(r.id).is_some_and(|j| j.attempt > r.attempt);
    let stored = records.into_iter().filter(|r| !superseded(r));
    let stored = stored.filter(|r| viewer.sees(r, named_by_id));
    let mut all: BTreeMap<(JobId, u32), Arc<Job>> =
        stored.map(|j| ((j.id, j.attempt), j)).collect();
    let memory = table.iter().filter(|j| recorded(j, f, &cx.layout.names));
    for job in memory.filter(|j| viewer.sees(j, named_by_id)) {
        all.insert((job.id, job.attempt), Arc::clone(job));
    }
    let jobs = all.values().map(|j| viewer.shown(j, named_by_id)).collect();
    JobsView {
        now: cx.now,
        names: cx.layout.names.clone(),
        threads: Arc::clone(&cx.layout.threads),
        jobs,
        planned: Vec::new(),
        throttles: Vec::new(),
        missing: Vec::new(),
        me: viewer.uid,
        users: users(all.values(), viewer),
    }
}

/// How many of each licence there are, are held and are reserved.
fn licenses(core: &Core, now: Time) -> Vec<LicenseView> {
    let st = core.state();
    let mut configured = core.config().params.pools();
    for (name, total) in st.accounts.effective_licenses() {
        if !configured.iter().any(|(existing, _)| *existing == name) {
            configured.push((name, total));
        }
    }
    if configured.is_empty() {
        return Vec::new();
    }
    let mut views: Vec<LicenseView> = configured
        .iter()
        .map(|(name, total)| LicenseView {
            name: name.clone(),
            total: *total,
            ..LicenseView::default()
        })
        .collect();
    let at = |name: &str| configured.iter().position(|c| c.0 == name);
    let on = st.reservations.values().filter(|r| r.period.is_on(now));
    for (name, n) in on.flat_map(|r| &r.licenses) {
        if let Some(i) = at(name) {
            views[i].reserved = views[i].reserved.saturating_add(*n);
        }
    }
    views
}

/// Read-only snapshot of live durable ecosystem state (`Query::Ecosystem`).
pub(crate) fn ecosystem(core: &Core, now: Time) -> purr_core::view::EcosystemView {
    let mut view = core.state().ecosystem.view(now);
    let st = core.state();
    for (idx, name) in st.node_names.iter().enumerate() {
        let node = NodeIdx(idx as u32);
        if !view.power_save.nodes.iter().any(|n| n.node == node) {
            view.power_save
                .nodes
                .push(purr_core::machine::ecosystem::PowerNodeStatus {
                    node,
                    name: name.clone(),
                    state: purr_core::machine::power_save::PowerState::Awake,
                    active_runs: core.jobs_on(node).count() as u32,
                    idle_secs: None,
                    fault: None,
                });
        }
    }
    view.power_save.nodes.sort_by_key(|n| n.node);
    view
}

/// Capture live fields once per turn. This unfiltered view never goes on
/// the wire. Allocation totals and per-viewer masking run on the readers.
pub(crate) fn inventory(core: &Core, now: Time) -> ClusterView {
    let st = core.state();
    let nodes = (0..st.nodes.len()).filter_map(|i| {
        let node = NodeIdx(i as u32);
        let config = core.node_config(node)?;
        let (record, link) = (&st.nodes[i], core.link(node));
        Some(NodeView {
            node,
            config: Arc::clone(config),
            status: core.node_status(node),
            hardware: record.hardware.clone(),
            responding: link.is_some_and(|l| l.conn.is_some()),
            seen: record.seen,
            alloc_cpus: 0,
            alloc_mem_mb: 0,
            alloc_devices: vec![0; config.devices.len()],
            alloc_counts: vec![0; config.counts.len()],
            jobs: 0,
            completing: false,
            planned: core.scheduler().is_planned(node),
            free_mem_mb: link.map_or(0, |l| l.free_mem_mb),
            load: link.map_or(0, |l| l.load),
            health: link.and_then(|l| l.health),
            reboot: st
                .reboots
                .get(&node)
                .filter(|r| r.phase != purr_core::reboot::Phase::Blocked)
                .map(|r| (r.order.after, r.phase != purr_core::reboot::Phase::Waiting)),
            gpus: link
                .filter(|l| l.conn.is_some())
                .and_then(|l| l.gpus.clone()),
        })
    });
    let partitions = core.config().partitions.iter().filter_map(|p| {
        let current = st.part(&p.name).and_then(|i| core.part_config(i));
        current.cloned()
    });
    ClusterView {
        now,
        name: core.config().name.clone(),
        nodes: nodes.collect(),
        partitions: partitions.collect(),
        reservations: st.reservations.values().cloned().collect(),
        licenses: licenses(core, now),
    }
}

/// Visit a wide allocation once, not once per participating node. Only
/// ranks that still hold their allocation contribute to node totals.
pub(crate) fn cluster(view: &mut ClusterView, jobs: &JobTable, viewer: &Viewer) {
    let len = view.nodes.last().map_or(0, |n| n.node.idx() + 1);
    let mut slots = vec![usize::MAX; len];
    for (i, node) in view.nodes.iter_mut().enumerate() {
        slots[node.node.idx()] = i;
        if let Some(report) = &mut node.gpus {
            report
                .runs
                .retain(|u| jobs.get(u.run.job).is_some_and(|j| viewer.sees(j, false)));
        }
    }
    for job in jobs.iter().filter(|j| j.holds_resources()) {
        let Some(alloc) = &job.alloc else { continue };
        for (name, n) in &alloc.licenses {
            if let Some(license) = view.licenses.iter_mut().find(|l| l.name == *name) {
                license.used = license.used.saturating_add(*n);
            }
        }
        for (rank, grant) in alloc.nodes.iter().enumerate() {
            if !job.active.contains(rank) {
                continue;
            }
            let Some(node) = slots
                .get(grant.node.idx())
                .and_then(|i| view.nodes.get_mut(*i))
            else {
                continue;
            };
            node.jobs += 1;
            node.completing |= job.is_completing();
            // Show occupied capacity, independently of a smaller job charge.
            node.alloc_cpus += if grant.application.is_some() {
                node.config.usable_cpus()
            } else {
                grant.cpus
            };
            node.alloc_mem_mb += grant.mem_mb;
            for d in &grant.devices {
                if let Some(units) = node.alloc_devices.get_mut(usize::from(d.device)) {
                    *units += d.units;
                }
            }
            for c in &grant.counts {
                if let Some(units) = node.alloc_counts.get_mut(usize::from(c.item)) {
                    *units += c.units;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
