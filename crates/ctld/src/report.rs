//! What `sreport` adds up: the resources that jobs held in a period, from the records and the
//! jobs in memory. Every attempt of a job counts, since each held what it was given.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::Arc;

use purr_core::acct::{Tres, on_node, tres_of};
use purr_core::cluster::NodeConfig;
use purr_core::ids::NodeIdx;
use purr_core::job::Job;
use purr_core::node_history::{HistoryEntry, NodeSpanKind, OpenNodeSpan};
use purr_core::reserve::Reservation;
use purr_core::state::JobTable;
use purr_core::time::Time;
use purr_core::view::accounting::{Held, ReportFilter, ReportView, Reserved, Sizes};
use purr_core::view::{HistoryFilter, Names};
use purr_store::{History, NodeHistory};

use crate::sight::Viewer;

/// No reservation that repeats is followed further within one report.
const OCCURRENCES: usize = 100_000;

/// What a report needs of the state besides the jobs, taken at one instant.
pub(crate) struct Snapshot {
    pub(crate) now: Time,
    pub(crate) names: Names,
    pub(crate) nodes: Vec<Option<Arc<NodeConfig>>>,
    pub(crate) reservations: Vec<Reservation>,
    pub(crate) node_spans: BTreeMap<NodeIdx, OpenNodeSpan>,
}

/// Out-of-service / reserved buckets in strict precedence order after `Allocated`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SpanBucket {
    Down,
    PlndDown,
    Planned,
}

const fn bucket_of_node_span(kind: NodeSpanKind) -> SpanBucket {
    match kind {
        NodeSpanKind::Down | NodeSpanKind::Quarantine => SpanBucket::Down,
        NodeSpanKind::Drain | NodeSpanKind::Soak => SpanBucket::PlndDown,
    }
}

#[derive(Default)]
struct BucketMs {
    down: u128,
    plnd_down: u128,
    planned: u128,
}

fn push_interval(
    events: &mut BTreeMap<usize, Vec<(Time, bool, SpanBucket)>>,
    node_idx: usize,
    raw_from: Time,
    raw_to: Time,
    start: Time,
    end: Time,
    bucket: SpanBucket,
) {
    let from = raw_from.max(start);
    let to = raw_to.min(end);
    if to <= from {
        return;
    }
    let list = events.entry(node_idx).or_default();
    list.push((from, true, bucket));
    list.push((to, false, bucket));
}

/// Sweeps balanced `(time, is_start, bucket)` endpoints into sorted, disjoint,
/// coalesced intervals labeled by highest-precedence active bucket
/// (`Down > PlndDown > Planned`).
fn merge_state_intervals(
    mut events: Vec<(Time, bool, SpanBucket)>,
) -> Vec<(Time, Time, SpanBucket)> {
    events.sort_unstable_by_key(|&(t, is_start, _)| (t, is_start));
    let mut out: Vec<(Time, Time, SpanBucket)> = Vec::new();
    let mut down = 0_usize;
    let mut plnd_down = 0_usize;
    let mut planned = 0_usize;
    let mut cursor: Option<Time> = None;
    for (t, is_start, bucket) in events {
        if let Some(prev) = cursor
            && t > prev
        {
            let active = if down > 0 {
                Some(SpanBucket::Down)
            } else if plnd_down > 0 {
                Some(SpanBucket::PlndDown)
            } else if planned > 0 {
                Some(SpanBucket::Planned)
            } else {
                None
            };
            if let Some(kind) = active {
                if let Some(last) = out.last_mut()
                    && last.1 == prev
                    && last.2 == kind
                {
                    last.1 = t;
                } else {
                    out.push((prev, t, kind));
                }
            }
        }
        let counter = match bucket {
            SpanBucket::Down => &mut down,
            SpanBucket::PlndDown => &mut plnd_down,
            SpanBucket::Planned => &mut planned,
        };
        if is_start {
            *counter = counter.saturating_add(1);
        } else {
            *counter = counter.saturating_sub(1);
        }
        cursor = Some(t);
    }
    out
}

