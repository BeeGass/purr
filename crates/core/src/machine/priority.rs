//! Priorities: the factors of `priority/multifactor`, and fair share among them.

use std::collections::{BTreeMap, HashMap};

use super::{Core, Timer};
use crate::acct::{Accounts, FairShare, ONE, PER_SECOND, QosFlags, gathered, tres_of};
use crate::cluster::PartitionConfig;
use crate::event::Event;
use crate::ids::{JobId, PartIdx};
use crate::job::{Job, JobState};
use crate::spec::{JobSpec, MemReq, Per, Resources};
use crate::time::{Span, Time};
use crate::view::accounting::{Factors, PrioritiesView, PriorityRow};

/// How often priorities are computed if `PriorityCalcPeriod` says nothing.
const DEFAULT_PERIOD: Span = Span::from_mins(5);

/// Priority of every job as long as no factor of accounting has a weight.
const BASE_PRIORITY: i64 = 1_000_000;

/// `weight * part / whole`, with the fraction kept between zero and one.
fn share(weight: u32, part: i64, whole: i64) -> i64 {
    let whole = whole.max(1);
    let scaled = i128::from(weight) * i128::from(part.clamp(0, whole)) / i128::from(whole);
    scaled as i64
}

/// A factor of a number against the largest there is, or with `raw` the number itself.
fn relative(weight: u32, value: u32, largest: u32, raw: bool) -> i64 {
    if raw {
        return i64::from(weight).saturating_mul(i64::from(value));
    }
    share(weight, i64::from(value), i64::from(largest))
}

/// What a request comes to at least, by the names of `PriorityWeightTRES`.
fn asked(res: &Resources, name: &str) -> u64 {
    let nodes = u64::from(res.min_nodes.max(1));
    let tasks = u64::from(res.ntasks.unwrap_or(1).max(res.min_nodes).max(1));
    let cpus = (tasks * u64::from(res.cpus_per_task.unwrap_or(1).max(1)))
        .max(res.gpu_cpus(nodes, tasks))
        .max(nodes * u64::from(res.min_cpus()));
    match name {
        "cpu" | "billing" => cpus,
        "node" => nodes,
        "mem" => match res.mem {
            Some(MemReq::PerNode(m)) => m.saturating_mul(nodes),
            Some(MemReq::PerCpu(m)) => m.saturating_mul(cpus),
            Some(MemReq::PerGpu(_) | MemReq::WholeNode) | None => 0,
        },
        _ => {
            // exhaustive-ok: primitive &str match for license/ and gres/ prefixes
            if let Some(lic) = name
                .strip_prefix("license/")
                .or_else(|| name.strip_prefix("lic/"))
            {
                let Some(text) = res.licenses() else {
                    return 0;
                };
                let Some(parsed) = crate::license::parse(text) else {
                    return 0;
                };
                let matches = parsed
                    .items
                    .iter()
                    .filter(|(n, _)| n.eq_ignore_ascii_case(lic))
                    .map(|(_, c)| u64::from(*c));
                return if parsed.any {
                    matches.max().unwrap_or(0)
                } else {
                    matches.fold(0_u64, u64::saturating_add)
                };
            }
            let kinds = res.gres.iter().filter(|g| {
                let kind = name.strip_prefix("gres/");
                let model = g.model.as_deref().map(|m| format!("{}:{m}", g.kind));
                kind.is_some_and(|k| k == g.kind || model.as_deref() == Some(k))
            });
            kinds
                .map(|g| {
                    let times = match g.per {
                        Per::Node => nodes,
                        Per::Task => tasks,
                        Per::Job => 1,
                    };
                    u64::from(g.count) * times
                })
                .sum()
        }
    }
}

impl Core {
    /// Since when a job has been gaining age: from when it could have started, or with
    /// `PriorityFlags=ACCRUE_ALWAYS` from when it was submitted.
    pub(super) fn age_from(&self, job: &Job) -> Time {
        if self.cfg.params.accounting.flags.accrue_always {
            return job.submit;
        }
        self.now - job.accrued(self.now)
    }

    /// The priority of a job with a time limit that has been gaining age since `since`.
    pub(super) fn priority(
        &self,
        spec: &JobSpec,
        parts: &[PartIdx],
        limit: Span,
        since: Time,
    ) -> u32 {
        self.factors(spec, parts, limit, since).total()
    }

