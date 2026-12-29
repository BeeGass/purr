//! The node attributes processes. The controller verifies each attempt and
//! device against the allocation, and persists only a completed run's mean.

use std::collections::{BTreeMap, BTreeSet};

use super::{Core, Timer};
use crate::event::Event;
use crate::ids::{NodeIdx, Run};
use crate::job::{EndCause, Job, NodeEnd};
use crate::pairing::{Load, Mean, Observation};
use crate::time::{Span, Time};

const FRESH: Span = Span::from_secs(5);

#[derive(Clone, Debug, Default)]
pub(super) struct Measurements {
    samples: BTreeMap<Run, Mean>,
    expires: Time,
}

impl Core {
    pub(super) fn forget_pressure(&mut self, node: NodeIdx) {
        if let Some(old) = self.links[node.idx()].measurements.take() {
            self.timers.remove(&(old.expires, Timer::GpuPressure(node)));
            self.sched.set_pressure(node, Vec::new());
        }
    }

    fn measured_owner(&self, node: NodeIdx, sample: Observation) -> bool {
        let Some(job) = self.st.jobs.get(sample.run.job) else {
            return false;
        };
        if job.run() != sample.run
            || job.suspended.is_some()
            || job.ending.is_some()
            || !self.partition_of(job).is_some_and(|p| p.gpu_pairing)
        {
            return false;
        }
        let Some(alloc) = &job.alloc else {
            return false;
        };
        let configured = self
            .node_config(node)
            .and_then(|n| n.devices.get(usize::from(sample.device)));
        configured.is_some_and(|d| d.kind == "gpu")
            && alloc.nodes.iter().enumerate().any(|(rank, a)| {
                a.node == node
                    && job.active.contains(rank)
                    && a.devices.iter().any(|d| d.device == sample.device)
            })
    }

    pub(super) fn observe_gpus(&mut self, node: NodeIdx, measured: &[Observation]) {
        if !self.cfg.params.node.gpu_pairing {
            return;
        }
        let Some(device_count) = self.node_config(node).map(|n| n.devices.len()) else {
            return;
        };
        let mut pressure: Vec<Option<Load>> = vec![None; device_count];
        let mut seen = BTreeSet::new();
        for &sample in measured.iter().take(16_384) {
            if !sample.load.valid()
                || !self.measured_owner(node, sample)
                || !seen.insert((sample.run, sample.device))
            {
                continue;
            }
            let total = &mut pressure[usize::from(sample.device)];
            total.get_or_insert_with(Load::default).combine(sample.load);
            let measurements = self.links[node.idx()]
                .measurements
                .get_or_insert_with(Default::default);
            measurements
                .samples
                .entry(sample.run)
                .or_default()
                .observe(sample.load);
        }
        self.sched.set_pressure(node, pressure);
        if let Some(m) = &mut self.links[node.idx()].measurements {
            let timer = Timer::GpuPressure(node);
            self.timers.remove(&(m.expires, timer));
            m.expires = self.now + FRESH;
            self.timer(self.now + FRESH, timer);
        }
    }

    pub(super) fn learn_gpus(&mut self, job: &Job) {
        if !self.cfg.params.node.gpu_pairing {
            return;
        }
        let mut measured = Mean::default();
        for a in job.alloc.iter().flat_map(|a| &a.nodes) {
            let Some(samples) = &mut self.links[a.node.idx()].measurements else {
                continue;
            };
            if let Some(mean) = samples
                .samples
                .remove(&job.run())
                .filter(|s| s.samples >= 2)
            {
                measured.observe(mean.load);
            }
        }
        if measured.samples > 0
            && job.node_end == NodeEnd::Ended
            && job.exit.success()
            && job
                .ending
                .as_ref()
                .is_none_or(|e| e.cause == EndCause::Done)
            && self.partition_of(job).is_some_and(|p| p.gpu_pairing)
        {
            self.emit(Event::GpuProfile {
                run: job.run(),
                at: self.now,
                load: measured.load,
            });
        }
    }
}