/// Accumulates unallocated resource-milliseconds over disjoint node state
/// intervals, subtracting active allocations clamped to `cap`.
fn sweep_tres(
    cap: u64,
    state_intervals: &[(Time, Time, SpanBucket)],
    alloc_events: &[(Time, bool, u64)],
    totals: &mut BucketMs,
) {
    let mut active = 0_u128;
    let mut idx = 0_usize;
    let cap_u128 = u128::from(cap);
    let mut add_span = |bucket: SpanBucket, from: Time, to: Time, active_alloc: u128| {
        if to <= from {
            return;
        }
        let dt = (to - from).0.max(0) as u128;
        let rem = cap_u128.saturating_sub(active_alloc);
        let add_ms = rem.saturating_mul(dt);
        match bucket {
            SpanBucket::Down => totals.down = totals.down.saturating_add(add_ms),
            SpanBucket::PlndDown => totals.plnd_down = totals.plnd_down.saturating_add(add_ms),
            SpanBucket::Planned => totals.planned = totals.planned.saturating_add(add_ms),
        }
    };
    for &(seg_start, seg_end, bucket) in state_intervals {
        while let Some(&(t, is_start, amt)) = alloc_events.get(idx) {
            if t > seg_start {
                break;
            }
            if is_start {
                active = active.saturating_add(u128::from(amt));
            } else {
                active = active.saturating_sub(u128::from(amt));
            }
            idx += 1;
        }
        let mut cursor = seg_start;
        while let Some(&(t, is_start, amt)) = alloc_events.get(idx) {
            if t >= seg_end {
                break;
            }
            if t > cursor {
                add_span(bucket, cursor, t, active);
                cursor = t;
            }
            if is_start {
                active = active.saturating_add(u128::from(amt));
            } else {
                active = active.saturating_sub(u128::from(amt));
            }
            idx += 1;
        }
        add_span(bucket, cursor, seg_end, active);
    }
}

/// Seconds of each resource by name, which become columns at the end.
type Seconds = BTreeMap<String, u64>;

fn add(into: &mut Seconds, amounts: &Tres, ms: u64) {
    for (name, amount) in amounts {
        let seconds = u128::from(*amount) * u128::from(ms) / 1000;
        let slot = into.entry(name.clone()).or_default();
        *slot = slot.saturating_add(u64::try_from(seconds).unwrap_or(u64::MAX));
    }
}

/// Everything configured on a node, as jobs hold it.
fn whole(node: &NodeConfig) -> Tres {
    let cpus = u64::from(node.cpus());
    let mut out = Tres::from([
        ("cpu".to_owned(), cpus),
        ("billing".to_owned(), cpus),
        ("mem".to_owned(), node.mem_mb),
        ("node".to_owned(), 1),
    ]);
    for device in &node.devices {
        *out.entry(format!("gres/{}", device.kind)).or_default() += 1;
        if let Some(model) = &device.model {
            let name = format!("gres/{}:{model}", device.kind);
            *out.entry(name).or_default() += 1;
        }
    }
    for counted in &node.counts {
        *out.entry(format!("gres/{}", counted.kind)).or_default() += u64::from(counted.count);
    }
    out
}

/// One occurrence of a reservation that is added up.
struct Occurrence {
    at: usize,
    from: Time,
    until: Time,
    reserved: Seconds,
    used: Seconds,
}

type AllocEvents = BTreeMap<String, Vec<(Time, bool, u64)>>;

struct Tally<'a> {
    view: &'a Snapshot,
    start: Time,
    end: Time,
    sizes: &'a [u32],
    held: BTreeMap<(String, u32), Seconds>,
    classes: BTreeMap<(String, u32), (u64, u64)>,
    occurrences: Vec<Occurrence>,
    state_intervals: BTreeMap<usize, Vec<(Time, Time, SpanBucket)>>,
    alloc_events: BTreeMap<usize, AllocEvents>,
}

