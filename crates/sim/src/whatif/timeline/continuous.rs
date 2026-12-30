//! A single scheduler per policy, advancing on exogenous inputs, its own
//! timers and its own releases. Actual starts and completions are labels
//! for fixed demand. They never repair a divergent queue.

mod metrics;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::fmt::Write as _;

use metrics::Metrics;
use purr_core::acct::Change;
use purr_core::cluster::ClusterConfig;
use purr_core::event::Event;
use purr_core::ids::{JobId, Run};
use purr_core::job::{EndCause, Exit, JobState, NodeEnd};
use purr_core::machine::Historical;
use purr_core::msg::JobChange;
use purr_core::scope::End;
use purr_core::spec::JobSpec;
use purr_core::state::State;
use purr_core::time::{Span, Time};
use purr_store::timeline::Timeline;

#[derive(Default)]
struct Demand {
    uid: u32,
    submit: Time,
    start: Option<Time>,
    runtime: Option<Span>,
    end: NodeEnd,
    exit: Exit,
    fields: Vec<(String, String)>,
    cancelled: bool,
    interrupted: bool,
}

impl Demand {
    fn new(spec: &JobSpec, submit: Time, start: Option<Time>) -> Result<Self, String> {
        if spec.service.is_some()
            || spec.pricing.is_some()
            || spec.dispatch.is_some()
            || spec.stall_after.is_some()
            || spec.movable
            || spec.save_and_yield
        {
            return Err("continuous replay cannot infer services, spot prices, federation or checkpoint decisions".into());
        }
        Ok(Self {
            uid: spec.cred.uid,
            submit,
            start,
            ..Self::default()
        })
    }

    fn observed(&mut self, state: JobState, exit: Exit, at: Time) -> Result<(), String> {
        let Some(start) = self.start else {
            return Ok(());
        };
        if start > at {
            return Err("negative observed runtime".into());
        }
        // A policy stop or a physical failure is no observation of how
        // long the workload would have run on a different grant.
        if self.interrupted {
            return Ok(());
        }
        self.end = match state {
            JobState::Completed => NodeEnd::Ended,
            JobState::Failed => NodeEnd::BadJob,
            JobState::Timeout => NodeEnd::TimeLimit,
            JobState::OutOfMemory => NodeEnd::OutOfMemory,
            JobState::NodeFail => NodeEnd::Lost,
            JobState::Cancelled if self.cancelled => return Ok(()),
            JobState::Cancelled => NodeEnd::ClientGone,
            _ => return Err(format!("unsupported observed running outcome {state:?}")),
        };
        self.exit = exit;
        self.runtime = Some(at - start);
        Ok(())
    }
}

struct Archive {
    prefix: State,
    jobs: BTreeMap<JobId, Demand>,
    inputs: Vec<(Time, Event)>,
    from: Time,
    stop: Time,
    imputed: u64,
    observations: u64,
    busy_us: u128,
}

fn stamp(at: Option<Time>, e: &Event) -> Option<Time> {
    at.or_else(|| super::stamp(e)).or_else(|| match e {
        Event::NodeSet { status, .. } => status.reason.as_ref().map(|r| r.at),
        Event::Accounts(change) => match **change {
            Change::ResetAll(t) => Some(t),
            Change::Used(ref usage) => Some(usage.at),
            _ => None,
        },
        _ => None,
    })
}

impl Archive {
    fn prefix_holds(&self, cfg: &ClusterConfig) -> Result<Metrics, String> {
        let mut result = Metrics::default();
        for job in self.prefix.jobs.iter().filter(|j| j.holds_resources()) {
            let alloc = job.alloc.as_ref().ok_or("prefix owner has no allocation")?;
            if job.ending.is_some()
                || job.suspended.is_some()
                || job.suspended_for.0 != 0
                || alloc.guest
            {
                return Err(format!("unsupported active prefix owner {}", job.id));
            }
            for (rank, node) in alloc.nodes.iter().enumerate() {
                if job.active.contains(rank) {
                    result.hold(self, cfg, job.run(), rank as u32, node, self.from)?;
                }
            }
        }
        Ok(result)
    }

