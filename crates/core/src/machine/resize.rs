//! Live `NumNodes` resize for pending and running jobs (T17.1.2).

use std::collections::BTreeSet;
use std::sync::Arc;

use super::{Caller, Core, Effect};
use crate::bits::BitSet;
use crate::event::Event;
use crate::ids::{JobId, NodeIdx};
use crate::job::{Alloc, EndCause, Job, JobState, NodeAlloc};
use crate::msg::{ApiError, CtlMsg, ErrorCode};
use crate::spec::JobKind;

/// Validated, side-effect-free resize decision computed before mutating controller state.
pub(super) struct ResizePlan {
    job: JobId,
    min_nodes: u32,
    max_nodes: Option<u32>,
    pub(super) alloc: Option<Arc<Alloc>>,
    active: Option<BitSet>,
    added: Vec<u32>,
    removed: Vec<NodeIdx>,
}

impl Core {
    /// Validates a `JobChange::NumNodes` request and prepares its durable transition.
    pub(super) fn plan_resize(
        &self,
        who: &Caller,
        job: &Job,
        min: u32,
        max: Option<u32>,
    ) -> Result<ResizePlan, ApiError> {
        if job.end.is_some() {
            return Err(ErrorCode::AlreadyDone.into());
        }
        if job.ending.is_some() {
            return Err(ErrorCode::JobState.into());
        }
        if job.spec.price().is_some() {
            return Err(ApiError::new(
                ErrorCode::Credits,
                "priced jobs cannot be resized live",
            ));
        }
        if job.spec.group.is_some() && job.attempt == 0 {
            return Err(ApiError::new(
                ErrorCode::Invalid,
                "heterogeneous job groups cannot be resized directly",
            ));
        }
        if !job.holds_resources() {
            return self.plan_pending_resize(job, min, max);
        }
        self.plan_running_resize(who, job, min, max)
    }

    fn plan_pending_resize(
        &self,
        job: &Job,
        min: u32,
        max: Option<u32>,
    ) -> Result<ResizePlan, ApiError> {
        if min == 0 {
            return Err(ApiError::new(
                ErrorCode::Invalid,
                "cannot resize a pending job to 0 nodes",
            ));
        }
        if min == u32::MAX {
            return Err(ApiError::new(
                ErrorCode::Invalid,
                "NumNodes=ALL requires a running job",
            ));
        }
        let max_val = max.unwrap_or(min);
        if max_val < min {
            return Err(ApiError::new(
                ErrorCode::NodeCount,
                "maximum node count cannot be smaller than minimum",
            ));
        }
        let mut res = job.spec.res.clone();
        res.min_nodes = min;
        res.max_nodes = Some(max_val);
        let one_client = job.spec.kind == JobKind::Run;
        let mut accepted = false;
        for &part in &job.parts {
            if let Some(cfg) = self.part_config(part) {
                if let Some(most) = cfg.max_nodes
                    && min > most
                {
                    continue;
                }
                if max_val < cfg.min_nodes {
                    continue;
                }
            }
            if self
                .sched
                .check_as(
                    (part, 0),
                    &res,
                    job.limit,
                    one_client,
                    &|n| self.st.gres(n),
                    &|n| self.node_ids.get(n).copied(),
                )
                .is_ok()
            {
                accepted = true;
                break;
            }
        }
        if !accepted {
            return Err(ApiError::new(
                ErrorCode::NodeCount,
                "requested node count cannot be satisfied in any assigned partition",
            ));
        }
        Ok(ResizePlan {
            job: job.id,
            min_nodes: min,
            max_nodes: Some(max_val),
            alloc: None,
            active: None,
            added: Vec::new(),
            removed: Vec::new(),
        })
    }

    fn plan_running_resize(
        &self,
        _who: &Caller,
        job: &Job,
        min: u32,
        max: Option<u32>,
    ) -> Result<ResizePlan, ApiError> {
        if job.state != JobState::Running {
            return Err(ErrorCode::JobState.into());
        }
        let Some(alloc) = job.alloc.as_ref() else {
            return Err(ErrorCode::JobState.into());
        };
        if min == 0 {
            return Err(ApiError::new(
                ErrorCode::Invalid,
                "cannot shrink a running job to 0 nodes",
            ));
        }
        if min != u32::MAX && max.is_some_and(|m| m < min) {
            return Err(ApiError::new(
                ErrorCode::NodeCount,
                "maximum node count cannot be smaller than minimum",
            ));
        }
        let active_entries: Vec<NodeAlloc> = alloc
            .nodes
            .iter()
            .enumerate()
            .filter(|(rank, _)| job.active.contains(*rank))
            .map(|(_, entry)| entry.clone())
            .collect();
        let current = u32::try_from(active_entries.len()).unwrap_or(u32::MAX);
        if current == 0 {
            return Err(ErrorCode::JobState.into());
        }
        if min != u32::MAX && min == current {
            let max_val = max.unwrap_or(current);
            return Ok(ResizePlan {
                job: job.id,
                min_nodes: current,
                max_nodes: Some(max_val),
                alloc: None,
                active: None,
                added: Vec::new(),
                removed: Vec::new(),
            });
        }
        if min != u32::MAX && min < current {
            return Ok(self.plan_shrink(job, alloc, active_entries, min));
        }
        self.plan_expand(job, alloc, active_entries, min)
    }