impl Tally<'_> {
    /// Takes in the part of an attempt that lies within the period.
    fn job(&mut self, job: &Job) {
        let (Some(start), Some(alloc)) = (job.start, &job.alloc) else {
            return;
        };
        let stopped = job.suspended;
        let end = job.end.or(stopped).unwrap_or(self.view.now);
        let (from, to) = (start.max(self.start), end.min(self.end));
        if to <= from {
            return;
        }
        // Time stopped is left out, spread evenly over the run.
        let whole_run = (end - start).0.max(1) as u64;
        let running = whole_run.saturating_sub(job.suspended_for.0.max(0) as u64);
        let ran = |ms: u64| {
            let share = u128::from(ms) * u128::from(running) / u128::from(whole_run);
            u64::try_from(share).unwrap_or(ms)
        };
        let node = |i: usize| self.view.nodes.get(i)?.as_deref();
        let amounts = tres_of(alloc, &node, &self.view.names.gres);
        let account = job.spec.account.clone().unwrap_or_default();
        let ms = ran((to - from).0 as u64);
        let held = self.held.entry((account.clone(), job.spec.cred.uid));
        add(held.or_default(), &amounts, ms);
        let total_cpus: u64 = alloc.nodes.iter().map(|a| u64::from(a.cpus)).sum();
        let node_count = alloc.nodes.len() as u64;
        for a in &alloc.nodes {
            let node_idx = a.node.idx();
            if !self.state_intervals.contains_key(&node_idx) {
                continue;
            }
            let per_node = self.alloc_events.entry(node_idx).or_default();
            let mut push = |tres: &str, amount: u64| {
                if amount == 0 {
                    return;
                }
                let list = per_node.entry(tres.to_owned()).or_default();
                list.push((from, true, amount));
                list.push((to, false, amount));
            };
            on_node(a, node(node_idx), &self.view.names.gres, &mut push);
            push("node", 1);
            let billing = if alloc.billing > 0 && total_cpus > 0 {
                let share = u128::from(alloc.billing) * u128::from(a.cpus) / u128::from(total_cpus);
                u64::try_from(share).unwrap_or(u64::MAX)
            } else if alloc.billing > 0 && node_count > 0 {
                alloc.billing / node_count
            } else {
                u64::from(a.cpus)
            };
            push("billing", billing);
        }
        let cpus = amounts.get("cpu").copied().unwrap_or(0);
        let class = self.sizes.iter().filter(|&&s| cpus >= u64::from(s)).count() as u32;
        let slot = self.classes.entry((account, class)).or_default();
        slot.0 += 1;
        slot.1 = slot.1.saturating_add(cpus.saturating_mul(ms) / 1000);
        let Some(name) = &job.spec.res.reservation else {
            return;
        };
        for one in &mut self.occurrences {
            if self.view.reservations[one.at].name != *name {
                continue;
            }
            let (from, to) = (from.max(one.from), to.min(one.until));
            if to > from {
                add(&mut one.used, &amounts, ran((to - from).0 as u64));
            }
        }
    }

    /// The occurrences of reservations within the period, with what each kept.
    fn reservations(&mut self) {
        for (at, reservation) in self.view.reservations.iter().enumerate() {
            let mut kept = Tres::new();
            for name in &reservation.nodes {
                let index = self.view.names.nodes.iter().position(|n| n == name);
                let node = index.and_then(|i| self.view.nodes.get(i)?.as_deref());
                for (tres, amount) in node.map(whole).unwrap_or_default() {
                    *kept.entry(tres).or_default() += amount;
                }
            }
            let mut after = self.start;
            for _ in 0..OCCURRENCES {
                let Some((from, until)) = reservation.period.next(after) else {
                    break;
                };
                if from >= self.end {
                    break;
                }
                let (begin, finish) = (from.max(self.start), until.min(self.end));
                let mut reserved = Seconds::new();
                if finish > begin {
                    add(&mut reserved, &kept, (finish - begin).0 as u64);
                }
                self.occurrences.push(Occurrence {
                    at,
                    from,
                    until,
                    reserved,
                    used: Seconds::new(),
                });
                if reservation.period.every.is_none() || until <= after {
                    break;
                }
                after = until;
            }
        }
    }
}

