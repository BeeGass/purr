//! Policy preemption for ordinary jobs. Spare jobs have a separate ledger.
//! No speculative change escapes the cloned scheduler. The real ledger only
//! releases a victim's allocation when the corresponding nodes report back.

use std::sync::Arc;

use super::{Core, Timer};
use crate::acct::Preempted;
use crate::bits::BitSet;
use crate::cluster::{Disposition, PartitionConfig, PreemptType};
use crate::event::Event;
use crate::ids::{NodeIdx, PartIdx};
use crate::job::{EndCause, Job, JobState, SuspendCause};
use crate::msg::CtlMsg;
use crate::preemption::select;
use crate::time::{Span, Time};
use crate::work::Displacement;

struct Victim {
    job: Arc<Job>,
    action: Disposition,
    tier: u16,
}

/// True if two jobs share any core on any currently active node.
fn jobs_overlap_cores(a: &Job, b: &Job) -> bool {
    let (Some(aa), Some(ab)) = (&a.alloc, &b.alloc) else {
        return false;
    };
    aa.nodes
        .iter()
        .enumerate()
        .filter(|(i, _)| a.active.contains(*i))
        .any(|(_, na)| {
            ab.nodes
                .iter()
                .enumerate()
                .filter(|(j, _)| b.active.contains(*j))
                .any(|(_, nb)| na.node == nb.node && na.cores.intersects(&nb.cores))
        })
}

/// True if any active `(node, cores)` pair of `job` intersects `blocked`.
fn job_overlaps_blocked(job: &Job, blocked: &[(NodeIdx, BitSet)]) -> bool {
    let Some(alloc) = &job.alloc else {
        return false;
    };
    alloc
        .nodes
        .iter()
        .enumerate()
        .filter(|(i, _)| job.active.contains(*i))
        .any(|(_, na)| {
            blocked
                .iter()
                .any(|(node, cores)| na.node == *node && na.cores.intersects(cores))
        })
}

/// Appends every active `(node, cores)` pair of `job` to `blocked`.
fn push_blocked(job: &Job, blocked: &mut Vec<(NodeIdx, BitSet)>) {
    let Some(alloc) = &job.alloc else {
        return;
    };
    for (i, na) in alloc.nodes.iter().enumerate() {
        if job.active.contains(i) {
            blocked.push((na.node, na.cores.clone()));
        }
    }
}

impl Core {
    /// Expected end time of `job` if it were resumed at `self.now`.
    pub(super) fn resumed_expected_end(&self, job: &Job) -> Time {
        let extra = job
            .suspended
            .map_or(Span(0), |since| Span((self.now - since).0.max(0)));
        let start = job.start.unwrap_or(self.now);
        let due = start + job.suspended_for + extra + job.limit + self.cfg.params.over_time;
        due.max(self.now + Span(1))
    }

    /// True if a running job is eligible for CPU-only preemption or gang suspension.
    fn can_suspend(&self, victim: &Job) -> bool {
        if victim.state != JobState::Running
            || victim.ending.is_some()
            || victim.spec.save_and_yield
            || victim.spec.res.reservation.is_some()
            || victim.spec.service.is_some()
            || victim.spec.group.is_some()
            || victim.spec.res.hardware_profile().is_some()
            || victim.spec.res.gpu_consent().is_some()
        {
            return false;
        }
        let Some(alloc) = victim.alloc.as_ref().filter(|_| victim.holds_resources()) else {
            return false;
        };
        if alloc.guest {
            return false;
        }
        if alloc.nodes.iter().any(|a| {
            !a.devices.is_empty()
                || self.unsettled.contains_key(&a.node)
                || self
                    .st
                    .backing
                    .get(&a.node)
                    .is_some_and(|b| b.run == victim.run())
                || a.counts.iter().any(|c| {
                    self.st
                        .gres_names
                        .get(c.kind.0 as usize)
                        .is_some_and(|name| name == "gpu" || name == "mps")
                })
        }) {
            return false;
        }
        if alloc
            .licenses
            .iter()
            .any(|(k, _)| crate::equipment::pooled(k))
        {
            return false;
        }
        if self
            .partition_of(victim)
            .is_some_and(|p| matches!(p.gpu_mode, crate::gpu_mode::Rule::Packed(_)))
        {
            return false;
        }
        true
    }