    fn plan_shrink(
        &self,
        job: &Job,
        alloc: &Alloc,
        mut active_entries: Vec<NodeAlloc>,
        target: u32,
    ) -> ResizePlan {
        let keep = target as usize;
        let released: Vec<NodeIdx> = active_entries.drain(keep..).map(|a| a.node).collect();
        let mut new_alloc = Alloc {
            nodes: active_entries,
            ..alloc.clone()
        };
        let weights = job
            .parts
            .first()
            .and_then(|&p| self.part_config(p))
            .map_or(&[][..], |p| p.billing_weights.as_slice());
        new_alloc.billing = self.sched.ledger().billing(&new_alloc, weights);
        let new_active = BitSet::first(new_alloc.nodes.len());
        ResizePlan {
            job: job.id,
            min_nodes: target,
            max_nodes: Some(target),
            alloc: Some(Arc::new(new_alloc)),
            active: Some(new_active),
            added: Vec::new(),
            removed: released,
        }
    }

    fn plan_expand(
        &self,
        job: &Job,
        alloc: &Alloc,
        mut active_entries: Vec<NodeAlloc>,
        target: u32,
    ) -> Result<ResizePlan, ApiError> {
        let Some(part_idx) = job.parts.first().copied() else {
            return Err(ErrorCode::InvalidPartition.into());
        };
        let Some(part) = self.part_config(part_idx) else {
            return Err(ErrorCode::InvalidPartition.into());
        };
        let Some(template) = active_entries.first().cloned() else {
            return Err(ErrorCode::JobState.into());
        };
        let current = active_entries.len() as u32;
        let expand_all = target == u32::MAX;
        let extra_needed = if expand_all {
            None
        } else {
            if let Some(most) = part.max_nodes
                && target > most
            {
                return Err(ApiError::new(
                    ErrorCode::NodeCount,
                    format!(
                        "requested {target} nodes exceeds partition {} MaxNodes={most}",
                        part.name
                    ),
                ));
            }
            Some(target.saturating_sub(current))
        };
        let max_extra = if expand_all {
            part.max_nodes
                .map_or(usize::MAX, |m| m.saturating_sub(current) as usize)
        } else {
            extra_needed.unwrap_or(0) as usize
        };
        if max_extra == 0 {
            return Err(ApiError::new(
                ErrorCode::NodeCount,
                "partition MaxNodes prevents expanding this job",
            ));
        }

        let existing: BTreeSet<NodeIdx> = active_entries.iter().map(|a| a.node).collect();
        let excluded: BTreeSet<&str> = job.spec.res.exclude.iter().map(String::as_str).collect();
        let until = self.expected_end(job);
        let holder = self
            .sched
            .holder_of(job.spec.res.reservation.as_deref(), self.now);
        let exclusive = job.spec.res.exclusive || part.exclusive;

        let mut candidates: Vec<NodeIdx> = part
            .nodes
            .iter()
            .filter_map(|name| {
                if excluded.contains(name.as_str()) {
                    return None;
                }
                let idx = *self.node_ids.get(name)?;
                if existing.contains(&idx)
                    || !self.is_usable(idx)
                    || self.unsettled.contains_key(&idx)
                {
                    return None;
                }
                let cfg = self.node_config(idx)?;
                if job
                    .spec
                    .res
                    .constraint
                    .as_ref()
                    .is_some_and(|c| !c.matches(&cfg.features))
                {
                    return None;
                }
                Some(idx)
            })
            .collect();
        candidates.sort_unstable();
        candidates.dedup();

        let mut extra_allocs = Vec::new();
        for idx in candidates {
            if extra_allocs.len() >= max_extra {
                break;
            }
            if let Some(node_alloc) = self
                .sched
                .expand_node_alloc(idx, &template, self.now, until, holder, exclusive)
            {
                extra_allocs.push(node_alloc);
            }
        }

        if let Some(need) = extra_needed {
            if extra_allocs.len() < need as usize {
                return Err(ApiError::new(
                    ErrorCode::ReservationBusy,
                    format!(
                        "only {} compatible idle node(s) available, need {need}",
                        extra_allocs.len()
                    ),
                ));
            }
        } else if extra_allocs.is_empty() {
            return Err(ApiError::new(
                ErrorCode::ReservationBusy,
                "no compatible idle nodes available to expand",
            ));
        }

        let added_count = extra_allocs.len() as u32;
        let added: Vec<u32> = (current..current + added_count).collect();
        active_entries.extend(extra_allocs);
        let target_count = active_entries.len() as u32;
        let mut new_alloc = Alloc {
            nodes: active_entries,
            ..alloc.clone()
        };
        let weights = part.billing_weights.as_slice();
        new_alloc.billing = self.sched.ledger().billing(&new_alloc, weights);
        let new_active = BitSet::first(new_alloc.nodes.len());
        Ok(ResizePlan {
            job: job.id,
            min_nodes: target_count,
            max_nodes: Some(target_count),
            alloc: Some(Arc::new(new_alloc)),
            active: Some(new_active),
            added,
            removed: Vec::new(),
        })
    }

