//! Policy preemption for ordinary jobs. Spare jobs have a separate ledger.
//! No speculative change escapes the cloned scheduler. The real ledger only
//! releases a victim's allocation when the corresponding nodes report back.

use std::sync::Arc;

use super::{Core, Timer};
use crate::acct::Preempted;
use crate::cluster::{Disposition, PartitionConfig, PreemptType};
use crate::ids::PartIdx;
use crate::job::{EndCause, Job, JobState};
use crate::preemption::select;
use crate::time::{Span, Time};
use crate::work::Displacement;

struct Victim {
    job: Arc<Job>,
    action: Disposition,
    tier: u16,
}

impl Core {
    /// The node must receive the same grace time on a repeated launch, even
    /// after the site changes a QOS or removes a partition.
    pub(super) fn leave_after(&self, job: &Job, part: PartIdx) -> Span {
        let params = &self.cfg.params;
        let partition = self.part_config(part);
        let grace = match params.preempt_type {
            PreemptType::None => Span(0),
            PreemptType::Partition => partition.map_or(Span(0), |p| p.preempt_grace),
            PreemptType::Qos => {
                let db = &self.st.accounts;
                let id = job.spec.qos.as_deref().and_then(|name| db.qos_id(name));
                let seconds = id.and_then(|id| db.qos(id)).map_or(0, |q| q.grace_secs);
                Span::from_secs(i64::from(seconds))
            }
        };
        if job.spec.save_and_yield && grace == Span(0) {
            let shared = partition.map_or(Span(0), |p| p.sharing.grace);
            if shared == Span(0) {
                params.kill_wait
            } else {
                shared
            }
        } else {
            grace
        }
    }

    fn permission(
        &self,
        incoming: &Job,
        part: &PartitionConfig,
        victim: &Job,
    ) -> Option<(Disposition, Time, u16)> {
        let params = &self.cfg.params;
        let old = self.partition_of(victim)?;
        // A requeued victim must not be ahead of the job asking it to leave.
        let higher = (part.priority_tier, incoming.priority) > (old.priority_tier, victim.priority);
        if !higher
            || old.sharing.spare
            || victim.state != JobState::Running
            || victim.ending.is_some()
            || victim.spec.res.reservation.is_some()
        {
            return None;
        }
        let mut exempt = params.preempt_exempt;
        let action = match params.preempt_type {
            PreemptType::Partition if part.priority_tier > old.priority_tier => old.preempt,
            PreemptType::None | PreemptType::Partition => return None,
            PreemptType::Qos => {
                let db = &self.st.accounts;
                let by = db.qos_id(incoming.spec.qos.as_deref()?)?;
                let other = db.qos_id(victim.spec.qos.as_deref()?)?;
                if !params.accounting.enforce.qos || !db.may_preempt(by, other) {
                    return None;
                }
                let q = db.qos(other)?;
                if q.preempt_mode.gang {
                    return None;
                }
                if let Some(s) = q.preempt_exempt_secs {
                    exempt = Span::from_secs(i64::from(s));
                }
                match q.preempt_mode.action {
                    Preempted::Cluster => params.preempt_mode,
                    Preempted::Requeue => Disposition::Requeue,
                    Preempted::Cancel => Disposition::Cancel,
                    Preempted::Suspend => return None,
                }
            }
        };
        let at = victim.start? + exempt;
        (action != Disposition::Off).then_some((action, at, old.priority_tier))
    }

    pub(super) fn consider_preemption(&mut self) {
        if self.cfg.params.preempt_type == PreemptType::None {
            return;
        }
        let Some((id, index, nodes)) = self.sched.preemptor() else {
            return;
        };
        let (Some(incoming), Some(part)) = (self.job(id), self.part_config(index)) else {
            return;
        };
        let mut wake = Time::FAR;
        let mut victims = Vec::new();
        let shared = self.sched.pools_for_first();
        for job in self.st.jobs.iter() {
            let Some(alloc) = job.alloc.as_ref().filter(|_| job.holds_resources()) else {
                continue;
            };
            if alloc.guest {
                continue;
            }
            let on_path = alloc
                .nodes
                .iter()
                .any(|a| nodes.binary_search(&a.node).is_ok());
            let license = alloc.licenses.iter().any(|(name, _)| shared.contains(name));
            if !on_path && !license {
                continue;
            }
            // Wait for outstanding releases before asking anybody else to go.
            if job.ending.is_some() {
                return;
            }
            let Some((action, at, tier)) = self.permission(&incoming, part, job) else {
                continue;
            };
            if at > self.now {
                wake = wake.min(at);
                continue;
            }
            victims.push(Victim {
                job: Arc::clone(job),
                action,
                tier,
            });
        }
        self.timer(wake, Timer::Preemption);
        // Among equally small solutions prefer low tiers and priorities, then
        // attempts further from their next save and with less completed work.
        victims.sort_by_key(|v| {
            let j = &v.job;
            let progress = j.work.as_ref().and_then(|w| w.sample(j.attempt));
            (
                v.tier,
                j.priority,
                progress.map_or(0, crate::work::Progress::interval_progress),
                progress.map_or(0, |p| p.steps),
                self.ran(j),
                j.id,
            )
        });
        let picked = select(victims.len(), |indices| {
            // Each supervisor has its own grace. A run that cannot start once
            // that interval has elapsed is no reason to evict another job.
            let grace = indices
                .iter()
                .filter_map(|&i| victims[i].job.alloc.as_ref())
                .map(|a| a.grace)
                .max()
                .unwrap_or_default();
            let at = if indices.is_empty() {
                self.now
            } else {
                self.now + grace.max(Span(1))
            };
            let release = indices.iter().flat_map(|&i| {
                let job = victims[i].job.id;
                self.active_nodes(job)
                    .into_iter()
                    .map(move |node| (job, node))
            });
            self.sched.would_start(at, id, index, release)
        });
        for i in picked {
            let Victim { job, action, .. } = &victims[i];
            let mut work = job.work.clone().unwrap_or_default();
            work.displaced = Some(Displacement {
                attempt: job.attempt,
                for_run: incoming.run(),
                action: *action,
            });
            self.record_work(job.run(), work, crate::work::Notice::Displaced(*action));
            self.log(format!(
                "preempting {} for {} ({})",
                job.run(),
                incoming.run(),
                action.name()
            ));
            self.end(job, EndCause::Yield);
        }
    }
}