    fn read(trace: Timeline, cfg: &ClusterConfig) -> Result<(Self, Metrics), String> {
        let mut events = trace.batches.into_iter().flat_map(|b| b.events).peekable();
        let mut leading = Vec::new();
        let from = loop {
            let Some((time, event)) = events.peek() else {
                return Err("no timed events".into());
            };
            if let Some(t) = stamp(*time, event) {
                break t;
            }
            leading.extend(events.next());
        };
        let mut archive = Self {
            prefix: trace.initial,
            jobs: BTreeMap::new(),
            inputs: Vec::new(),
            from,
            stop: from,
            imputed: 0,
            observations: 0,
            busy_us: 0,
        };
        for j in archive.prefix.jobs.iter().filter(|j| j.end.is_none()) {
            archive
                .jobs
                .insert(j.id, Demand::new(&j.spec, j.submit, j.start)?);
        }
        let mut recorded = archive.prefix_holds(cfg)?;
        for (time, event) in leading.into_iter().chain(events) {
            let at = stamp(time, &event);
            let now = at.unwrap_or(archive.stop);
            if now < archive.stop || now.is_far() || now.0 < 0 {
                return Err("nonmonotone or invalid archive time in continuous replay".into());
            }
            archive.stop = now;
            let external = match &event {
                Event::Named(..) => {
                    // Seed every stable index before a candidate configuration
                    // appends names of its own. Presence still requires NodeSeen.
                    archive.prefix.apply(&event).map_err(|e| e.to_string())?;
                    false
                }
                Event::Submitted {
                    first, tasks, spec, ..
                } => {
                    for offset in 0..tasks.len().max(1) {
                        let id = JobId(
                            first
                                .0
                                .checked_add(offset as u32)
                                .ok_or("job ID overflow")?,
                        );
                        archive.jobs.insert(id, Demand::new(spec, now, None)?);
                    }
                    true
                }
                Event::Started { run, alloc, .. } => {
                    if alloc.guest {
                        return Err("unsupported historical guest grant".into());
                    }
                    let job = archive.jobs.get_mut(&run.job).ok_or("missing admission")?;
                    job.start = Some(now);
                    recorded.started(job, *run, now)?;
                    for (rank, node) in alloc.nodes.iter().enumerate() {
                        recorded.hold(&archive, cfg, *run, rank as u32, node, now)?;
                    }
                    false
                }
                Event::NodeDone { rank, report, .. } => {
                    archive.busy_us += u128::from(report.usage.gpu_us);
                    recorded.release(report.run, *rank, now)?;
                    false
                }
                Event::Ending {
                    run,
                    cause: EndCause::Cancelled(_),
                    ..
                } => {
                    archive
                        .jobs
                        .get_mut(&run.job)
                        .ok_or("missing cancelled run")?
                        .cancelled = true;
                    true
                }
                Event::Ending {
                    run,
                    cause: EndCause::ScopeEnded | EndCause::NodeFail | EndCause::UsageLimit,
                    ..
                } => {
                    archive
                        .jobs
                        .get_mut(&run.job)
                        .ok_or("missing interrupted job")?
                        .interrupted = true;
                    false
                }
                Event::Finished {
                    run,
                    state,
                    exit,
                    by,
                    ..
                } => {
                    let j = archive
                        .jobs
                        .get_mut(&run.job)
                        .ok_or("missing completed job")?;
                    let withdrawn = *state == JobState::Cancelled && by.is_some() && !j.cancelled;
                    j.cancelled |= withdrawn;
                    j.observed(*state, *exit, now)?;
                    recorded.outcomes[*state as usize] += 1;
                    withdrawn
                }
                Event::Changed {
                    job,
                    change: JobChange::Outcome(fields),
                    ..
                } => {
                    if let Some(j) = archive.jobs.get_mut(job) {
                        j.fields.extend(fields.iter().cloned());
                    }
                    false
                }
                Event::Artifact(info) => {
                    archive
                        .jobs
                        .get_mut(&info.run.job)
                        .ok_or("missing artifact job")?
                        .fields
                        .extend(info.fields());
                    false
                }
                Event::Accounts(change) if matches!(**change, Change::Used(_)) => {
                    recorded.charges += 1;
                    false
                }
                Event::ScopeEnded {
                    why: End::Won(_), ..
                }
                | Event::Ending { .. }
                | Event::Purged(_)
                | Event::Reprioritized(_)
                | Event::Accrual(_)
                | Event::Eligible { .. }
                | Event::Mail(_)
                | Event::Reboot(..)
                | Event::MemoryReleased(..)
                | Event::Crontab(_)
                | Event::Trigger(_)
                | Event::Layouts(_)
                | Event::ScopeSpent { .. } => false,
                Event::Accounts(_)
                | Event::Reserved(_)
                | Event::Unreserved(_)
                | Event::NodeSeen { .. }
                | Event::NodeSet { .. }
                | Event::PartitionSet { .. }
                | Event::Held { .. }
                | Event::Changed { .. }
                | Event::ScopeOpened { .. }
                | Event::ScopeEnded { .. }
                | Event::ScopeResumed { .. }
                | Event::ScopesForgotten { .. } => true,
                Event::Requeued { .. }
                | Event::Suspended { .. }
                | Event::Resumed { .. }
                | Event::Relicensed { .. }
                | Event::Undone { .. }
                | Event::Service(_)
                | Event::Sweep { .. }
                | Event::Routed { .. }
                | Event::SuspendUpdated { .. }
                | Event::EpochFence { .. }
                | Event::DynamicNode(_)
                | Event::Ecosystem(_)
                | Event::JobResized { .. }
                | Event::PartitionConfigUpdated { .. } => {
                    let unsupported = match event {
                        Event::Requeued { .. } => "requeue",
                        Event::Suspended { .. }
                        | Event::Resumed { .. }
                        | Event::SuspendUpdated { .. } => "suspension",
                        Event::Relicensed { .. } => "licence change",
                        Event::Undone { .. } => "undo",
                        Event::Service(_) => "service",
                        Event::Sweep { .. } => "sweep",
                        Event::EpochFence { .. } => "HA epoch fence",
                        Event::DynamicNode(_) => "dynamic node",
                        Event::Ecosystem(_) => "ecosystem",
                        Event::JobResized { .. } => "job resize",
                        Event::PartitionConfigUpdated { .. } => "partition update",
                        _ => "federation", // exhaustive-ok: remaining Event variants matched by outer arm
                    };
                    return Err(format!(
                        "unsupported {unsupported} transition at {} ms",
                        now.0
                    ));
                }
                Event::Work { .. }
                | Event::GpuProfile { .. }
                | Event::PowerProfile { .. }
                | Event::Phase { .. } => {
                    archive.observations += 1;
                    false
                }
            };
            if external {
                archive.imputed += u64::from(at.is_none());
                archive.inputs.push((now, event));
            }
        }
        if archive.jobs.is_empty() {
            return Err("no retained workload".into());
        }
        Ok((archive, recorded))
    }
}