    /// What the priority of such a job is made of.
    pub(super) fn factors(
        &self,
        spec: &JobSpec,
        parts: &[PartIdx],
        limit: Span,
        since: Time,
    ) -> Factors {
        let w = &self.cfg.params.weights;
        let policy = &self.cfg.params.accounting;
        // Without the factors of accounting, jobs start from a base, so that `--nice` works
        // both ways.
        let pure = w.fairshare > 0 || w.qos > 0 || w.assoc > 0 || !policy.tres_weights.is_empty();
        let mut out = Factors {
            base: if pure { 0 } else { BASE_PRIORITY },
            nice: i64::from(spec.nice),
            age: share(w.age, (self.now - since).0, w.max_age.0),
            ..Factors::default()
        };
        if w.job_size > 0 {
            out.job_size = self.size_factor(spec, limit);
        }
        if w.partition > 0 {
            let factor = |p: &PartitionConfig| u32::from(p.priority_factor);
            let most = self.parts.iter().flatten().map(factor).max();
            let mine = parts
                .iter()
                .filter_map(|i| self.part_config(*i).map(factor));
            let raw = policy.flags.raw_partition;
            let mine = mine.max().unwrap_or(0);
            out.partition = relative(w.partition, mine, most.unwrap_or(1), raw);
        }
        if self.acct.on || !policy.tres_weights.is_empty() {
            self.accounted_factors(spec, parts, &mut out);
        }
        out
    }

    /// The waiting jobs with what their priorities are made of, for `sprio`: one row for each
    /// partition a job asks for. A job has one priority, in which its best partition counts,
    /// so the rows of one job say the same.
    #[must_use]
    pub fn priorities(&self, sees: impl Fn(&Job) -> bool) -> PrioritiesView {
        // A held job has no priority to take apart.
        let waiting =
            (self.st.jobs.iter()).filter(|j| j.state == JobState::Pending && j.hold.is_none());
        let mut jobs = Vec::new();
        for job in waiting.filter(|j| sees(j)) {
            let since = self.age_from(job);
            let factors = self.factors(&job.spec, &job.parts, job.limit, since);
            for part in &job.parts {
                let Some(partition) = self.st.part_names.get(part.idx()) else {
                    continue;
                };
                jobs.push(PriorityRow {
                    job: job.id,
                    partition: partition.clone(),
                    uid: job.spec.cred.uid,
                    account: job.spec.account.clone(),
                    qos: job.spec.qos.clone(),
                    priority: job.priority,
                    factors: factors.clone(),
                });
            }
        }
        PrioritiesView {
            jobs,
            weights: self.cfg.params.weights,
            tres_weights: self.cfg.params.accounting.tres_weights.clone(),
        }
    }

    /// The job size factor: the part of the nodes and of the processors that it asks for,
    /// or with `SMALL_RELATIVE_TO_TIME` its processors for each minute of its time limit
    /// against all of them.
    fn size_factor(&self, spec: &JobSpec, limit: Span) -> i64 {
        let w = &self.cfg.params.weights;
        let configured = self.nodes.iter().flatten();
        let cpus: i64 = configured.clone().map(|n| i64::from(n.cpus())).sum();
        let nodes = configured.count() as i64;
        let want_cpus = asked(&spec.res, "cpu") as i64;
        let want_nodes = i64::from(spec.res.min_nodes.max(1));
        if self.cfg.params.accounting.flags.small_relative_to_time {
            let minutes = if limit.is_unlimited() {
                return 0;
            } else {
                (limit.secs() / 60).max(1)
            };
            return share(w.job_size, want_cpus, cpus.saturating_mul(minutes));
        }
        let size = share(
            w.job_size,
            want_nodes
                .saturating_mul(cpus)
                .saturating_add(want_cpus.saturating_mul(nodes)),
            nodes.saturating_mul(cpus).saturating_mul(2),
        );
        if w.favor_small {
            i64::from(w.job_size) - size
        } else {
            size
        }
    }

    /// The factors that the accounts give a job: fair share, QOS, association and resources.
    fn accounted_factors(&self, spec: &JobSpec, parts: &[PartIdx], out: &mut Factors) {
        let w = &self.cfg.params.weights;
        let policy = &self.cfg.params.accounting;
        let db = &self.st.accounts;
        if self.acct.on {
            if w.fairshare > 0 {
                let factor = self.acct.factors.get(&spec.assoc).copied().unwrap_or(0.0);
                out.fair_share = (f64::from(w.fairshare) * factor) as i64;
            }
            if w.qos > 0 {
                let qos = spec.qos.as_deref().and_then(|n| db.qos_id(n));
                let mine = qos.and_then(|q| db.qos(q)).map_or(0, |q| q.priority);
                out.qos = relative(w.qos, mine, self.acct.most_qos, policy.flags.raw_qos);
            }
            if w.assoc > 0 {
                let mine = db.priority(spec.assoc).unwrap_or(0);
                out.assoc = relative(w.assoc, mine, self.acct.most_assoc, policy.flags.raw_assoc);
            }
        }
        let total = parts.first().and_then(|i| self.acct.totals.get(i.idx()));
        for (name, weight) in &policy.tres_weights {
            let want = asked(&spec.res, name);
            let all = total.and_then(|t| t.get(name)).copied().unwrap_or(0);
            let value = if policy.flags.raw_tres {
                i64::try_from(u64::from(*weight).saturating_mul(want)).unwrap_or(i64::MAX)
            } else if all > 0 {
                share(*weight, want.min(all) as i64, all as i64)
            } else {
                0
            };
            out.tres.push((name.clone(), value));
        }
    }

