//! Compare the choices of site policies at identical log positions. A
//! proposed start is never installed in the factual trajectory. The next
//! position includes all of the intervening real grants and releases.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

use purr_core::cluster::ClusterConfig;
use purr_core::event::Event;
use purr_core::ids::Run;
use purr_core::job::{Alloc, JobState};
use purr_core::machine::Core;
use purr_core::state::State;
use purr_core::time::Time;
use purr_store::timeline::Timeline;

mod continuous;

#[derive(Default)]
struct Choices {
    /// Observations are independent, so count first opportunities only.
    first: BTreeMap<Run, (Time, u32, i64)>,
    cpu: BTreeMap<u32, u64>,
    proposals: u64,
    same: u64,
    gpu: f64,
    busy_us: u128,
}

impl Choices {
    fn choice(
        &mut self,
        state: &State,
        run: Run,
        at: Time,
        allocation: &Alloc,
        config: &ClusterConfig,
    ) {
        let Some(job) = state.jobs.get(run.job) else {
            return;
        };
        let uid = job.spec.cred.uid;
        self.proposals += 1;
        self.first
            .entry(run)
            .or_insert((at, uid, (at - job.submit).0.max(0)));
        *self.cpu.entry(uid).or_default() += u64::from(allocation.cpus());
        for endpoint in &allocation.nodes {
            let Some(name) = state.node_names.get(endpoint.node.idx()) else {
                continue;
            };
            let Some(node) = config.nodes.iter().find(|n| n.name == *name) else {
                continue;
            };
            for device in &endpoint.devices {
                if let Some(card) = node.devices.get(usize::from(device.device))
                    && card.kind == "gpu"
                {
                    self.gpu += f64::from(device.units) / f64::from(card.units.max(1));
                }
            }
        }
    }

    fn summary(&self, name: &str, users: &BTreeSet<u32>, windows: u64, out: &mut String) {
        let mut waits: Vec<_> = self.first.values().map(|x| x.2).collect();
        waits.sort_unstable();
        let sum = self.cpu.values().map(|n| *n as f64).sum::<f64>();
        let squares = self.cpu.values().map(|n| (*n as f64).powi(2)).sum::<f64>();
        let fairness = if squares == 0.0 {
            0.0
        } else {
            sum * sum / (users.len() as f64 * squares)
        };
        let wait = |q| {
            if waits.is_empty() {
                "-".to_owned()
            } else {
                super::quantile(&waits, q).to_string()
            }
        };
        let average = self.gpu / windows.max(1) as f64;
        let _ = writeln!(
            out,
            "{name}\t{}\t{}\t{}\t{}\t{}\t{fairness:.6}\t{average:.3}",
            self.first.len(),
            self.proposals,
            self.same,
            wait(0.50),
            wait(0.95)
        );
    }
}

fn stamp(event: &Event) -> Option<Time> {
    match event {
        Event::Held { at, .. } => *at,
        Event::Eligible { at, .. }
        | Event::Submitted { at, .. }
        | Event::Started { at, .. }
        | Event::Ending { at, .. }
        | Event::NodeDone { at, .. }
        | Event::Finished { at, .. }
        | Event::Requeued { at, .. }
        | Event::Suspended { at, .. }
        | Event::Resumed { at, .. }
        | Event::NodeSeen { at, .. }
        | Event::ScopeOpened { at, .. }
        | Event::ScopeEnded { at, .. }
        | Event::Work { at, .. }
        | Event::Undone { at, .. }
        | Event::GpuProfile { at, .. }
        | Event::PowerProfile { at, .. } => Some(*at),
        Event::Named(_, _)
        | Event::Changed { .. }
        | Event::Purged(_)
        | Event::NodeSet { .. }
        | Event::PartitionSet { .. }
        | Event::Reprioritized(_)
        | Event::Layouts(_)
        | Event::ScopeResumed { .. }
        | Event::ScopeSpent { .. }
        | Event::ScopesForgotten { .. }
        | Event::Reserved(_)
        | Event::Unreserved(_)
        | Event::Accounts(_)
        | Event::Relicensed { .. }
        | Event::Service(_)
        | Event::Sweep { .. }
        | Event::Routed { .. }
        | Event::Artifact(_)
        | Event::Phase { .. }
        | Event::Accrual(_)
        | Event::Mail(_)
        | Event::Reboot(_, _)
        | Event::MemoryReleased(_, _)
        | Event::Crontab(_)
        | Event::Trigger(_)
        | Event::SuspendUpdated { .. }
        | Event::EpochFence { .. }
        | Event::DynamicNode(_)
        | Event::Ecosystem(_)
        | Event::JobResized { .. }
        | Event::PartitionConfigUpdated { .. } => None,
    }
}

