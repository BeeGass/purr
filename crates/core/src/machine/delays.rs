//! Live warnings are diagnostic, capped, and have no effect on ownership.

use super::Core;
use crate::ids::{NodeIdx, Run};
use crate::job::JobState;
use crate::msg::GpuReport;
use crate::work::{Notice, Symptom, Warning, clock_sample};

impl Core {
    pub(super) fn forget_clocks(&mut self, job: &crate::job::Job) {
        if self.cfg.params.node.slow.clock_mhz != 0
            && let Some(alloc) = &job.alloc
        {
            for grant in &alloc.nodes {
                self.links[grant.node.idx()]
                    .low_clocks
                    .retain(|(run, _), _| run.job != job.id);
            }
        }
    }

    pub(super) fn warn_slow(&mut self, node: NodeIdx, run: Run, symptom: Symptom) {
        let Some(job) = self.job(run.job) else { return };
        if !symptom.exceeds(self.cfg.params.node.slow)
            || job.run() != run
            || job.state != JobState::Running
            || job.ending.is_some()
            || !self.on_node[node.idx()].contains(&run.job)
            || job.work.as_ref().is_some_and(|w| !w.pause.nodes.is_empty())
        {
            return;
        }
        let duplicate = |old: &Warning| {
            old.node == node
                && match (old.symptom, symptom) {
                    (Symptom::Clock(a, _), Symptom::Clock(b, _)) => a == b,
                    (Symptom::Launch(a, _), Symptom::Launch(b, _))
                    | (Symptom::Fence(a, _), Symptom::Fence(b, _)) => a == b,
                    _ => false,
                }
        };
        if job
            .work
            .as_ref()
            .is_some_and(|w| w.warnings.len() >= 64 || w.warnings.iter().any(duplicate))
        {
            return;
        }
        let warning = Warning {
            node,
            at: self.now,
            symptom,
        };
        let mut work = job.work.clone().unwrap_or_default();
        work.warnings.push(warning);
        self.record_work(run, work, Notice::Delayed(warning));
        self.log(format!(
            "{} on {} for {run}: {symptom:?}",
            symptom.label(),
            self.st.node_names[node.idx()]
        ));
    }

    pub(super) fn warn_clocks(&mut self, node: NodeIdx, report: &mut GpuReport) {
        if self.cfg.params.node.slow.clock_mhz == 0 {
            return;
        }
        let previous = std::mem::take(&mut self.links[node.idx()].low_clocks);
        for observed in &report.runs {
            if observed.busy < 50 || observed.frozen {
                continue;
            }
            let run = observed.run;
            let Some(job) = self.job(run.job).filter(|j| {
                j.run() == run
                    && j.state == JobState::Running
                    && j.ending.is_none()
                    && j.work.as_ref().is_none_or(|w| w.pause.nodes.is_empty())
                    && self.on_node[node.idx()].contains(&run.job)
            }) else {
                continue;
            };
            let Some(resources) = job
                .alloc
                .as_ref()
                .and_then(|a| a.nodes.iter().find(|r| r.node == node))
            else {
                continue;
            };
            for used in &observed.memory {
                let device = used.device;
                if !resources.devices.iter().any(|d| d.device == device) {
                    continue;
                }
                let Some(Some(card)) = report.devices.get_mut(usize::from(device)) else {
                    continue;
                };
                let symptom = Symptom::Clock(device, card.clock_mhz);
                if !symptom.exceeds(self.cfg.params.node.slow) {
                    continue;
                }
                let key = (run, device);
                let sample = clock_sample(self.now, previous.get(&key).copied());
                self.links[node.idx()].low_clocks.insert(key, sample);
                if sample.1 >= 3 {
                    card.slowed = true;
                    self.warn_slow(node, run, symptom);
                }
            }
        }
    }
}