    /// What each partition has in all, for the factors of `PriorityWeightTRES`.
    pub(super) fn partition_totals(&self) -> Vec<HashMap<String, u64>> {
        if self.cfg.params.accounting.tres_weights.is_empty() {
            return Vec::new();
        }
        let dynamic = self.st.accounts.effective_licenses();
        let each = |p: &Option<PartitionConfig>| {
            let mut out: HashMap<String, u64> = HashMap::new();
            let nodes = p.iter().flat_map(|p| &p.nodes);
            for node in nodes.filter_map(|n| self.nodes.get(self.node_ids.get(n)?.idx())?.as_ref())
            {
                let mut add = |name: String, amount: u64| *out.entry(name).or_insert(0) += amount;
                add("cpu".to_owned(), u64::from(node.cpus()));
                add("billing".to_owned(), u64::from(node.cpus()));
                add("mem".to_owned(), node.mem_mb);
                add("node".to_owned(), 1);
                for d in &node.devices {
                    add(format!("gres/{}", d.kind), 1);
                    if let Some(model) = &d.model {
                        add(format!("gres/{}:{model}", d.kind), 1);
                    }
                    if let Some(shared) = &d.shared_as {
                        add(format!("gres/{shared}"), u64::from(d.units));
                    }
                }
                for c in &node.counts {
                    add(format!("gres/{}", c.kind), u64::from(c.count));
                }
            }
            for (name, count) in &self.cfg.params.licenses {
                *out.entry(format!("license/{}", name.to_ascii_lowercase()))
                    .or_insert(0) += u64::from(*count);
            }
            for (name, count) in &dynamic {
                if !self.cfg.params.licenses.iter().any(|(n, _)| n == name) {
                    *out.entry(format!("license/{}", name.to_ascii_lowercase()))
                        .or_insert(0) += u64::from(*count);
                }
            }
            out
        };
        self.parts.iter().map(each).collect()
    }

    /// Billing usage of every association by now, what running jobs have gathered included.
    pub(super) fn usage_now(&self) -> BTreeMap<u32, u128> {
        let half = self.cfg.params.accounting.half_life;
        let mut out: BTreeMap<u32, u128> = (self.st.usage.assocs.iter())
            .map(|(id, u)| (*id, u.at(self.now, half).billing))
            .collect();
        let db = &self.st.accounts;
        for job in self.st.jobs.iter().filter(|j| j.holds_resources()) {
            let Some(alloc) = job.alloc.as_ref().filter(|a| a.assoc != 0) else {
                continue;
            };
            let factor = self.usage_factor(job);
            let rate = u128::from(alloc.billing) * u128::from(factor);
            let ran = gathered(rate, self.ran(job), half);
            for (id, _) in db.path(alloc.assoc) {
                *out.entry(id).or_insert(0) += ran;
            }
        }
        out
    }

    /// Works out anew what priorities are measured against: the fair-share factors and the
    /// largest priorities of QOS and associations.
    pub(super) fn recalculate(&mut self) {
        if !self.acct.on {
            return;
        }
        let db = &self.st.accounts;
        self.acct.most_qos = db.all_qos().map(|(_, q)| q.priority).max().unwrap_or(0);
        let priorities = db.assocs().filter_map(|(_, a)| a.priority);
        self.acct.most_assoc = priorities.max().unwrap_or(0);
        let thresholds = db.all_qos().any(|(_, q)| q.usage_threshold.is_some());
        if self.cfg.params.weights.fairshare == 0 && !thresholds {
            return;
        }
        let usage = self.usage_now();
        let used = |id: u32| usage.get(&id).copied().unwrap_or(0) / PER_SECOND;
        let shares = FairShare::compute(db, &used, &self.cfg.params.accounting);
        self.acct.factors = (shares.into_iter())
            .filter_map(|(id, s)| Some((id, s.factor?)))
            .collect();
    }