/// Builds disjoint, precedence-resolved state intervals per configured node
/// by merging closed node/reservation history spans, open `state.node_spans`,
/// and live reservation occurrences over `[start, end)`.
fn build_state_intervals(
    view: &Snapshot,
    occurrences: &[Occurrence],
    history_entries: &[HistoryEntry],
    start: Time,
    end: Time,
) -> BTreeMap<usize, Vec<(Time, Time, SpanBucket)>> {
    if end <= start {
        return BTreeMap::new();
    }
    let node_index: BTreeMap<&str, usize> = view
        .names
        .nodes
        .iter()
        .enumerate()
        .map(|(i, name)| (name.as_str(), i))
        .collect();
    let maintenance_names: BTreeSet<&str> = view
        .reservations
        .iter()
        .filter(|r| r.maintenance)
        .map(|r| r.name.as_str())
        .collect();
    let mut events: BTreeMap<usize, Vec<(Time, bool, SpanBucket)>> = BTreeMap::new();
    for entry in history_entries {
        match entry {
            HistoryEntry::Node(span) => {
                if let Some(&idx) = node_index.get(span.node.as_str())
                    && view.nodes.get(idx).is_some_and(Option::is_some)
                {
                    let bucket = bucket_of_node_span(span.kind);
                    push_interval(&mut events, idx, span.start, span.end, start, end, bucket);
                }
            }
            HistoryEntry::Reservation(span) => {
                let bucket = if maintenance_names.contains(span.name.as_str()) {
                    SpanBucket::PlndDown
                } else {
                    SpanBucket::Planned
                };
                for name in &span.nodes {
                    if let Some(&idx) = node_index.get(name.as_str())
                        && view.nodes.get(idx).is_some_and(Option::is_some)
                    {
                        push_interval(&mut events, idx, span.start, span.end, start, end, bucket);
                    }
                }
            }
        }
    }
    for (&node_idx, span) in &view.node_spans {
        let idx = node_idx.idx();
        if view.nodes.get(idx).is_some_and(Option::is_some) {
            let bucket = bucket_of_node_span(span.kind);
            push_interval(&mut events, idx, span.start, view.now, start, end, bucket);
        }
    }
    for one in occurrences {
        let reservation = &view.reservations[one.at];
        let bucket = if reservation.maintenance {
            SpanBucket::PlndDown
        } else {
            SpanBucket::Planned
        };
        for name in &reservation.nodes {
            if let Some(&idx) = node_index.get(name.as_str())
                && view.nodes.get(idx).is_some_and(Option::is_some)
            {
                push_interval(&mut events, idx, one.from, one.until, start, end, bucket);
            }
        }
    }
    events
        .into_iter()
        .filter_map(|(idx, list)| {
            let merged = merge_state_intervals(list);
            (!merged.is_empty()).then_some((idx, merged))
        })
        .collect()
}

