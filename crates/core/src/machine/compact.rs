//! Move cooperative single-node jobs only if both the blocked head and
//! every mover have a simultaneous placement on the ordinary ledger.
//! A dry run never takes a reservation or evicts a guest.

use std::sync::Arc;

use super::{Core, LOOKED_AT, Timer};
use crate::ids::{NodeIdx, PartIdx};
use crate::job::{EndCause, Job, JobState};
use crate::spec::Resources;
use crate::time::{Span, Time};
use crate::work::{Notice, Relocation};

struct Candidate {
    job: Arc<Job>,
    node: NodeIdx,
    profiles: Vec<u32>,
    grace: Span,
}

impl Core {
    fn away_from(&self, job: &Job, node: NodeIdx) -> Resources {
        let mut res = job.spec.res.clone();
        res.exclude.push(self.st.node_names[node.idx()].clone());
        res
    }

    pub(super) fn moving_request(&mut self, job: &Job) -> Option<Resources> {
        let plan = job.work.as_ref()?.relocation?;
        if !plan.applies(job.attempt, self.now) {
            return None;
        }
        self.timer(plan.until, Timer::Relocation(job.run()));
        Some(self.away_from(job, plan.source))
    }

    /// A partial move would throw away work with no known destination.
    /// The target has to take a freed node and each job must move away
    /// from its own old node under its original resource constraints.
    fn trial_move(
        &self,
        incoming: &Job,
        part: PartIdx,
        candidates: &[Candidate],
        indices: &[usize],
    ) -> Option<Vec<Relocation>> {
        let grace = indices
            .iter()
            .map(|i| candidates[*i].grace)
            .max()
            .unwrap_or_default();
        let at = self.now + grace;
        if at.is_far() {
            return None;
        }
        let mut trial = self.sched.clone();
        for &i in indices {
            let c = &candidates[i];
            trial.free_node(c.job.id, c.node, at);
        }
        trial.reconsider();
        trial.refill(1);
        let mut starts = Vec::new();
        trial.run(at, 1, &mut starts, &mut Vec::new());
        let head = starts
            .iter()
            .find(|s| s.job == incoming.id && s.part == part)?;
        if indices.is_empty() {
            return Some(Vec::new());
        }
        if indices.iter().any(|&i| {
            !head
                .alloc
                .nodes
                .iter()
                .any(|a| a.node == candidates[i].node)
        }) {
            return None;
        }
        for &i in indices {
            let c = &candidates[i];
            let j = &c.job;
            let limit = j.uncut.unwrap_or(j.limit);
            let latest = j.spec.deadline.map_or(Time::FAR, |end| {
                end - j.spec.res.time_min().unwrap_or(limit)
            });
            if latest < at {
                return None;
            }
            trial.enqueue_until(
                j.id,
                j.priority,
                &j.parts,
                &c.profiles,
                &self.away_from(j, c.node),
                limit,
                false,
                self.throttle(j),
                at,
                latest,
                self.cfg
                    .params
                    .node
                    .gpu_pairing
                    .then(|| self.st.gpu_profiles.prediction(&j.spec, at))
                    .flatten(),
                &|n| self.st.gres(n),
                &|n| self.node_ids.get(n).copied(),
            );
        }
        trial.reconsider();
        trial.refill(LOOKED_AT);
        starts.clear();
        trial.run(at, indices.len(), &mut starts, &mut Vec::new());
        if !trial.take_evicted().is_empty() {
            return None;
        }
        indices
            .iter()
            .map(|&i| {
                let c = &candidates[i];
                let start = starts.iter().find(|s| s.job == c.job.id)?;
                let [a] = start.alloc.nodes.as_slice() else {
                    return None;
                };
                (a.node != c.node).then_some(Relocation {
                    attempt: c.job.attempt,
                    target: incoming.run(),
                    source: c.node,
                    destination: a.node,
                    until: at + Span::from_secs(60),
                })
            })
            .collect()
    }

    /// Return true when a move was requested. While a move is in flight,
    /// do not compound it with a second set of speculative displacements.
    pub(super) fn compact(&mut self) -> bool {
        let Some((id, part, nodes)) = self.sched.preemptor() else {
            return false;
        };
        if self
            .part_config(part)
            .is_none_or(|p| !p.compact || p.sharing.spare)
        {
            return false;
        }
        let Some(head) = self.job(id) else {
            return false;
        };
        let mut pool = Vec::new();
        for job in self.st.jobs.iter() {
            if !job.spec.movable || job.parts.as_slice() != [part] || !job.holds_resources() {
                continue;
            }
            let Some(alloc) = &job.alloc else { continue };
            let [only] = alloc.nodes.as_slice() else {
                continue;
            };
            if nodes.binary_search(&only.node).is_err() || alloc.guest {
                continue;
            }
            if job.ending.is_some() {
                return true;
            }
            if job.state != JobState::Running
                || job.hold.is_some()
                || job.spec.res.reservation.is_some()
                || !job.spec.save_and_yield
                || job.priority > head.priority
                || job.attempt == u32::MAX
                || job
                    .work
                    .as_ref()
                    .and_then(|w| w.relocation)
                    .is_some_and(|m| m.target == head.run() || m.until > self.now)
            {
                continue;
            }
            let ready = job.start.unwrap_or(self.now) + self.cfg.params.preempt_exempt;
            pool.push((Arc::clone(job), only.node, alloc.grace, ready));
            if pool.len() > 64 {
                return false;
            }
        }
        let mut candidates = Vec::new();
        for (job, node, grace, ready) in pool {
            if ready > self.now {
                self.timer(ready, Timer::Preemption);
            } else if self.may_repeat(&job).is_ok() {
                let profiles = self.profiles(&job.spec, &job.parts);
                candidates.push(Candidate {
                    job,
                    node,
                    profiles,
                    grace,
                });
            }
        }
        candidates.sort_by_key(|c| {
            let j = &c.job;
            let sample = j.work.as_ref().and_then(|w| w.sample(j.attempt));
            (
                j.priority,
                sample.map_or(0, crate::work::Progress::interval_progress),
                self.ran(j),
                j.id,
            )
        });
        let picked = crate::preemption::select(candidates.len(), |set| {
            self.trial_move(&head, part, &candidates, set).is_some()
        });
        if picked.is_empty() {
            return false;
        }
        let Some(plans) = self.trial_move(&head, part, &candidates, &picked) else {
            return false;
        };
        for (i, plan) in picked.into_iter().zip(plans) {
            let job = &candidates[i].job;
            let mut work = job.work.clone().unwrap_or_default();
            work.relocation = Some(plan);
            self.record_work(job.run(), work, Notice::Moving);
            self.end(job, EndCause::Yield);
        }
        true
    }
}