    /// Commits a previously validated [`ResizePlan`], syncing nodes, scheduler occupancy, and
    /// waiting jobs.
    pub(super) fn commit_resize(&mut self, who: &Caller, plan: ResizePlan) {
        let Some(before) = self.job(plan.job) else {
            return;
        };
        let run = before.run();
        let is_running = plan.alloc.is_some();
        self.emit(Event::JobResized {
            job: plan.job,
            min_nodes: plan.min_nodes,
            max_nodes: plan.max_nodes,
            alloc: plan.alloc.clone(),
            active: plan.active.clone(),
            added: plan.added.clone(),
            removed: plan.removed.clone(),
        });
        if !is_running {
            if let Some(new) = self.job(plan.job) {
                if !new.priority_fixed {
                    let since = self.age_from(&new);
                    let p = self.priority(&new.spec, &new.parts, new.limit, since);
                    if p != new.priority {
                        self.emit(Event::Reprioritized(vec![(new.id, p)]));
                    }
                }
                self.refresh(new.id);
            }
            return;
        }
        for node in &plan.removed {
            self.effect(Effect::ToNode(
                *node,
                CtlMsg::End {
                    run,
                    cause: EndCause::Cancelled(who.cred.uid),
                },
            ));
        }
        self.rebuild();
        if !plan.added.is_empty()
            && let Some(job) = self.job(plan.job)
            && let Some(alloc) = job.alloc.as_ref()
        {
            let info = self.run_info(&job, alloc);
            for rank in plan.added {
                if let Some(entry) = alloc.nodes.get(rank as usize) {
                    self.effect(Effect::Launch {
                        node: entry.node,
                        rank,
                        info: Arc::clone(&info),
                    });
                }
            }
        }
        self.reschedule_job_triggers(plan.job);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::tests::{ROOT, USER, World, config, failed};
    use crate::msg::{JobChange, JobSel, Request};
    use crate::spec::{JobSpec, MemReq, Resources};
    use crate::time::Span;

    fn multi_node(nodes: u32, cpus_per_node: u32, mem_mb: u64) -> JobSpec {
        JobSpec {
            name: "mpi".into(),
            limit: Some(Span::from_secs(600)),
            res: Resources {
                min_nodes: nodes,
                max_nodes: Some(nodes),
                ntasks: Some(nodes),
                ntasks_per_node: Some(1),
                cpus_per_task: Some(cpus_per_node),
                mem: Some(MemReq::PerNode(mem_mb)),
                ..Resources::default()
            },
            ..JobSpec::default()
        }
    }

    fn resize_req(id: JobId, min: u32, max: Option<u32>) -> Request {
        Request::Update {
            jobs: JobSel::job(id),
            changes: vec![JobChange::NumNodes { min, max }],
        }
    }

    #[test]
    fn pending_job_resize_updates_bounds_and_rejects_zero_or_all() {
        let mut w = World::with(config(4));
        let mut spec = multi_node(2, 4, 1024);
        spec.hold = true;
        let id = w.submit(spec);

        assert_eq!(
            failed(&w.ask(USER, resize_req(id, 0, Some(0)))),
            Some(ErrorCode::Invalid)
        );
        assert_eq!(
            failed(&w.ask(USER, resize_req(id, u32::MAX, Some(u32::MAX)))),
            Some(ErrorCode::Invalid)
        );
        assert_eq!(
            failed(&w.ask(USER, resize_req(id, 3, Some(2)))),
            Some(ErrorCode::NodeCount)
        );
        assert_eq!(
            failed(&w.ask(USER, resize_req(id, 5, Some(5)))),
            Some(ErrorCode::NodeCount)
        );

        assert_eq!(failed(&w.ask(USER, resize_req(id, 1, Some(3)))), None);
        let job = w.job(id);
        assert_eq!(job.spec.res.min_nodes, 1);
        assert_eq!(job.spec.res.max_nodes, Some(3));
    }

    #[test]
    fn running_job_shrink_preserves_head_and_frees_tail_for_waiting_job() {
        let mut w = World::with(config(3));
        let big = w.submit(multi_node(3, 32, 1024));
        assert_eq!(w.state(big).0, JobState::Running);
        let waiting = w.submit(multi_node(1, 32, 1024));
        assert_eq!(w.state(waiting).0, JobState::Pending);

        let before_nodes: Vec<NodeIdx> = w
            .job(big)
            .alloc
            .as_ref()
            .map(|a| a.nodes.iter().map(|n| n.node).collect())
            .unwrap_or_default();
        assert_eq!(before_nodes.len(), 3);

        // Shrink from 3 to 2 nodes.
        assert_eq!(failed(&w.ask(USER, resize_req(big, 2, Some(2)))), None);
        let after_nodes: Vec<NodeIdx> = w
            .job(big)
            .alloc
            .as_ref()
            .map(|a| a.nodes.iter().map(|n| n.node).collect())
            .unwrap_or_default();
        assert_eq!(after_nodes, before_nodes[..2]);
        assert_eq!(w.job(big).active.len(), 2);
        assert_eq!(w.state(waiting).0, JobState::Running);
        let waiting_node = w.job(waiting).alloc.as_ref().map(|a| a.nodes[0].node);
        assert_eq!(waiting_node, Some(before_nodes[2]));

        // Release order sent only to released tail node.
        let ended_nodes: Vec<NodeIdx> = w
            .said()
            .into_iter()
            .filter_map(|e| match e {
                Effect::ToNode(node, CtlMsg::End { run, .. }) if run.job == big => Some(node),
                _ => None, // exhaustive-ok: filtering End effects
            })
            .collect();
        assert_eq!(ended_nodes, vec![before_nodes[2]]);

        // Shrink to 0 is rejected.
        assert_eq!(
            failed(&w.ask(ROOT, resize_req(big, 0, Some(0)))),
            Some(ErrorCode::Invalid)
        );
    }

    #[test]
    fn running_job_expand_and_all_reject_oversubscription() -> Result<(), Box<dyn std::error::Error>>
    {
        let mut w = World::with(config(3));
        let job = w.submit(multi_node(1, 32, 1024));
        assert_eq!(w.state(job).0, JobState::Running);
        let _initial = w.said();

        // Expanding past cluster capacity fails with zero oversubscription.
        assert_eq!(
            failed(&w.ask(USER, resize_req(job, 4, Some(4)))),
            Some(ErrorCode::ReservationBusy)
        );
        assert_eq!(w.job(job).active.len(), 1);

        // Expand from 1 to 2 nodes.
        assert_eq!(failed(&w.ask(USER, resize_req(job, 2, Some(2)))), None);
        assert_eq!(w.job(job).active.len(), 2);
        let launched_ranks: Vec<u32> = w
            .said()
            .into_iter()
            .filter_map(|e| match e {
                Effect::Launch { rank, info, .. } if info.run.job == job => Some(rank),
                _ => None, // exhaustive-ok: filtering Launch effects
            })
            .collect();
        assert_eq!(launched_ranks, vec![1]);

        // NumNodes=ALL grabs remaining compatible idle node (n2).
        assert_eq!(
            failed(&w.ask(ROOT, resize_req(job, u32::MAX, Some(u32::MAX)))),
            None
        );
        assert_eq!(w.job(job).active.len(), 3);

        // Another ALL with no idle nodes left is rejected cleanly.
        assert_eq!(
            failed(&w.ask(ROOT, resize_req(job, u32::MAX, Some(u32::MAX)))),
            Some(ErrorCode::ReservationBusy)
        );

        // Format-7 WAL round-trip preserves resized state identically.
        let bytes = postcard::to_stdvec(w.core.state())?;
        let decoded: crate::state::State = postcard::from_bytes(&bytes)?;
        let live_job = w.job(job);
        let dec_job = decoded.jobs.get(job);
        assert_eq!(dec_job.map(|j| j.active.len()), Some(3));
        assert_eq!(
            dec_job.map(|j| j.spec.res.min_nodes),
            Some(live_job.spec.res.min_nodes)
        );
        assert_eq!(
            dec_job.map(|j| j.alloc.clone()),
            Some(live_job.alloc.clone())
        );
        Ok(())
    }
}