/// Adds up a report from the records, node/reservation history, and from the
/// jobs that are not over.
pub(crate) fn report(
    view: &Snapshot,
    jobs: &JobTable,
    history: &History,
    node_history: &NodeHistory,
    filter: &ReportFilter,
    viewer: &Viewer,
) -> io::Result<ReportView> {
    let end = filter.end.min(view.now);
    let mut tally = Tally {
        view,
        start: filter.start,
        end,
        sizes: &filter.sizes,
        held: BTreeMap::new(),
        classes: BTreeMap::new(),
        occurrences: Vec::new(),
        state_intervals: BTreeMap::new(),
        alloc_events: BTreeMap::new(),
    };
    tally.reservations();
    let history_entries = node_history.query(filter.start, end)?;
    tally.state_intervals = build_state_intervals(
        view,
        &tally.occurrences,
        &history_entries,
        filter.start,
        end,
    );
    for job in jobs.iter().filter(|j| j.end.is_none()) {
        if viewer.sees(job, false) {
            tally.job(job);
        }
    }
    let records = HistoryFilter {
        since: Some(filter.start),
        until: Some(end),
        duplicates: true,
        ..HistoryFilter::default()
    };
    history.visit(&records, &view.names, |job| {
        if viewer.sees(&job, false) {
            tally.job(&job);
        }
    })?;
    let mut configured = Tres::new();
    for node in view.nodes.iter().flatten() {
        for (name, amount) in whole(node) {
            *configured.entry(name).or_default() += amount;
        }
    }
    let mut ms_by_tres: BTreeMap<String, BucketMs> = BTreeMap::new();
    for (&node_idx, intervals) in &tally.state_intervals {
        let Some(Some(node_cfg)) = view.nodes.get(node_idx) else {
            continue;
        };
        let node_allocs = tally.alloc_events.get(&node_idx);
        for (tres_name, cap) in whole(node_cfg) {
            if cap == 0 {
                continue;
            }
            let entry = ms_by_tres.entry(tres_name.clone()).or_default();
            if let Some(events) = node_allocs.and_then(|m| m.get(&tres_name)) {
                let mut sorted = events.clone();
                sorted.sort_unstable_by_key(|&(t, is_start, _)| (t, is_start));
                sweep_tres(cap, intervals, &sorted, entry);
            } else {
                let cap_u128 = u128::from(cap);
                for &(seg_start, seg_end, bucket) in intervals {
                    let dt = (seg_end - seg_start).0.max(0) as u128;
                    let add_ms = cap_u128.saturating_mul(dt);
                    match bucket {
                        SpanBucket::Down => entry.down = entry.down.saturating_add(add_ms),
                        SpanBucket::PlndDown => {
                            entry.plnd_down = entry.plnd_down.saturating_add(add_ms);
                        }
                        SpanBucket::Planned => {
                            entry.planned = entry.planned.saturating_add(add_ms);
                        }
                    }
                }
            }
        }
    }
    // One column for each resource that is there or was held.
    let mut names: Vec<String> = configured.keys().cloned().collect();
    for seconds in tally.held.values() {
        names.extend(
            seconds
                .keys()
                .filter(|n| !configured.contains_key(*n))
                .cloned(),
        );
    }
    names.sort();
    names.dedup();
    let columns = |of: &Seconds| -> Vec<u64> {
        names
            .iter()
            .map(|n| of.get(n).copied().unwrap_or(0))
            .collect()
    };
    let held = tally.held.iter().map(|((account, uid), seconds)| Held {
        account: account.clone(),
        uid: *uid,
        seconds: columns(seconds),
    });
    let held = held.collect();
    let sizes = tally.classes.into_iter();
    let sizes = sizes.map(|((account, class), (jobs, cpu_seconds))| Sizes {
        account,
        class,
        jobs,
        cpu_seconds,
    });
    let sizes = sizes.collect();
    let reservations = tally.occurrences.iter().map(|one| Reserved {
        name: view.reservations[one.at].name.clone(),
        from: one.from,
        until: one.until,
        reserved: columns(&one.reserved),
        used: columns(&one.used),
    });
    let reservations = reservations.collect();
    let configured = columns(&configured);
    let length = u64::try_from((end - filter.start).secs().max(0)).unwrap_or(0);
    // GUARDRAIL-ALLOW(DA-RS-UNTRUSTED-PREALLOC): owner=ALLOC-AUDIT reason=names is the bounded configured TRES column list
    let mut down = Vec::with_capacity(names.len());
    // GUARDRAIL-ALLOW(DA-RS-UNTRUSTED-PREALLOC): owner=ALLOC-AUDIT reason=names is the bounded configured TRES column list
    let mut plnd_down = Vec::with_capacity(names.len());
    // GUARDRAIL-ALLOW(DA-RS-UNTRUSTED-PREALLOC): owner=ALLOC-AUDIT reason=names is the bounded configured TRES column list
    let mut planned = Vec::with_capacity(names.len());
    for (at, name) in names.iter().enumerate() {
        let reported = configured[at].saturating_mul(length);
        let allocated = tally
            .held
            .values()
            .fold(0_u64, |acc, s| {
                acc.saturating_add(s.get(name).copied().unwrap_or(0))
            })
            .min(reported);
        let rem = reported.saturating_sub(allocated);
        let raw = ms_by_tres.get(name);
        let to_secs = |ms: u128| u64::try_from(ms / 1000).unwrap_or(u64::MAX);
        let down_s = raw.map_or(0, |r| to_secs(r.down)).min(rem);
        let rem = rem.saturating_sub(down_s);
        let plnd_down_s = raw.map_or(0, |r| to_secs(r.plnd_down)).min(rem);
        let rem = rem.saturating_sub(plnd_down_s);
        let planned_s = raw.map_or(0, |r| to_secs(r.planned)).min(rem);
        down.push(down_s);
        plnd_down.push(plnd_down_s);
        planned.push(planned_s);
    }
    Ok(ReportView {
        cluster: view.names.cluster.clone(),
        start: filter.start,
        end,
        tres: names,
        configured,
        held,
        sizes,
        reservations,
        down,
        plnd_down,
        planned,
    })
}

#[cfg(test)]
mod tests {
    use purr_core::bits::BitSet;
    use purr_core::ids::JobId;
    use purr_core::job::{Alloc, Exit, JobState, NodeAlloc, NodeEnd, Reason, Usage};
    use purr_core::machine::Caller;
    use purr_core::node_history::{NodeSpan, ResvSpan};
    use purr_core::reserve::Period;
    use purr_core::spec::{Cred, JobSpec};
    use purr_core::time::Span;
    use purr_store::{Options, Store};

