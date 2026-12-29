//! Integrate actual holds by rank. A drain changes placement, never the
//! denominator. This makes lost capacity visible in both policy rows.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use super::{Archive, Demand};
use purr_core::cluster::ClusterConfig;
use purr_core::ids::Run;
use purr_core::job::{JobState, NodeAlloc};
use purr_core::time::Time;

struct Hold {
    uid: u32,
    at: Time,
    cpu: u32,
    gpu: f64,
}

#[derive(Default)]
pub(super) struct Metrics {
    held: BTreeMap<(Run, u32), Hold>,
    pub(super) starts: BTreeMap<Run, Time>,
    waits: Vec<i64>,
    cpu: BTreeMap<u32, f64>,
    pub(super) gpu_ms: f64,
    pub(super) outcomes: [u64; JobState::ALL.len()],
    pub(super) stale: u64,
    pub(super) charges: u64,
    unmapped_devices: u64,
    // Registry order and configuration-file order can differ. Resolve
    // each node once rather than scanning a large cluster for every GPU.
    devices: BTreeMap<u32, Option<usize>>,
}

impl Metrics {
    pub(super) fn hold(
        &mut self,
        archive: &Archive,
        cfg: &ClusterConfig,
        run: Run,
        rank: u32,
        node: &NodeAlloc,
        at: Time,
    ) -> Result<(), String> {
        let name = archive
            .prefix
            .node_names
            .get(node.node.idx())
            .ok_or("unknown allocation node")?;
        let mut gpu = 0.0;
        if !node.devices.is_empty() {
            let index = self
                .devices
                .entry(node.node.0)
                .or_insert_with(|| cfg.nodes.iter().position(|n| n.name == *name));
            let info = index.and_then(|i| cfg.nodes.get(i));
            for device in &node.devices {
                if let Some(card) = info.and_then(|n| n.devices.get(usize::from(device.device))) {
                    if card.kind == "gpu" {
                        gpu += f64::from(device.units) / f64::from(card.units.max(1));
                    }
                } else {
                    self.unmapped_devices += 1;
                }
            }
        }
        let uid = archive.jobs.get(&run.job).ok_or("missing job")?.uid;
        let item = Hold {
            uid,
            at,
            cpu: node.cpus,
            gpu,
        };
        if self.held.insert((run, rank), item).is_some() {
            return Err(format!("duplicate grant for {run} rank {rank}"));
        }
        Ok(())
    }

    pub(super) fn started(&mut self, job: &Demand, run: Run, at: Time) -> Result<(), String> {
        if self.starts.insert(run, at).is_some() || job.submit > at {
            return Err(format!("duplicate or premature grant for {run}"));
        }
        self.waits.push((at - job.submit).0);
        Ok(())
    }

    pub(super) fn release(&mut self, run: Run, rank: u32, at: Time) -> Result<(), String> {
        let Some(hold) = self.held.remove(&(run, rank)) else {
            return Err(format!("no grant for {run} rank {rank}"));
        };
        if hold.at > at {
            return Err(format!("negative hold for {run} rank {rank}"));
        }
        let ms = (at - hold.at).0 as f64;
        *self.cpu.entry(hold.uid).or_default() += f64::from(hold.cpu) * ms;
        self.gpu_ms += hold.gpu * ms;
        Ok(())
    }

    pub(super) fn summary(
        mut self,
        name: &str,
        cfg: &ClusterConfig,
        archive: &Archive,
        out: &mut String,
    ) -> Result<(), String> {
        let running = self
            .held
            .keys()
            .map(|(run, _)| run)
            .collect::<BTreeSet<_>>()
            .len();
        while let Some((&(run, rank), _)) = self.held.first_key_value() {
            self.release(run, rank, archive.stop)?;
        }
        let finished = self.outcomes.iter().sum::<u64>();
        let pending = archive
            .jobs
            .len()
            .checked_sub(running + finished as usize)
            .ok_or("unbalanced job counts")?;
        let users = archive
            .jobs
            .values()
            .map(|j| j.uid)
            .collect::<BTreeSet<_>>();
        let sum = self.cpu.values().sum::<f64>();
        let squares = self.cpu.values().map(|n| n * n).sum::<f64>();
        let fairness = if squares == 0.0 {
            "-".to_owned()
        } else {
            format!("{:.6}", sum * sum / (users.len() as f64 * squares))
        };
        self.waits.sort_unstable();
        let wait = |q| {
            if self.waits.is_empty() {
                "-".to_owned()
            } else {
                super::super::super::quantile(&self.waits, q).to_string()
            }
        };
        let span = (archive.stop - archive.from).0 as f64;
        let pct = |held: f64, capacity: f64| {
            if capacity == 0.0 || span == 0.0 {
                "-".to_owned()
            } else {
                format!("{:.3}", 100.0 * held / (span * capacity))
            }
        };
        let total = super::super::super::totals(cfg);
        let gpu = if self.unmapped_devices > 0 {
            "-".to_owned()
        } else {
            pct(self.gpu_ms, total.gpus)
        };
        let unknown = self
            .starts
            .keys()
            .filter(|r| {
                archive
                    .jobs
                    .get(&r.job)
                    .is_some_and(|j| j.runtime.is_none() && !j.cancelled)
            })
            .count();
        let _ = write!(
            out,
            "{name}\t{}\t{finished}\t{pending}\t{running}\t{}\t{}\t{fairness}\t{}\t{gpu}\t{unknown}\t{}\t{}\t{}",
            self.starts.len(),
            wait(0.50),
            wait(0.95),
            pct(sum, total.cpus),
            self.stale,
            self.charges,
            self.unmapped_devices
        );
        for state in JobState::ALL.into_iter().filter(|s| s.is_final()) {
            let _ = write!(out, "\t{}", self.outcomes[state as usize]);
        }
        out.push('\n');
        Ok(())
    }
}