    /// The associations that are below the fair share that a QOS with
    /// `EnforceUsageThreshold` asks of them.
    fn starved(&self) -> Vec<(u32, u32)> {
        let flag = QosFlags::ENFORCE_USAGE_THRESHOLD;
        let mut out = Vec::new();
        for (qos, config) in self.st.accounts.all_qos() {
            let Some(threshold) = config.usage_threshold.filter(|_| config.flags.has(flag)) else {
                continue;
            };
            let least = threshold as f64 / ONE as f64;
            let below = self.acct.factors.iter().filter(|(_, f)| **f < least);
            out.extend(below.map(|(&assoc, _)| (qos, assoc)));
        }
        out
    }

    /// Brings priorities that depend on time or on what was used up to date.
    pub(super) fn reprioritize(&mut self) {
        self.sync_accrual();
        let starved = self.starved();
        self.recalculate();
        // Who falls below such a threshold, or comes back above it, changes what may start.
        if self.starved() != starved {
            self.rebuild();
        }
        let mut changed: Vec<(JobId, u32)> = Vec::new();
        for j in self.st.jobs.iter() {
            if j.state == JobState::Pending && !j.priority_fixed {
                let p = self.priority(&j.spec, &j.parts, j.limit, self.age_from(j));
                if p != j.priority {
                    changed.push((j.id, p));
                }
            }
        }
        self.change_priorities(changed);
    }

    /// Apply one stable order to the journal and the scheduler's queue.
    pub(super) fn change_priorities(&mut self, changed: Vec<(JobId, u32)>) {
        if changed.is_empty() {
            return;
        }
        let queued: HashMap<JobId, u32> = changed.iter().copied().collect();
        self.emit(Event::Reprioritized(changed));
        self.sched.reprioritize(&queued);
    }

    /// Sets the timer of the next calculation, if priorities or what may start change as
    /// time passes.
    pub(super) fn arm_priorities(&mut self) {
        self.timers.retain(|(_, t)| *t != Timer::Priorities);
        let qos =
            |accounts: &Accounts| accounts.all_qos().any(|(_, q)| q.usage_threshold.is_some());
        let thresholds = self.acct.on && qos(&self.st.accounts);
        if !self.cfg.params.weights.is_fifo() || thresholds {
            let period = self.cfg.params.accounting.calc_period;
            let period = if period.0 > 0 { period } else { DEFAULT_PERIOD };
            self.timer(self.now + period, Timer::Priorities);
        }
    }

    /// Everything an allocation holds, by the names of the resources.
    pub(super) fn tres_of(&self, alloc: &crate::job::Alloc) -> crate::acct::Tres {
        let node = |i: usize| self.nodes.get(i)?.as_deref();
        tres_of(alloc, &node, &self.st.gres_names)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cluster::PartitionState;
    use crate::machine::tests::{ROOT, World, config, failed};
    use crate::msg::Request;
    use crate::spec::{JobSpec, Resources};

    #[test]
    fn tres_priority_weights_score_licenses_even_without_accounting_db() {
        let mut cfg = config(1);
        cfg.params.licenses = vec![("eda".into(), 4)];
        cfg.params.accounting.tres_weights =
            vec![("cpu".into(), 1000), ("license/eda".into(), 4000)];
        let mut w = World::with(cfg);
        // Keep jobs unheld and pending so `Core::priorities` includes them.
        assert_eq!(
            failed(&w.ask(
                ROOT,
                Request::UpdatePartition {
                    name: "main".into(),
                    state: PartitionState::Down,
                }
            )),
            None
        );

        let with_lic = |lic: &str| JobSpec {
            limit: Some(Span::from_mins(10)),
            res: {
                let mut res = Resources {
                    ntasks: Some(1),
                    cpus_per_task: Some(1),
                    ..Resources::default()
                };
                res.set_extras(|e| e.licenses = Some(lic.into()));
                res
            },
            ..JobSpec::default()
        };
        let high = w.submit(with_lic("eda:3"));
        let low = w.submit(with_lic("eda:1"));
        assert!(
            w.job(high).priority > w.job(low).priority,
            "expected eda:3 ({}) > eda:1 ({})",
            w.job(high).priority,
            w.job(low).priority
        );
        let view = w.core.priorities(|_| true);
        let p_high = view.jobs.iter().find(|r| r.job == high);
        let p_low = view.jobs.iter().find(|r| r.job == low);
        let lic_val = |row: Option<&PriorityRow>| {
            row.and_then(|r| {
                r.factors
                    .tres
                    .iter()
                    .find(|(k, _)| k == "license/eda")
                    .map(|(_, v)| *v)
            })
        };
        assert_eq!(lic_val(p_high), Some(3000));
        assert_eq!(lic_val(p_low), Some(1000));
    }
}