    use super::*;

    fn open_store(dir: &std::path::Path) -> Result<Store, purr_store::StoreError> {
        let options = Options {
            sync: false,
            snapshot_after: 1 << 30,
        };
        Ok(Store::open(dir, options, || {})?.0)
    }

    fn commit_history(store: &mut Store, entries: &[HistoryEntry]) {
        for entry in entries {
            store.append_node_history(entry);
        }
        let ticket = store.commit();
        while store.durable() < ticket {
            std::thread::yield_now();
        }
    }

    fn running_job(id: u32, node: NodeIdx, cpus: u32, mem_mb: u64, start_s: i64) -> Job {
        Job {
            id: JobId(id),
            array: None,
            spec: Arc::new(JobSpec {
                name: format!("j{id}"),
                account: Some("acct".to_owned()),
                cred: Cred {
                    uid: 1000,
                    gid: 1000,
                    groups: Vec::new(),
                },
                ..JobSpec::default()
            }),
            parts: Vec::new(),
            state: JobState::Running,
            ending: None,
            reason: Reason::None,
            note: None,
            hold: None,
            priority: 1,
            priority_fixed: false,
            submit: Time::from_secs(start_s),
            eligible: Time::from_secs(start_s),
            start: Some(Time::from_secs(start_s)),
            end: None,
            limit: Span::from_secs(600),
            uncut: None,
            attempt: 0,
            launch_failures: 0,
            alloc: Some(Arc::new(Alloc {
                nodes: vec![NodeAlloc {
                    node,
                    cores: BitSet::new(),
                    cpus,
                    mem_mb,
                    tasks: 1,
                    devices: Vec::new(),
                    counts: Vec::new(),
                    application: None,
                }],
                guest: false,
                grace: Span(0),
                billing: u64::from(cpus),
                assoc: 0,
                licenses: Vec::new(),
            })),
            active: BitSet::new(),
            exit: Exit::default(),
            cancelled_by: None,
            usage: Usage::default(),
            steps: Vec::new(),
            tail: None,
            machines: Vec::new(),
            node_end: NodeEnd::Ended,
            suspended: None,
            suspended_for: Span(0),
            work: None,
            trace: None,
            accrual: None,
            suspend_cause: None,
            resumed_at: None,
        }
    }

    fn tres_at(view: &ReportView, name: &str) -> Option<(u64, u64, u64, u64, u64)> {
        let at = view.tres.iter().position(|t| t == name)?;
        let len = u64::try_from((view.end - view.start).secs().max(0)).ok()?;
        let reported = view.configured.get(at)?.saturating_mul(len);
        let allocated = view
            .held
            .iter()
            .fold(0_u64, |acc, h| {
                acc.saturating_add(h.seconds.get(at).copied().unwrap_or(0))
            })
            .min(reported);
        let down = view.down.get(at).copied().unwrap_or(0);
        let plnd_down = view.plnd_down.get(at).copied().unwrap_or(0);
        let planned = view.planned.get(at).copied().unwrap_or(0);
        Some((allocated, down, plnd_down, planned, reported))
    }

    #[test]
    fn overlapping_drain_jobs_maintenance_down_and_planned_obey_precedence_and_conservation()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let mut store = open_store(dir.path())?;
        // n0 (4 cpus, 4000 MB) timeline over [0, 100s):
        // - Drain [0, 100s) (duplicate closed + open to confirm idempotent union)
        // - Planned reservation [10, 80s) (lower precedence than Drain)
        // - Down [20, 60s) (higher precedence than Drain and Planned)
        // - Live job holds 1 cpu, 1000 MB on n0 for [30, 40s) (highest precedence)
        // n1 (4 cpus, 4000 MB) timeline over [0, 100s):
        // - Live planned reservation [20, 50s)
        // - Live maintenance reservation [40, 70s) (beats planned on [40, 50s))
        // - Open quarantine span [80, 100s)
        commit_history(
            &mut store,
            &[
                HistoryEntry::Node(NodeSpan {
                    node: "n0".to_owned(),
                    kind: NodeSpanKind::Drain,
                    start: Time::from_secs(0),
                    end: Time::from_secs(100),
                    reason: Some("upgrade".to_owned()),
                }),
                HistoryEntry::Node(NodeSpan {
                    node: "n0".to_owned(),
                    kind: NodeSpanKind::Down,
                    start: Time::from_secs(20),
                    end: Time::from_secs(60),
                    reason: Some("panic".to_owned()),
                }),
                HistoryEntry::Reservation(ResvSpan {
                    name: "team".to_owned(),
                    start: Time::from_secs(10),
                    end: Time::from_secs(80),
                    nodes: vec!["n0".to_owned()],
                }),
                // Closed reservation matching a live maintenance reservation maps to PLND Down.
                HistoryEntry::Reservation(ResvSpan {
                    name: "maint".to_owned(),
                    start: Time::from_secs(72),
                    end: Time::from_secs(76),
                    nodes: vec!["n1".to_owned()],
                }),
                // Unknown node ignored safely.
                HistoryEntry::Node(NodeSpan {
                    node: "ghost".to_owned(),
                    kind: NodeSpanKind::Down,
                    start: Time::from_secs(0),
                    end: Time::from_secs(100),
                    reason: None,
                }),
            ],
        );