    /// True if gang time-slicing is enabled for `job` via cluster, partition, or QOS policy.
    fn gang_enabled_for(&self, job: &Job) -> bool {
        if self.cfg.params.preempt_gang {
            return true;
        }
        if self.partition_of(job).is_some_and(|p| p.preempt_gang) {
            return true;
        }
        let db = &self.st.accounts;
        job.spec
            .qos
            .as_deref()
            .and_then(|name| db.qos_id(name))
            .and_then(|id| db.qos(id))
            .is_some_and(|q| q.preempt_mode.gang)
    }

    /// Time at which `job`'s current gang time slice expires.
    fn slice_due(&self, job: &Job, slice: Span) -> Time {
        job.resumed_at.or(job.start).unwrap_or(self.now) + slice
    }

    /// True if any job holding an active node of `job` is currently ending.
    fn any_ending_on_nodes(&self, job: &Job) -> bool {
        let Some(alloc) = &job.alloc else {
            return false;
        };
        alloc
            .nodes
            .iter()
            .enumerate()
            .filter(|(i, _)| job.active.contains(*i))
            .any(|(_, na)| {
                self.jobs_on(na.node).any(|id| {
                    self.st
                        .jobs
                        .get(id)
                        .is_some_and(|other| other.ending.is_some())
                })
            })
    }

    /// True if the job that caused `job` to be suspend-preempted is still pending right now
    /// (preventing same-instant suspend/resume livelock before `sched.run()` dispatches it).
    fn displaced_waiting_now(&self, job: &Job) -> bool {
        let Some(disp) = job
            .work
            .as_deref()
            .and_then(|w| w.displaced)
            .filter(|d| d.attempt == job.attempt && d.action == Disposition::Suspend)
        else {
            return false;
        };
        let Some(by) = self.st.jobs.get(disp.for_run.job) else {
            return false;
        };
        by.run() == disp.for_run
            && by.state == JobState::Pending
            && by.hold.is_none()
            && (job.suspended == Some(self.now) || self.any_ending_on_nodes(job))
    }

    /// Transitions a running CPU-only job to `SuspendCause::Preempt` and releases only its cores.
    fn suspend_for_preempt(&mut self, job: &Job) -> bool {
        if !self.can_suspend(job) {
            return false;
        }
        if !self.sched.release_cores_for_suspend(job.id, self.now) {
            return false;
        }
        self.forget_progress(job);
        self.forget_clocks(job);
        self.emit(Event::Suspended {
            job: job.id,
            at: self.now,
            cause: Some(SuspendCause::Preempt),
        });
        let run = job.run();
        self.tell_nodes(job.id, &CtlMsg::Freeze { run, on: true });
        self.move_end(job.id);
        self.reschedule_job_triggers(job.id);
        let slice = self.cfg.params.scheduler_time_slice;
        if slice > Span(0) && self.gang_enabled_for(job) {
            self.timer(self.now + slice, Timer::GangSlice);
        }
        true
    }

    /// Reclaims original cores and resumes a `SuspendCause::Preempt` job.
    fn resume_preempted(&mut self, job: &Job) -> bool {
        if job.state != JobState::Suspended
            || job.ending.is_some()
            || !job.holds_resources()
            || job.effective_suspend_cause() != Some(SuspendCause::Preempt)
        {
            return false;
        }
        let until = self.resumed_expected_end(job);
        if !self.sched.reclaim_cores_for_resume(job.id, self.now, until) {
            return false;
        }
        self.emit(Event::Resumed {
            job: job.id,
            at: self.now,
        });
        let run = job.run();
        self.tell_nodes(job.id, &CtlMsg::Freeze { run, on: false });
        if let Some(resumed) = self.job(job.id) {
            self.watch_progress(&resumed);
        }
        self.move_end(job.id);
        self.reschedule_job_triggers(job.id);
        true
    }

