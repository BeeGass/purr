//! What `sreport` adds up: the resources that jobs held in a period, from the records and the
//! jobs in memory. Every attempt of a job counts, since each held what it was given.

use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;

use purr_core::acct::{Tres, tres_of};
use purr_core::cluster::NodeConfig;
use purr_core::job::Job;
use purr_core::reserve::Reservation;
use purr_core::state::JobTable;
use purr_core::time::Time;
use purr_core::view::accounting::{Held, ReportFilter, ReportView, Reserved, Sizes};
use purr_core::view::{HistoryFilter, Names};
use purr_store::History;

use crate::sight::Viewer;

/// No reservation that repeats is followed further within one report.
const OCCURRENCES: usize = 100_000;

/// What a report needs of the state besides the jobs, taken at one instant.
pub(crate) struct Snapshot {
    pub(crate) now: Time,
    pub(crate) names: Names,
    pub(crate) nodes: Vec<Option<Arc<NodeConfig>>>,
    pub(crate) reservations: Vec<Reservation>,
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

struct Tally<'a> {
    view: &'a Snapshot,
    start: Time,
    end: Time,
    sizes: &'a [u32],
    held: BTreeMap<(String, u32), Seconds>,
    classes: BTreeMap<(String, u32), (u64, u64)>,
    occurrences: Vec<Occurrence>,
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

/// Adds up a report from the records and from the jobs that are not over.
pub(crate) fn report(
    view: &Snapshot,
    jobs: &JobTable,
    history: &History,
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
    };
    tally.reservations();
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
    Ok(ReportView {
        cluster: view.names.cluster.clone(),
        start: filter.start,
        end,
        tres: names,
        configured,
        held,
        sizes,
        reservations,
    })
}