        let mut node_spans = BTreeMap::new();
        node_spans.insert(
            NodeIdx(0),
            OpenNodeSpan {
                kind: NodeSpanKind::Drain,
                start: Time::from_secs(0),
                reason: Some("upgrade".to_owned()),
            },
        );
        node_spans.insert(
            NodeIdx(1),
            OpenNodeSpan {
                kind: NodeSpanKind::Quarantine,
                start: Time::from_secs(80),
                reason: Some("ecc".to_owned()),
            },
        );
        let reservations = vec![
            Reservation {
                name: "team".to_owned(),
                period: Period {
                    from: Time::from_secs(20),
                    until: Time::from_secs(50),
                    every: None,
                },
                nodes: vec!["n1".to_owned()],
                maintenance: false,
                ..Reservation::default()
            },
            Reservation {
                name: "maint".to_owned(),
                period: Period {
                    from: Time::from_secs(40),
                    until: Time::from_secs(70),
                    every: None,
                },
                nodes: vec!["n1".to_owned()],
                maintenance: true,
                ..Reservation::default()
            },
        ];
        let snap = Snapshot {
            now: Time::from_secs(100),
            names: Names {
                cluster: "lab".to_owned(),
                nodes: Arc::new(vec!["n0".to_owned(), "n1".to_owned()]),
                partitions: Arc::default(),
                gres: Arc::default(),
            },
            nodes: vec![
                Some(Arc::new(NodeConfig::simple("n0", 4, 1, 4000))),
                Some(Arc::new(NodeConfig::simple("n1", 4, 1, 4000))),
            ],
            reservations,
            node_spans,
        };
        let mut finished = running_job(1, NodeIdx(0), 1, 1000, 30);
        finished.state = JobState::Completed;
        finished.end = Some(Time::from_secs(40));
        store.append_history(&finished);
        let ticket = store.commit();
        while store.durable() < ticket {
            std::thread::yield_now();
        }
        let mut live_jobs = JobTable::default();
        live_jobs.insert(running_job(2, NodeIdx(1), 2, 2000, 45));

        let filter = ReportFilter {
            start: Time::from_secs(0),
            end: Time::from_secs(100),
            sizes: Vec::new(),
        };
        let viewer = Viewer::new(&Caller::from(Cred::default()), true);
        let view = report(
            &snap,
            &live_jobs,
            &store.history(),
            &store.node_history(),
            &filter,
            &viewer,
        )?;

        // CPU exact accounting:
        // n0: alloc = 10, down = [20,30)=40 + [30,40)=30 + [40,60)=80 -> 150,
        //     plnd_down = [0,20)=80 + [60,100)=160 -> 240, planned = 0, idle = 0.
        // n1: alloc = 110 ([45,100) * 2), down = [80,100)*2 = 40,
        //     plnd_down = [40,45)*4 + [45,70)*2 + [72,76)*2 = 78,
        //     planned = [20,40)*4 = 80, idle = [0,20)*4 + [70,72)*2 + [76,80)*2 = 92.
        // Totals: alloc=120, down=190, plnd_down=318, planned=80, reported=800 (idle=92).
        let (alloc, down, plnd_down, planned, reported) =
            tres_at(&view, "cpu").ok_or("missing cpu")?;
        assert_eq!(
            (alloc, down, plnd_down, planned, reported),
            (120, 190, 318, 80, 800)
        );
        assert_eq!(
            alloc + down + plnd_down + planned + (reported - alloc - down - plnd_down - planned),
            reported
        );