struct Comparison {
    recorded: Choices,
    proposed: Vec<Choices>,
    users: BTreeSet<u32>,
    windows: u64,
    nodes: u64,
}

impl Comparison {
    fn probe(
        &mut self,
        state: &State,
        now: Time,
        observed: &BTreeMap<Run, Vec<u32>>,
        configs: &[(String, ClusterConfig)],
    ) -> Result<(), String> {
        let pending = state.jobs.iter().filter(|j| j.state == JobState::Pending);
        let mut any = false;
        for job in pending {
            any = true;
            self.users.insert(job.spec.cred.uid);
        }
        if !any {
            return Ok(());
        }
        self.windows += 1;
        for ((_, cfg), result) in configs.iter().zip(&mut self.proposed) {
            let grants = Core::historical_starts(cfg.clone(), state.clone(), now)
                .map_err(|e| e.to_string())?;
            for grant in grants {
                let job = state.jobs.get(grant.job).ok_or("unknown proposal")?;
                let run = job.run();
                if observed.get(&run).is_some_and(|nodes| {
                    grant
                        .alloc
                        .nodes
                        .iter()
                        .map(|n| n.node.0)
                        .eq(nodes.iter().copied())
                }) {
                    result.same += 1;
                }
                result.choice(state, run, now, &grant.alloc, cfg);
            }
        }
        Ok(())
    }
}

