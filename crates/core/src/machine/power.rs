//! Learn from entire, exclusive allocations only. Meter input is optional,
//! as are the site rules that turn a prediction into a capacity reservation.

use super::Core;
use crate::event::Event;
use crate::ids::{NodeIdx, Run};
use crate::job::{Job, JobState, NodeEnd};
use crate::pressure::Sample;
use crate::spec::JobSpec;
use crate::time::{Span, Time};

#[derive(Clone, Copy, Debug)]
pub(super) struct Peak {
    run: Run,
    first: Time,
    repeated: bool,
    watts: u32,
}

impl Core {
    /// A supplied prediction is never authoritative. For explicitly keyed
    /// work the request must remain byte-for-byte comparable across retries.
    pub(super) fn power_demand(&self, spec: &mut JobSpec) {
        if spec
            .res
            .extras
            .as_ref()
            .is_some_and(|e| e.learned_watts != 0)
        {
            spec.res.set_extras(|e| e.learned_watts = 0);
        }
        if !self.cfg.params.node.learn_power || spec.key.is_some() {
            return;
        }
        let Some(watts) = self.st.power_profiles.prediction(spec, self.now) else {
            return;
        };
        let partitions = self.cfg.partitions.iter().filter(|p| {
            if spec.partitions.is_empty() {
                p.default
            } else {
                spec.partitions.contains(&p.name)
            }
        });
        if partitions.into_iter().all(|p| {
            (p.exclusive || spec.res.exclusive)
                && self
                    .cfg
                    .params
                    .budgets
                    .iter()
                    .any(|d| d.limit.watts > 0 && d.partitions.contains(&p.name))
        }) {
            spec.res.set_extras(|e| e.learned_watts = watts);
        }
    }

    pub(super) fn observe_power(&mut self, node: NodeIdx, sample: Option<&Sample>) {
        let Some(watts) = sample
            .map(|m| m.watts)
            .filter(|w| *w != 0 && self.cfg.params.node.learn_power)
        else {
            self.links[node.idx()].power_peak = None;
            return;
        };
        let eligible = || {
            let mut runs = self.jobs_on(node);
            let job = self.job(runs.next()?)?;
            if runs.next().is_some()
                || job.state != JobState::Running
                || job.ending.is_some()
                || self.now - job.start? < Span::from_secs(16)
                || !(job.spec.res.exclusive || self.partition_of(&job)?.exclusive)
                || job.alloc.as_ref()?.guest
            {
                return None;
            }
            Some(job.run())
        };
        let Some(run) = eligible() else { return };
        let peak = &mut self.links[node.idx()].power_peak;
        if let Some(p) = peak
            && p.run == run
        {
            p.repeated |= self.now - p.first >= Span::from_secs(2);
            p.watts = p.watts.max(watts);
        } else {
            *peak = Some(Peak {
                run,
                first: self.now,
                repeated: false,
                watts,
            });
        }
    }

    pub(super) fn learn_power(&mut self, job: &Job) {
        if !self.cfg.params.node.learn_power
            || !job.exit.success()
            || job.node_end != NodeEnd::Ended
            || job
                .ending
                .as_ref()
                .is_some_and(|e| e.cause != crate::job::EndCause::Done)
        {
            return;
        }
        let Some(alloc) = &job.alloc else { return };
        if alloc.nodes.len() != job.spec.res.min_nodes.max(1) as usize {
            return;
        }
        let total = alloc.nodes.iter().try_fold(0u32, |sum, a| {
            let peak = self.links[a.node.idx()].power_peak?;
            if !peak.repeated || peak.run != job.run() {
                return None;
            }
            sum.checked_add(peak.watts)
        });
        if let Some(watts) = total.filter(|n| *n > 0) {
            self.emit(Event::PowerProfile {
                run: job.run(),
                at: self.now,
                watts,
            });
        }
    }
}