        // mem follows the exact same 1000 MB/CPU ratio.
        assert_eq!(
            tres_at(&view, "mem"),
            Some((120_000, 190_000, 318_000, 80_000, 800_000))
        );
        // node: n0 alloc=10, down=30, plnd_down=60;
        //       n1 alloc=55, down=0, plnd_down=5, planned=20; totals: (65, 30, 65, 20, 200).
        assert_eq!(tres_at(&view, "node"), Some((65, 30, 65, 20, 200)));
        Ok(())
    }

    #[test]
    fn subsecond_jobs_and_spans_conserve_reported_without_underflow()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let mut store = open_store(dir.path())?;
        commit_history(
            &mut store,
            &[HistoryEntry::Node(NodeSpan {
                node: "n0".to_owned(),
                kind: NodeSpanKind::Down,
                start: Time(0),
                end: Time(10_000),
                reason: None,
            })],
        );
        for (id, start_ms, end_ms) in [(1, 0, 1500), (2, 2000, 3500)] {
            let mut job = running_job(id, NodeIdx(0), 1, 1000, 0);
            job.submit = Time(start_ms);
            job.eligible = Time(start_ms);
            job.start = Some(Time(start_ms));
            job.end = Some(Time(end_ms));
            job.state = JobState::Completed;
            store.append_history(&job);
        }
        let ticket = store.commit();
        while store.durable() < ticket {
            std::thread::yield_now();
        }
        let snap = Snapshot {
            now: Time(10_000),
            names: Names {
                cluster: "lab".to_owned(),
                nodes: Arc::new(vec!["n0".to_owned()]),
                partitions: Arc::default(),
                gres: Arc::default(),
            },
            nodes: vec![Some(Arc::new(NodeConfig::simple("n0", 1, 1, 1000)))],
            reservations: Vec::new(),
            node_spans: BTreeMap::new(),
        };
        let viewer = Viewer::new(&Caller::from(Cred::default()), true);
        let view = report(
            &snap,
            &JobTable::default(),
            &store.history(),
            &store.node_history(),
            &ReportFilter {
                start: Time(0),
                end: Time(10_000),
                sizes: Vec::new(),
            },
            &viewer,
        )?;
        let (alloc, down, plnd_down, planned, reported) =
            tres_at(&view, "cpu").ok_or("missing cpu")?;
        assert_eq!(
            (alloc, down, plnd_down, planned, reported),
            (2, 7, 0, 0, 10)
        );
        assert!(alloc + down + plnd_down + planned <= reported);
        Ok(())
    }

    #[test]
    fn reversed_window_and_future_open_span_return_zero_without_underflow()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let store = open_store(dir.path())?;
        let mut node_spans = BTreeMap::new();
        node_spans.insert(
            NodeIdx(0),
            OpenNodeSpan {
                kind: NodeSpanKind::Soak,
                start: Time::from_secs(200),
                reason: None,
            },
        );
        let snap = Snapshot {
            now: Time::from_secs(100),
            names: Names {
                cluster: "lab".to_owned(),
                nodes: Arc::new(vec!["n0".to_owned()]),
                partitions: Arc::default(),
                gres: Arc::default(),
            },
            nodes: vec![Some(Arc::new(NodeConfig::simple("n0", 2, 1, 1000)))],
            reservations: Vec::new(),
            node_spans,
        };
        let viewer = Viewer::new(&Caller::from(Cred::default()), true);
        let jobs = JobTable::default();
        let reversed = report(
            &snap,
            &jobs,
            &store.history(),
            &store.node_history(),
            &ReportFilter {
                start: Time::from_secs(90),
                end: Time::from_secs(50),
                sizes: Vec::new(),
            },
            &viewer,
        )?;
        assert_eq!(tres_at(&reversed, "cpu"), Some((0, 0, 0, 0, 0)));

        let future = report(
            &snap,
            &jobs,
            &store.history(),
            &store.node_history(),
            &ReportFilter {
                start: Time::from_secs(0),
                end: Time::from_secs(100),
                sizes: Vec::new(),
            },
            &viewer,
        )?;
        assert_eq!(tres_at(&future, "cpu"), Some((0, 0, 0, 0, 200)));
        Ok(())
    }
}