fn compare(trace: Timeline, configs: &[(String, ClusterConfig)]) -> Result<String, String> {
    let mut result = Comparison {
        recorded: Choices::default(),
        proposed: configs.iter().map(|_| Choices::default()).collect(),
        users: BTreeSet::new(),
        windows: 0,
        nodes: 0,
    };
    let mut state = trace.initial;
    let before = state.applied;
    let mut now = Time(0);
    let mut last = 0;
    for batch in trace.batches {
        last = batch.last;
        let mut i = 0;
        while i < batch.events.len() {
            let (time, event) = &batch.events[i];
            if let Some(t) = time.or_else(|| stamp(event)) {
                now = now.max(t);
            }
            if let Event::Started { at, .. } = event {
                // A scheduling pass can start several jobs with one timestamp.
                // Do not give a later component a view containing half a group.
                let mut recorded = BTreeMap::new();
                let mut end = i;
                while let Some((
                    _,
                    Event::Started {
                        run, at: t, alloc, ..
                    },
                )) = batch.events.get(end)
                {
                    if t != at {
                        break;
                    }
                    recorded.insert(
                        *run,
                        alloc.nodes.iter().map(|a| a.node.0).collect::<Vec<_>>(),
                    );
                    result
                        .recorded
                        .choice(&state, *run, *at, alloc, &configs[0].1);
                    result.recorded.same += 1;
                    end += 1;
                }
                result.probe(&state, now, &recorded, configs)?;
                for (_, e) in &batch.events[i..end] {
                    state.apply(e).map_err(|e| e.to_string())?;
                }
                i = end;
            } else {
                match event {
                    Event::NodeSet { .. } => result.nodes += 1,
                    Event::NodeDone { report, .. } => {
                        result.recorded.busy_us += u128::from(report.usage.gpu_us);
                    }
                    Event::Named(_, _)
                    | Event::Submitted { .. }
                    | Event::Started { .. }
                    | Event::Ending { .. }
                    | Event::Finished { .. }
                    | Event::Requeued { .. }
                    | Event::Held { .. }
                    | Event::Changed { .. }
                    | Event::Suspended { .. }
                    | Event::Resumed { .. }
                    | Event::Purged(_)
                    | Event::NodeSeen { .. }
                    | Event::PartitionSet { .. }
                    | Event::Reprioritized(_)
                    | Event::Layouts(_)
                    | Event::ScopeOpened { .. }
                    | Event::ScopeEnded { .. }
                    | Event::ScopeResumed { .. }
                    | Event::ScopeSpent { .. }
                    | Event::ScopesForgotten { .. }
                    | Event::Reserved(_)
                    | Event::Unreserved(_)
                    | Event::Accounts(_)
                    | Event::Relicensed { .. }
                    | Event::Undone { .. }
                    | Event::Work { .. }
                    | Event::Service(_)
                    | Event::Sweep { .. }
                    | Event::GpuProfile { .. }
                    | Event::PowerProfile { .. }
                    | Event::Routed { .. }
                    | Event::Artifact(_)
                    | Event::Phase { .. }
                    | Event::Accrual(_)
                    | Event::Eligible { .. }
                    | Event::Mail(_)
                    | Event::Reboot(_, _)
                    | Event::MemoryReleased(_, _)
                    | Event::Crontab(_)
                    | Event::Trigger(_)
                    | Event::SuspendUpdated { .. }
                    | Event::EpochFence { .. }
                    | Event::DynamicNode(_)
                    | Event::Ecosystem(_)
                    | Event::JobResized { .. }
                    | Event::PartitionConfigUpdated { .. } => {}
                }
                state.apply(event).map_err(|e| e.to_string())?;
                i += 1;
            }
        }
        // A decision where no job started also matters. Evaluate the
        // remaining queue once after the final event in this commit.
        if !batch.events.is_empty()
            && !matches!(batch.events.last(), Some((_, Event::Started { .. })))
        {
            result.probe(&state, now, &BTreeMap::new(), configs)?;
        }
    }
    if state.applied == before {
        return Err("there are no retained events".into());
    }
    let mut out = format!(
        "positions {}..{}  last commit {}  decision windows {}  node changes {}  recorded GPU busy us {}\n",
        before + 1,
        state.applied,
        last,
        result.windows,
        result.nodes,
        result.recorded.busy_us
    );
    out.push_str("policy\tunique_runs\tgrants\tsame_run_nodes\tp50_wait_ms\tp95_wait_ms\tCPU_Jain\tGPU_slots_per_window\n");
    result
        .recorded
        .summary("recorded", &result.users, result.windows, &mut out);
    for ((name, _), choices) in configs.iter().zip(&result.proposed) {
        choices.summary(name, &result.users, result.windows, &mut out);
    }
    out.push_str("Independent dispatches on the recorded queue. Wait is to the first opportunity. GPU slots are proposed allocations, not measured utilization.\n");
    Ok(out)
}

pub(super) fn command(args: &[String]) -> Result<String, String> {
    let usage = "usage: purr replay --events DIRECTORY [--continuous] CONFIG [CONFIG]";
    let (dir, paths) = args.split_first().ok_or(usage)?;
    let continuous = paths.first().is_some_and(|p| p == "--continuous");
    let paths = &paths[usize::from(continuous)..];
    if !(1..=2).contains(&paths.len()) || paths.iter().any(|p| p.starts_with("--")) {
        return Err(usage.into());
    }
    let mut configs = Vec::new();
    for (name, path) in super::short(paths).into_iter().zip(paths) {
        let cfg = purr_conf::load(Path::new(path)).map_err(|e| e.to_string())?;
        if let Some(notice) = cfg.notices.first() {
            return Err(format!("{name}: {notice}"));
        }
        configs.push((name, cfg.cluster));
    }
    let root = Path::new(dir);
    let nested = root.join("purr");
    let source = if nested.is_dir() {
        nested.as_path()
    } else {
        root
    };
    let trace = Timeline::read(source).map_err(|e| e.to_string())?;
    if continuous {
        continuous::compare(trace, &configs)
    } else {
        compare(trace, &configs)
    }
}