struct Policy<'a> {
    archive: &'a Archive,
    cfg: &'a ClusterConfig,
    core: Historical,
    // Synthetic reports can go stale after a cancel, down or scope end.
    releases: BTreeMap<(Time, Run), bool>,
    stats: Metrics,
}

impl Policy<'_> {
    fn started(&mut self, run: Run) -> Result<(), String> {
        let j = self.core.state().jobs.get(run.job).ok_or("missing grant")?;
        let demand = self.archive.jobs.get(&run.job).ok_or("unknown attempt")?;
        let start = j.start.ok_or("grant has no start")?;
        let (end, timeout) =
            Historical::release(start, demand.runtime, j.limit + self.cfg.params.over_time);
        if end <= self.archive.stop {
            self.releases
                .insert((end.max(self.archive.from), run), timeout);
        }
        Ok(())
    }

    fn drain(&mut self, now: Time) -> Result<(), String> {
        while let Some((&(at, run), &timeout)) = self.releases.first_key_value() {
            if at > now {
                break;
            }
            self.releases.pop_first();
            let job = self.archive.jobs.get(&run.job).ok_or("unknown release")?;
            if timeout {
                self.core
                    .complete(now, run, NodeEnd::TimeLimit, Exit::default(), &[]);
            } else {
                self.core.complete(now, run, job.end, job.exit, &job.fields);
            }
        }
        Ok(())
    }

    fn advance(&mut self, now: Time) -> Result<(), String> {
        for event in self.core.settle(now).map_err(|e| e.to_string())? {
            match event {
                Event::Started { run, alloc, .. } => {
                    if alloc.guest {
                        return Err("unsupported alternative guest grant".into());
                    }
                    let demand = self.archive.jobs.get(&run.job).ok_or("unknown job")?;
                    self.stats.started(demand, run, now)?;
                    for (rank, node) in alloc.nodes.iter().enumerate() {
                        self.stats
                            .hold(self.archive, self.cfg, run, rank as u32, node, now)?;
                    }
                    self.started(run)?;
                }
                Event::Ending { run, cause, .. } => {
                    if matches!(cause, EndCause::Requeue { .. } | EndCause::Yield) {
                        return Err(format!(
                            "no fixed demand for displaced alternative run {run}"
                        ));
                    }
                    self.releases.insert((now, run), false);
                }
                Event::NodeDone { rank, report, .. } => {
                    self.stats.release(report.run, rank, now)?;
                }
                Event::Finished { state, .. } => self.stats.outcomes[state as usize] += 1,
                Event::Accounts(change) if matches!(*change, Change::Used(_)) => {
                    self.stats.charges += 1;
                }
                Event::Requeued { run, .. } => {
                    return Err(format!("no fixed demand for retry after {run}"));
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn run(archive: &Archive, cfg: &ClusterConfig) -> Result<Metrics, String> {
        let mut world = Policy {
            archive,
            cfg,
            core: Historical::new(cfg.clone(), archive.prefix.clone(), archive.from),
            stats: archive.prefix_holds(cfg)?,
            releases: BTreeMap::new(),
        };
        for j in archive.prefix.jobs.iter().filter(|j| j.holds_resources()) {
            world.started(j.run())?;
        }
        let mut arrivals = archive.inputs.iter().peekable();
        let mut now = archive.from;
        let mut passes = 0;
        loop {
            // At equal times finish existing grants first, install all external
            // changes in archive order, then schedule. A zero duration grant
            // releases in a further pass at precisely this time.
            world.drain(now)?;
            while let Some((at, event)) = arrivals.peek() {
                if *at > now {
                    break;
                }
                world.stats.stale += u64::from(!world.core.input(now, event)?);
                arrivals.next();
            }
            world.advance(now)?;
            let timer = world.core.next_deadline().unwrap_or(Time::FAR);
            let input = arrivals.peek().map_or(Time::FAR, |(t, _)| *t);
            let report = world
                .releases
                .first_key_value()
                .map_or(Time::FAR, |((t, _), _)| *t);
            let next = timer.min(input).min(report).max(now);
            if next > archive.stop {
                break;
            }
            passes = if next == now { passes + 1 } else { 0 };
            if passes > archive.jobs.len().saturating_mul(3) + 16 {
                return Err("continuous replay failed to converge at a single timestamp".into());
            }
            now = next;
        }
        Ok(world.stats)
    }
}

pub(super) fn compare(
    trace: Timeline,
    configs: &[(String, ClusterConfig)],
) -> Result<String, String> {
    let (_, cfg) = configs.first().ok_or("no configurations")?;
    let (archive, recorded) = Archive::read(trace, cfg)?;
    let mut out = format!(
        "continuous fixed-runtime replay  window_ms {}..{}  jobs {}  imputed_inputs {}  ignored_samples {}  recorded_gpu_busy_us {}\n",
        archive.from.0,
        archive.stop.0,
        archive.jobs.len(),
        archive.imputed,
        archive.observations,
        archive.busy_us
    );
    out.push_str("policy\tstarts\tfinished\tpending\trunning\tp50_wait_ms\tp95_wait_ms\tCPU_ms_Jain\tCPU_alloc_pct\tGPU_alloc_pct\tunknown_runtime_starts\tstale_inputs\tcharges\tunmapped_devices");
    for state in JobState::ALL.into_iter().filter(|s| s.is_final()) {
        let _ = write!(out, "\t{}", state.name());
    }
    out.push('\n');
    recorded.summary("recorded", cfg, &archive, &mut out)?;
    for (name, cfg) in configs {
        let metrics = Policy::run(&archive, cfg).map_err(|e| format!("{name}: {e}"))?;
        metrics.summary(name, cfg, &archive, &mut out)?;
    }
    out.push_str("Grants feed later decisions. Fixed observed durations, wall-clock cancellations and historical admissions. Unmeasured runs hold until their limit or the window ends. Allocation percentages use installed capacity. Only the recorded reports measure physical activity.\n");
    Ok(out)
}
