//! Pick the pending attempts that may earn age. Existing holders go first.
//! All charged groups must have room before any one counter is increased.

use super::Core;
use crate::accrual::Clock;
use crate::acct::{Count, Whose};
use crate::event::Event;
use crate::job::{Job, JobState};
use std::collections::BTreeMap;

type Counts = BTreeMap<Whose, u64>;

/// The same association can have both an inherited user maximum and a
/// group limit. It contributes once and must satisfy the stricter limit.
fn stricter(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        _ => a.or(b),
    }
}

impl Core {
    pub(super) fn reset_accrual(&mut self) {
        let policy = &self.cfg.params.accounting;
        let db = &self.st.accounts;
        self.acct.age_policy = policy.flags.accrue_always
            || policy.enforce.limits
                && (db.assocs().any(|(_, a)| {
                    a.limits.count(Count::GrpJobsAccrue).is_some()
                        || a.limits.count(Count::MaxJobsAccrue).is_some()
                }) || db.all_qos().any(|(_, q)| {
                    [
                        Count::GrpJobsAccrue,
                        Count::MaxJobsAccruePu,
                        Count::MaxJobsAccruePa,
                    ]
                    .iter()
                    .any(|&k| q.limits.count(k).is_some())
                }));
        self.acct.age_tracking = self.acct.age_policy
            || self
                .st
                .jobs
                .iter()
                .any(|job| job.state == JobState::Pending && job.accrual.is_some());
        self.acct.age_dirty = self.acct.age_tracking;
    }

    /// The first pending partition selects the association. In contrast
    /// with running caps, only the job's own QOS participates in accrual.
    fn age_groups(&self, job: &Job) -> Vec<(Whose, Option<u64>)> {
        let db = &self.st.accounts;
        let spec = &job.spec;
        let assoc = job
            .parts
            .first()
            .and_then(|p| self.st.part_names.get(p.idx()))
            .map_or(spec.assoc, |part| self.assoc_in(spec.assoc, part));
        let account = db.assoc(assoc).map_or(0, |a| a.parent);
        let mut groups = Vec::new();
        let mut qos_group = None;
        let mut qos_user = None;
        if let Some(id) = spec.qos.as_deref().and_then(|name| db.qos_id(name))
            && let Some(q) = db.qos(id)
        {
            qos_group = q.limits.count(Count::GrpJobsAccrue);
            qos_user = q.limits.count(Count::MaxJobsAccruePu);
            groups.push((Whose::Qos(id), qos_group));
            groups.push((Whose::QosUser(id, spec.cred.uid), qos_user));
            groups.push((
                Whose::QosAccount(id, account),
                q.limits.count(Count::MaxJobsAccruePa),
            ));
        }
        let inherited = if qos_user.is_none() {
            db.path(assoc)
                .find_map(|(_, a)| a.limits.count(Count::MaxJobsAccrue))
        } else {
            None
        };
        for (id, a) in db.path(assoc) {
            let group = if qos_group.is_none() {
                a.limits.count(Count::GrpJobsAccrue)
            } else {
                None
            };
            let limit = if id == assoc {
                stricter(inherited, group)
            } else {
                group
            };
            groups.push((Whose::Assoc(id), limit));
        }
        groups
    }

    /// Derived for the account view, without keeping per-event counters on
    /// the default path. Limits can be absent or disabled while jobs accrue.
    pub(super) fn accruing(&self) -> Vec<(Whose, u64)> {
        let mut counts = Counts::new();
        for job in self
            .st
            .jobs
            .iter()
            .filter(|j| j.state == JobState::Pending && j.accrue_time().is_some())
        {
            for (group, _) in self.age_groups(job) {
                *counts.entry(group).or_default() += 1;
            }
        }
        counts.into_iter().collect()
    }

    /// Called only at transition boundaries. All observed decisions use the
    /// same controller time. A replay applies the recorded clocks directly.
    pub(super) fn sync_accrual(&mut self) {
        if !self.acct.age_dirty {
            return;
        }
        self.acct.age_dirty = false;
        let always = self.cfg.params.accounting.flags.accrue_always;
        let mut pending = self
            .st
            .jobs
            .iter()
            .filter(|j| {
                j.state == JobState::Pending && (self.acct.age_policy || j.accrual.is_some())
            })
            .collect::<Vec<_>>();
        if pending.is_empty() {
            self.acct.age_tracking = self.acct.age_policy;
            return;
        }
        pending.sort_unstable_by_key(|job| {
            let clock = job.accrual.as_deref().copied().unwrap_or_default();
            (
                clock.since.is_none(),
                clock.waiting.unwrap_or(job.eligible),
                job.submit,
                job.id,
            )
        });
        let mut counts = Counts::new();
        let mut changes = Vec::new();
        let mut priorities = Vec::new();
        for job in pending {
            let eligible = job.age_eligible();
            let next = if always {
                Clock::running(job.submit)
            } else {
                let current = job.accrual.as_deref().copied().unwrap_or_else(|| {
                    if eligible {
                        Clock::running(job.eligible.min(self.now))
                    } else {
                        Clock::default()
                    }
                });
                let mut room = true;
                if eligible && self.acct.age_policy {
                    let groups = self.age_groups(job);
                    room =
                        crate::accrual::room(groups.iter().map(|(group, limit)| {
                            (counts.get(group).copied().unwrap_or(0), *limit)
                        }));
                    if room {
                        for (group, _) in groups {
                            *counts.entry(group).or_default() += 1;
                        }
                    }
                }
                current.decide(self.now, eligible, room)
            };
            if job.accrual.as_deref() != Some(&next) {
                changes.push((job.run(), next));
                // A requeue resets the clock. Do not let the new attempt run
                // ahead of somebody else using the score of the previous one.
                if self.cfg.params.weights.age > 0 && !job.priority_fixed {
                    let since = self.now - next.earned(self.now);
                    let priority = self.priority(&job.spec, &job.parts, job.limit, since);
                    if job.priority != priority {
                        priorities.push((job.id, priority));
                    }
                }
            }
        }
        // Bound each journal event even for a site-wide policy change.
        for group in changes.chunks(4096) {
            self.emit(Event::Accrual(group.to_vec()));
        }
        self.change_priorities(priorities);
    }
}