    /// Advances gang time-slicing using the oldest-waiting `(suspended, id)` barrier target
    /// so younger overlapping jobs cannot starve an older multi-node job, resumes eligible
    /// `Preempt`-suspended jobs, reclaims `AdminWhileReleased -> Admin` still frozen once
    /// original cores free up, and arms `Timer::GangSlice`.
    pub(super) fn advance_gang_and_resume(&mut self) {
        let slice = self.cfg.params.scheduler_time_slice;
        let mut preempt_suspended: Vec<Arc<Job>> = self
            .st
            .jobs
            .iter()
            .filter(|j| {
                j.state == JobState::Suspended
                    && j.ending.is_none()
                    && j.holds_resources()
                    && j.effective_suspend_cause() == Some(SuspendCause::Preempt)
            })
            .cloned()
            .collect();
        preempt_suspended.sort_by_key(|j| (j.suspended.unwrap_or(Time(0)), j.id));

        let mut blocked: Vec<(NodeIdx, BitSet)> = Vec::new();
        for target in &preempt_suspended {
            if job_overlaps_blocked(target, &blocked) {
                push_blocked(target, &mut blocked);
                continue;
            }
            if self.displaced_waiting_now(target) {
                push_blocked(target, &mut blocked);
                continue;
            }
            if self.sched.cores_free_for_resume(target.id) {
                if self.resume_preempted(target) {
                    push_blocked(target, &mut blocked);
                    if slice > Span(0) && self.gang_enabled_for(target) {
                        self.timer(self.now + slice, Timer::GangSlice);
                    }
                } else {
                    push_blocked(target, &mut blocked);
                }
                continue;
            }
            if slice > Span(0) && self.gang_enabled_for(target) {
                let overlapping: Vec<Arc<Job>> = self
                    .st
                    .jobs
                    .iter()
                    .filter(|other| {
                        other.id != target.id
                            && other.holds_resources()
                            && jobs_overlap_cores(target, other)
                            && (other.state == JobState::Running
                                || (other.state == JobState::Suspended
                                    && other.effective_suspend_cause()
                                        == Some(SuspendCause::Admin)))
                    })
                    .cloned()
                    .collect();
                let all_rotatable = !overlapping.is_empty()
                    && overlapping
                        .iter()
                        .all(|other| self.can_suspend(other) && self.gang_enabled_for(other));
                if all_rotatable {
                    let max_due = overlapping
                        .iter()
                        .map(|other| self.slice_due(other, slice))
                        .max()
                        .unwrap_or(self.now);
                    if self.now >= max_due {
                        let mut all_suspended = true;
                        for other in &overlapping {
                            if !self.suspend_for_preempt(other) {
                                all_suspended = false;
                            }
                        }
                        if all_suspended && self.resume_preempted(target) {
                            push_blocked(target, &mut blocked);
                            self.timer(self.now + slice, Timer::GangSlice);
                            continue;
                        }
                    } else {
                        self.timer(max_due, Timer::GangSlice);
                    }
                }
            }
            push_blocked(target, &mut blocked);
        }

        let admin_released: Vec<Arc<Job>> = self
            .st
            .jobs
            .iter()
            .filter(|j| {
                j.state == JobState::Suspended
                    && j.ending.is_none()
                    && j.holds_resources()
                    && j.effective_suspend_cause() == Some(SuspendCause::AdminWhileReleased)
            })
            .cloned()
            .collect();
        for job in admin_released {
            if job_overlaps_blocked(&job, &blocked) || self.displaced_waiting_now(&job) {
                continue;
            }
            if self
                .sched
                .reclaim_cores_for_resume(job.id, self.now, Time::FAR)
            {
                self.emit(Event::SuspendUpdated {
                    job: job.id,
                    cause: SuspendCause::Admin,
                    at: self.now,
                });
            }
        }
    }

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
        if old.sharing.spare
            || victim.state != JobState::Running
            || victim.ending.is_some()
            || victim.spec.res.reservation.is_some()
        {
            return None;
        }
        // A requeued victim must not be ahead of the job asking it to leave.
        let higher = (part.priority_tier, incoming.priority) > (old.priority_tier, victim.priority);
        let slice = params.scheduler_time_slice;
        let gang_both =
            slice > Span(0) && self.gang_enabled_for(incoming) && self.gang_enabled_for(victim);
        let (action, exempt, allow_same_tier) = match params.preempt_type {
            PreemptType::Partition if part.priority_tier > old.priority_tier => {
                (old.preempt, params.preempt_exempt, false)
            }
            PreemptType::Partition | PreemptType::None
                if part.priority_tier == old.priority_tier
                    && gang_both
                    && old.preempt == Disposition::Suspend =>
            {
                (Disposition::Suspend, params.preempt_exempt, true)
            }
            PreemptType::None | PreemptType::Partition => return None,
            PreemptType::Qos => {
                let db = &self.st.accounts;
                let by = db.qos_id(incoming.spec.qos.as_deref()?)?;
                let other = db.qos_id(victim.spec.qos.as_deref()?)?;
                if !params.accounting.enforce.qos || !db.may_preempt(by, other) {
                    return None;
                }
                let q = db.qos(other)?;
                let exempt = q
                    .preempt_exempt_secs
                    .map_or(params.preempt_exempt, |s| Span::from_secs(i64::from(s)));
                let action = match q.preempt_mode.action {
                    Preempted::Cluster => params.preempt_mode,
                    Preempted::Requeue => Disposition::Requeue,
                    Preempted::Cancel => Disposition::Cancel,
                    Preempted::Suspend => Disposition::Suspend,
                };
                let same_tier = q.preempt_mode.gang && gang_both && action == Disposition::Suspend;
                (action, exempt, same_tier)
            }
        };
        if (!higher && !allow_same_tier) || action == Disposition::Off {
            return None;
        }
        if action == Disposition::Suspend && !self.can_suspend(victim) {
            return None;
        }
        let mut at = victim.start? + exempt;
        if !higher && allow_same_tier {
            at = at.max(self.slice_due(victim, slice));
        }
        Some((action, at, old.priority_tier))
    }

    pub(super) fn consider_preemption(&mut self) {
        let gang_any = self.cfg.params.scheduler_time_slice > Span(0)
            && (self.cfg.params.preempt_gang
                || self.parts.iter().flatten().any(|p| p.preempt_gang));
        if self.cfg.params.preempt_type == PreemptType::None && !gang_any {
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
        let shared = if self.cfg.params.reclaim_licenses {
            self.sched.pools_for_first()
        } else {
            std::collections::BTreeSet::new()
        };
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
            let all_suspend = !indices.is_empty()
                && indices
                    .iter()
                    .all(|&i| victims[i].action == Disposition::Suspend);
            // Each supervisor has its own grace. A run that cannot start once
            // that interval has elapsed is no reason to evict another job.
            let grace = indices
                .iter()
                .filter(|&&i| victims[i].action != Disposition::Suspend)
                .filter_map(|&i| victims[i].job.alloc.as_ref())
                .map(|a| a.grace)
                .max()
                .unwrap_or_default();
            let at = if indices.is_empty() || all_suspend {
                self.now
            } else {
                self.now + grace.max(Span(1))
            };
            let release = indices
                .iter()
                .filter(|&&i| victims[i].action != Disposition::Suspend)
                .flat_map(|&i| {
                    let job = victims[i].job.id;
                    self.active_nodes(job)
                        .into_iter()
                        .map(move |node| (job, node))
                });
            let suspend = indices
                .iter()
                .filter(|&&i| victims[i].action == Disposition::Suspend)
                .map(|&i| victims[i].job.id);
            self.sched
                .would_start_mixed(at, id, index, release, suspend)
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
            if *action == Disposition::Suspend {
                if !self.suspend_for_preempt(job) {
                    self.log(format!(
                        "could not suspend {} for {}",
                        job.run(),
                        incoming.run()
                    ));
                }
            } else {
                self.end(job, EndCause::Yield);
            }
        }
    }
}
