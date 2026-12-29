//! Joint placement. Lease, licence, account, queue and device changes are
//! committed together. No live job is shifted to a speculative placement.

use super::{JobId, Reason, Scheduler, Start, Time, Waiting};
use crate::spec::Group;

impl Scheduler {
    pub(crate) fn join_group(&mut self, id: JobId, group: Group) {
        self.groups.insert(id, group);
        self.pass.valid = false;
    }

    /// Take the turn of the last component so that a higher tier cannot
    /// carry an unrelated lower-priority request ahead of its peers.
    pub(super) fn consider_group(
        &mut self,
        group: Group,
        slot: usize,
        now: Time,
        starts: &mut Vec<Start>,
        waiting: &mut Vec<Waiting>,
    ) -> usize {
        let mut slots = Vec::with_capacity((group.count as usize).min(Group::MAX));
        for id in group.jobs() {
            let index = self
                .ranks
                .get(&id)
                .and_then(|r| r.first())
                .and_then(|&r| self.queue.ranked(r).next());
            let Some(index) = index.filter(|_| self.groups.get(&id) == Some(&group)) else {
                waiting.extend(self.queue.set_reason(slot, Reason::Dependency));
                return 0;
            };
            if index > slot {
                waiting.extend(self.queue.set_reason(slot, Reason::Priority));
                return 0;
            }
            slots.push(index);
        }
        // Place constrained components first. Try other leads if a flexible
        // component occupies the only possible slot of a later component.
        slots.sort_by_key(|&i| {
            let entry = self.queue.get(i);
            let s = &self.shapes[entry.shape as usize];
            (
                s.candidates.len(),
                s.required.is_empty(),
                s.gres.is_empty(),
                std::cmp::Reverse(s.min_nodes),
                std::cmp::Reverse(s.cpus_per_task),
                entry.job,
            )
        });
        let mut why = Reason::Resources;
        for _ in 0..slots.len() {
            let mut trial = self.clone();
            // GUARDRAIL-ALLOW(DA-RS-UNTRUSTED-PREALLOC): owner=ALLOC-AUDIT reason=bounded by slots.len() <= Group::MAX
            let mut chosen = Vec::with_capacity(slots.len());
            let mut delayed = false;
            let mut feasible = true;
            for &at in &slots {
                let job = trial.queue.get(at).job;
                match trial.consider(at, now) {
                    Ok(start) => chosen.push(start),
                    Err(_) if trial.is_arriving(job) => delayed = true,
                    Err(reason) => {
                        why = reason;
                        feasible = false;
                        break;
                    }
                }
                trial.groups.remove(&job);
            }
            self.budget = trial.budget;
            if feasible {
                if delayed {
                    // The live ledger keeps every resource until its owner
                    // acknowledges release. Replan once the guests are gone.
                    self.group_evictions(trial.take_evicted());
                    why = Reason::Resources;
                    break;
                }
                if !group.complete(chosen.iter().map(|start| start.job)) {
                    break;
                }
                *self = trial;
                let count = chosen.len();
                starts.extend(chosen);
                return count;
            }
            slots.rotate_left(1);
        }
        for at in slots {
            waiting.extend(self.queue.set_reason(at, why));
        }
        0
    }
}
