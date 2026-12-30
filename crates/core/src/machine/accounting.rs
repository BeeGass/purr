//! Accounts in the state machine: what a new job gets, the limits on jobs that are not over,
//! what an attempt is charged, and what `sacctmgr` asks for.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use super::{Caller, Core, Timer};
use crate::acct::op::Op;
use crate::acct::{
    Accounts, Admin, Asked, Books, Bound, Change, Charge, Context, Enforce, Grant, NORMAL, ONE,
    Profile, QosFlags, Refusal, Role, Subject, Tres, Usage, Whose, gathered, tres_order,
};
use crate::cluster::PartitionConfig;
use crate::event::Event;
use crate::ids::{JobId, PartIdx};
use crate::job::{Job, Reason};
use crate::msg::{ApiError, ErrorCode, JobChange, Reply};
use crate::reserve::{Period, Reservation};
use crate::spec::JobSpec;
use crate::time::{Span, Time};
use crate::view::accounting::AccountsView;

/// What the core keeps about accounting. All of it can be worked out again.
// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal flags (on, age_policy, age_tracking, age_dirty, moved)
#[derive(Clone, Debug, Default)]
pub(super) struct Accounting {
    /// Accounting is enforced, somebody was added, or a partition says who may use it. Without
    /// that nothing here does anything.
    pub(super) on: bool,
    /// New attempts need a clock when this policy is active.
    pub(super) age_policy: bool,
    /// Keep paused intervals of older attempts even when a cap is removed.
    pub(super) age_tracking: bool,
    /// A transition could change the set of accruing jobs.
    pub(super) age_dirty: bool,
    /// The jobs that are not over, by group, which limits on submitted jobs count.
    submitted: HashMap<Whose, u64>,
    /// The scheduler's numbers of the profiles, by association, QOS, partition and user.
    profiles: HashMap<(u32, Option<u32>, PartIdx, u32), u32>,
    /// The fair-share factor of each association, as of the last calculation.
    pub(super) factors: BTreeMap<u32, f64>,
    /// The largest priority of a QOS and of an association.
    pub(super) most_qos: u32,
    pub(super) most_assoc: u32,
    /// What each partition has of each resource, for the weights of resources.
    pub(super) totals: Vec<HashMap<String, u64>>,
    /// When usage lets a waiting job go, for each limit on usage that holds one.
    pub(super) wakes: BTreeMap<(Whose, Bound, Option<String>), Time>,
    /// When running jobs first use up such a limit.
    pub(super) ends: Option<Time>,
    /// What running jobs add to usage has changed since `ends` was computed.
    pub(super) moved: bool,
    /// The time of the one timer that is set for usage.
    pub(super) armed: Option<Time>,
}

/// What running jobs are still to use of each resource, in resource milliseconds.
type Sums = BTreeMap<String, u128>;

/// The time a job without a limit has to go: Slurm counts it as 2^32 - 1 minutes.
const UNENDING: u128 = u32::MAX as u128 * 60_000;

fn minutes((assoc, sums): (u32, Sums)) -> (u32, Tres) {
    let each = sums.into_iter().map(|(name, ms)| {
        let minutes = u64::try_from(ms / 60_000).unwrap_or(u64::MAX);
        (name, minutes)
    });
    (assoc, each.collect())
}

impl Core {
    /// True if anything about accounts can make a difference.
    pub(super) fn accounting_matters(&self) -> bool {
        let asks = |p: &PartitionConfig| {
            let lists = [
                &p.allow_accounts,
                &p.deny_accounts,
                &p.allow_qos,
                &p.deny_qos,
            ];
            lists.iter().any(|l| !l.is_empty()) || p.qos.is_some()
        };
        self.cfg.params.accounting.enforce != Enforce::default()
            || self.st.accounts.in_use()
            || self
                .cfg
                .partitions
                .iter()
                .chain(self.parts.iter().flatten())
                .any(asks)
    }

    /// Forgets the profiles of an earlier scheduler and counts the jobs that are not over.
    pub(super) fn start_accounting(&mut self) {
        self.acct.on = self.accounting_matters();
        self.reset_accrual();
        self.acct.profiles.clear();
        self.acct.submitted.clear();
        self.timers.retain(|(_, t)| *t != Timer::Usage);
        self.acct.wakes.clear();
        (self.acct.ends, self.acct.armed, self.acct.moved) = (None, None, true);
        self.acct.totals = self.partition_totals();
        if !self.acct.on {
            self.acct.factors.clear();
            return;
        }
        let max_tres = self.cfg.params.accounting.flags.max_tres;
        self.sched.ledger_mut().bill(&self.st.gres_names, max_tres);
        self.recalculate();
        let open: Vec<Arc<Job>> = (self.st.jobs.iter())
            .filter(|j| j.end.is_none())
            .filter_map(|j| self.job(j.id))
            .collect();
        for job in open {
            self.count_job(&job, 1);
        }
    }

    /// The association that a job of this association is charged to in a partition: that of
    /// the same user for this partition, if there is one.
    pub(super) fn assoc_in(&self, assoc: u32, part: &str) -> u32 {
        let db = &self.st.accounts;
        let own = db.assoc(assoc);
        let there = own.and_then(|a| db.assoc_for(&a.account, a.user.as_deref()?, part));
        there.unwrap_or(assoc)
    }

    /// The scheduler's number of the profile of a job in a partition; zero without
    /// accounting.
    pub(super) fn profile(&mut self, spec: &JobSpec, part: PartIdx) -> u32 {
        if !self.acct.on {
            return 0;
        }
        let db = Arc::clone(&self.st.accounts);
        let qos = spec.qos.as_deref().and_then(|q| db.qos_id(q));
        let lost = spec.qos.is_some() && qos.is_none();
        let uid = spec.cred.uid;
        let key = (spec.assoc, qos, part, uid);
        // Without an association it is the account's name that partitions ask about.
        let kept = spec.assoc != 0 && !lost;
        if let Some(&known) = self.acct.profiles.get(&key).filter(|_| kept) {
            return known;
        }
        // A partition that has left the configuration may still have jobs, which their
        // associations and QOS go on counting.
        let there = self.parts.get(part.idx()).and_then(Option::as_ref);
        let gone = there
            .is_none()
            .then(|| PartitionConfig::simple("", Vec::new()));
        let Some(config) = there.or(gone.as_ref()) else {
            return 0;
        };
        let assoc = self.assoc_in(spec.assoc, &config.name);
        let subject = Subject {
            assoc,
            account: spec.account.as_deref(),
            qos,
            uid,
            fair_share: self.acct.factors.get(&assoc).copied(),
        };
        let mut profile = Profile::new(&db, &subject, config, &self.cfg.params.accounting);
        if lost {
            profile.blocked = Some(Reason::InvalidQos);
        }
        let id = self.sched.profile(profile);
        if kept {
            self.acct.profiles.insert(key, id);
        }
        id
    }

    /// The profiles of a job in each of its partitions.
    pub(super) fn profiles(&mut self, spec: &JobSpec, parts: &[PartIdx]) -> Vec<u32> {
        if !self.acct.on {
            return Vec::new();
        }
        parts.iter().map(|&p| self.profile(spec, p)).collect()
    }

    /// The account, QOS and association of a new job in one partition, and its profile there.
    pub(super) fn account_in(
        &mut self,
        who: &Caller,
        spec: &JobSpec,
        part: PartIdx,
    ) -> Result<(Grant, u32), ApiError> {
        let name = self.st.part_names[part.idx()].clone();
        // Accounts and QOS are kept in lower case.
        let lower = |text: &Option<String>| text.as_ref().map(|t| t.to_ascii_lowercase());
        let (account, qos) = (lower(&spec.account), lower(&spec.qos));
        let asked = Asked {
            user: who.name.as_deref(),
            account: account.as_deref(),
            qos: qos.as_deref(),
        };
        let db = Arc::clone(&self.st.accounts);
        let grant = db.grant(asked, &name, &self.cfg.params.accounting);
        let grant = grant.map_err(|refusal| {
            let code = match refusal {
                Refusal::Account => ErrorCode::InvalidAccount,
                Refusal::Qos => ErrorCode::InvalidQos,
            };
            ApiError::new(code, why_refused(who, spec, refusal))
        })?;
        let qos = grant.qos.and_then(|q| db.qos(q));
        if qos.is_some_and(|q| q.flags.has(QosFlags::REQUIRES_RESERVATION))
            && spec.res.reservation.is_none()
        {
            let why = "this QOS only takes jobs with a --reservation";
            return Err(ApiError::new(ErrorCode::InvalidQos, why));
        }
        let mut granted = JobSpec {
            cred: who.cred.clone(),
            res: spec.res.clone(),
            ..JobSpec::default()
        };
        take(&db, &mut granted, Some(&grant));
        let profile = self.profile(&granted, part);
        Ok((grant, profile))
    }

    /// Writes what a job was given into its specification.
    pub(super) fn take_grant(&self, spec: &mut JobSpec, grant: Option<Grant>) {
        take(&self.st.accounts, spec, grant.as_ref());
    }

    /// Refuses a job that would break a limit on submitted jobs in every partition, or, for a
    /// QOS with `DenyOnLimit`, one that breaks a limit by itself.
    pub(super) fn check_submit(
        &mut self,
        spec: &JobSpec,
        parts: &[PartIdx],
        limit: Span,
        count: u64,
    ) -> Result<(), ApiError> {
        if !self.acct.on {
            return Ok(());
        }
        let strict = self.denies_on_limit(spec, parts);
        let mut refused = None;
        for (&part, profile) in parts.iter().zip(self.profiles(spec, parts)) {
            let over = (self.sched.ledger().submit_limits(profile).into_iter())
                .find(|(whose, max, _)| {
                    let now = self.acct.submitted.get(whose).copied().unwrap_or(0);
                    now.saturating_add(count) > *max
                })
                .map(|(_, _, reason)| reason);
            let alone = || {
                let (st, ids) = (&self.st, &self.node_ids);
                self.sched.over_alone(
                    (part, profile),
                    &spec.res,
                    limit,
                    spec.kind == crate::spec::JobKind::Run,
                    &|n| st.gres(n),
                    &|n| ids.get(n).copied(),
                )
            };
            match over.or_else(|| alone().filter(|_| strict)) {
                Some(reason) => refused = Some(reason),
                None => return Ok(()),
            }
        }
        match refused {
            Some(reason) => Err(ApiError {
                limit: Some(reason),
                ..ApiError::new(ErrorCode::AccountingPolicy, explain_refusal(reason))
            }),
            None => Ok(()),
        }
    }

    fn denies_on_limit(&self, spec: &JobSpec, parts: &[PartIdx]) -> bool {
        let db = &self.st.accounts;
        let of_part = (parts.iter()).filter_map(|p| self.part_config(*p)?.qos.as_deref());
        let mut names = spec.qos.as_deref().into_iter().chain(of_part);
        names.any(|name| {
            let qos = db.qos_id(name).and_then(|q| db.qos(q));
            qos.is_some_and(|q| q.flags.has(QosFlags::DENY_ON_LIMIT))
        })
    }

    /// Adds a job that is not over to the groups it counts in, or takes it out again.
    pub(super) fn count_job(&mut self, job: &Job, sign: i64) {
        if !self.acct.on {
            return;
        }
        let Some(&part) = job.parts.first() else {
            return;
        };
        let profile = self.profile(&job.spec, part);
        let groups: Vec<Whose> = self.sched.ledger().charged(profile).collect();
        for whose in groups {
            let n = self.acct.submitted.entry(whose).or_insert(0);
            *n = n.saturating_add_signed(sign);
        }
    }

    /// Counts a running job against its limits in a new scheduler.
    pub(super) fn book(&mut self, job: &Job) {
        if !self.acct.on {
            return;
        }
        let (Some(alloc), Some(&part)) = (&job.alloc, job.parts.first()) else {
            return;
        };
        let profile = self.profile(&job.spec, part);
        let start = job.start.unwrap_or(self.now);
        let end = start + job.suspended_for + job.limit;
        self.sched.book(job.id, profile, alloc, end);
    }

    /// How long the current attempt of a job has run, not counting while it was stopped.
    pub(super) fn ran(&self, job: &Job) -> Span {
        let Some(start) = job.start else {
            return Span(0);
        };
        let end = job.suspended.unwrap_or(self.now);
        let ran = (end - start).0 - job.suspended_for.0;
        Span(ran.max(0))
    }

    /// `UsageFactor` of the QOS of a job, in millionths.
    pub(super) fn usage_factor(&self, job: &Job) -> u64 {
        let db = &self.st.accounts;
        let qos = job.spec.qos.as_deref().and_then(|n| db.qos_id(n));
        qos.and_then(|q| db.qos(q)).map_or(ONE, |q| q.usage_factor)
    }

    /// Records what an attempt that is over used.
    pub(super) fn account_for(&mut self, job: &Job) {
        if !self.acct.on {
            return;
        }
        let (Some(alloc), Some(_)) = (&job.alloc, job.start) else {
            return;
        };
        let db = &self.st.accounts;
        let of_job = job.spec.qos.as_deref().and_then(|n| db.qos_id(n));
        let part = job.parts.first().and_then(|p| self.part_config(*p));
        let of_part = part.and_then(|p| db.qos_id(p.qos.as_deref()?));
        let decays = |id: u32| {
            let flags = db.qos(id).map(|q| q.flags);
            flags.is_none_or(|f| !f.has(QosFlags::NO_DECAY))
        };
        let qos: Vec<(u32, bool)> = (of_job.into_iter())
            .chain(of_part.filter(|p| Some(*p) != of_job))
            .map(|id| (id, decays(id)))
            .collect();
        let assocs: Vec<u32> = db.path(alloc.assoc).map(|(id, _)| id).collect();
        if assocs.is_empty() && qos.is_empty() {
            return;
        }
        let tres = self.tres_of(alloc).into_iter().collect();
        let charge = Charge {
            at: self.now,
            ran: self.ran(job),
            half_life: self.cfg.params.accounting.half_life,
            billing: alloc.billing,
            tres,
            factor: self.usage_factor(job),
            assocs,
            qos,
        };
        let change = Change::Used(Box::new(charge));
        self.emit(Event::Accounts(Box::new(change)));
    }

    /// True for root and the configured operators of this cluster, whatever the accounts say.
    pub(super) fn runs_cluster(&self, who: &Caller) -> bool {
        let uid = who.cred.uid;
        let confined = who.guest || who.scope.is_some();
        !confined && (uid == 0 || self.cfg.params.operators.contains(&uid))
    }

    /// What `AdminLevel` of the caller's user gives.
    pub(super) fn admin_level(&self, who: &Caller) -> Admin {
        if who.guest || who.scope.is_some() {
            return Admin::None;
        }
        let user = who.name.as_deref().and_then(|n| self.st.accounts.user(n));
        user.map_or(Admin::None, |u| u.admin)
    }

    /// True if the caller coordinates the account.
    pub(super) fn coordinates(&self, who: &Caller, account: Option<&str>) -> bool {
        let confined = who.guest || who.scope.is_some();
        let pair = who.name.as_deref().zip(account).filter(|_| !confined);
        pair.is_some_and(|(user, account)| self.st.accounts.coordinates(user, account))
    }

    fn role(&self, who: &Caller) -> Role {
        if self.runs_cluster(who) {
            return Role::Root;
        }
        match self.admin_level(who) {
            Admin::Administrator => Role::Root,
            Admin::Operator => Role::Operator,
            Admin::None => {
                let confined = who.guest || who.scope.is_some();
                let name = who.name.as_deref().filter(|_| !confined);
                Role::User(name.map(str::to_owned))
            }
        }
    }

    /// Runs what `sacctmgr` asks for, or with `commit` false only says what it would do.
    pub(super) fn account_request(&mut self, who: &Caller, op: &Op, commit: bool) -> Reply {
        let db = Arc::clone(&self.st.accounts);
        let jobs = self.st.jobs.clone();
        let running = |assocs: &BTreeSet<u32>, qos: &BTreeSet<u32>| {
            let of_qos = |job: &Job| {
                let name = job.spec.qos.as_deref().and_then(|n| db.qos_id(n));
                name.is_some_and(|q| qos.contains(&q))
            };
            let held = jobs.iter().filter(|j| j.holds_resources());
            let held = held.filter_map(|j| {
                let assoc = j.alloc.as_ref().map_or(0, |a| a.assoc);
                let assoc = if assoc == 0 { j.spec.assoc } else { assoc };
                (assocs.contains(&assoc) || of_qos(j)).then_some((j.id, assoc))
            });
            held.collect()
        };
        let gres = &self.st.gres_names;
        let cfg_nodes = &self.nodes;
        let known = |name: &str| {
            let model = |kind: &str, model: &str| {
                let mut devices = cfg_nodes.iter().flatten().flat_map(|n| &n.devices);
                devices.any(|d| d.kind == kind && d.model.as_deref() == Some(model))
            };
            match name.strip_prefix("gres/") {
                Some(rest) => match rest.split_once(':') {
                    Some((kind, name)) => model(kind, name),
                    None => gres.iter().any(|g| g == rest),
                },
                None => matches!(name, "cpu" | "mem" | "node" | "billing"),
            }
        };
        let static_names: BTreeSet<String> = self
            .cfg
            .params
            .licenses
            .iter()
            .map(|(n, _)| n.clone())
            .collect();
        let static_pools = self.cfg.params.pools().len();
        let held_lic = |key: &str| {
            jobs.iter()
                .filter(|j| j.holds_resources())
                .filter(|j| {
                    j.alloc
                        .as_ref()
                        .is_some_and(|a| a.licenses.iter().any(|(n, c)| n == key && *c > 0))
                })
                .map(|j| j.id)
                .collect()
        };
        let pending_lic = |key: &str| {
            jobs.iter()
                .filter(|j| j.end.is_none() && !j.holds_resources())
                .filter(|j| {
                    j.spec
                        .res
                        .licenses()
                        .and_then(crate::license::parse)
                        .is_some_and(|parsed| parsed.items.iter().any(|(n, _)| *n == key))
                })
                .map(|j| j.id)
                .collect()
        };
        let reservations = &self.st.reservations;
        let now = self.now;
        let reserved_lic = |key: &str| {
            reservations
                .values()
                .filter(|r| r.period.next(now).is_some())
                .filter_map(|r| {
                    let mentioned = r.licenses.iter().any(|(n, _)| n == key);
                    if !mentioned {
                        return None;
                    }
                    let count = r
                        .licenses
                        .iter()
                        .filter(|(n, _)| n == key)
                        .fold(0_u32, |acc, (_, c)| acc.saturating_add(*c));
                    Some((r.name.clone(), count))
                })
                .collect()
        };
        let peak_reserved = |key: &str| peak_reserved_demand(reservations.values(), key, now);
        let cx = Context {
            cluster: &self.cfg.name,
            half_life: self.cfg.params.accounting.half_life,
            tres: &known,
            running: &running,
            static_licenses: &static_names,
            static_pools,
            held_license: &held_lic,
            pending_license: &pending_lic,
            reserved_license: &reserved_lic,
            peak_reserved_license: &peak_reserved,
        };
        let role = self.role(who);
        match db.evaluate(op, role, cx) {
            Err(why) => Reply::Accounted(Err(why)),
            Ok((changes, outcome)) => {
                if commit && !changes.is_empty() {
                    self.change_accounts(changes);
                }
                Reply::Accounted(Ok(outcome))
            }
        }
    }

    /// Records changes to the accounts and takes them up.
    pub(super) fn change_accounts(&mut self, changes: Vec<Change>) {
        let gone: BTreeSet<u32> = (changes.iter())
            .filter_map(|c| match c {
                Change::DropAssoc(id) => Some(*id),
                Change::PutAccount(..)
                | Change::DropAccount(_)
                | Change::PutUser(..)
                | Change::DropUser(_)
                | Change::PutAssoc(..)
                | Change::PutQos(..)
                | Change::DropQos(_)
                | Change::Used(_)
                | Change::Reset { .. }
                | Change::ResetAll(_)
                | Change::Moved { .. }
                | Change::PutResource(..)
                | Change::DropResource(_) => None,
            })
            .collect();
        let waiting: Vec<JobId> = (self.st.jobs.iter())
            .filter(|j| j.end.is_none() && !j.holds_resources())
            .filter(|j| gone.contains(&j.spec.assoc))
            .map(|j| j.id)
            .collect();
        for change in changes {
            self.emit(Event::Accounts(Box::new(change)));
        }
        // What waits for an association that is no more never starts.
        for id in waiting {
            // Ending an earlier job may already have cancelled its dependents.
            if let Some(job) = self.job(id).filter(|j| j.end.is_none()) {
                self.finish_pending(&job, None, Reason::InvalidAccount);
            }
        }
        self.rebuild();
        self.reprioritize();
        self.arm_priorities();
    }
}

/// Peak overlapping demand for license `key` across all live reservations from `now` onward.
fn peak_reserved_demand<'a>(
    reservations: impl Iterator<Item = &'a Reservation>,
    key: &str,
    now: Time,
) -> u32 {
    let relevant: Vec<(Period, u32)> = reservations
        .filter(|r| r.period.next(now).is_some())
        .filter_map(|r| {
            let demand = r
                .licenses
                .iter()
                .filter(|(n, _)| n == key)
                .fold(0_u32, |acc, (_, c)| acc.saturating_add(*c));
            (demand > 0).then_some((r.period, demand))
        })
        .collect();
    if relevant.is_empty() {
        return 0;
    }
    let steps = relevant.len().saturating_mul(200).clamp(200, 10_000);
    let mut at = now;
    let mut peak = 0_u32;
    for _ in 0..steps {
        let active = relevant
            .iter()
            .filter(|(period, _)| period.is_on(at))
            .fold(0_u32, |acc, (_, count)| acc.saturating_add(*count));
        peak = peak.max(active);
        let Some(next) = relevant
            .iter()
            .filter_map(|(period, _)| period.turn(at))
            .min()
        else {
            break;
        };
        if next <= at {
            break;
        }
        at = next;
    }
    peak
}

/// Writes a grant into a specification; without accounting a job has no QOS of its own.
fn take(db: &Accounts, spec: &mut JobSpec, grant: Option<&Grant>) {
    let Some(grant) = grant else {
        spec.qos = None;
        spec.assoc = 0;
        return;
    };
    spec.account.clone_from(&grant.account);
    spec.qos = grant.qos.and_then(|q| db.qos(q)).map(|q| q.name.clone());
    spec.assoc = grant.assoc;
}

fn why_refused(who: &Caller, spec: &JobSpec, refusal: Refusal) -> String {
    let user = who.name.as_deref().unwrap_or("this user");
    match refusal {
        Refusal::Account => match &spec.account {
            Some(a) => format!("{user} has no association with account {a}"),
            None => format!("{user} has no association: `sacctmgr add user {user} account=...`"),
        },
        Refusal::Qos => match &spec.qos {
            Some(q) => format!("there is no QOS {q}, or the association of {user} may not use it"),
            None => format!("the association of {user} allows no QOS"),
        },
    }
}

fn explain_refusal(reason: Reason) -> String {
    format!(
        "the limit behind {} does not let this job be queued",
        reason.name()
    )
}

impl Core {
    /// The name of the user a job belongs to, from its association, or from the caller's if
    /// that is the owner.
    pub(super) fn owner_name(&self, who: &Caller, job: &Job) -> Option<Arc<str>> {
        let assoc = self.st.accounts.assoc(job.spec.assoc);
        match assoc.and_then(|a| a.user.as_deref()) {
            Some(user) => Some(user.into()),
            None => who
                .name
                .clone()
                .filter(|_| who.cred.uid == job.spec.cred.uid),
        }
    }

    /// What `scontrol update` of a job's account or QOS comes to, or why it may not be made.
    /// Other changes are left as they are.
    pub(super) fn accounted_change(
        &self,
        who: &Caller,
        job: &Job,
        change: &JobChange,
    ) -> Result<JobChange, ErrorCode> {
        let db = &self.st.accounts;
        let policy = &self.cfg.params.accounting.enforce;
        let operator = self.is_operator(who);
        // Accounts and QOS are kept in lower case.
        let kept = |name: &str| {
            if self.acct.on {
                name.to_ascii_lowercase()
            } else {
                name.to_owned()
            }
        };
        match change {
            JobChange::Account { name, .. } => {
                let name = &kept(name);
                let owner = self.owner_name(who, job);
                let part = job.parts.first().and_then(|p| self.part_config(*p));
                let part = part.map_or("", |p| p.name.as_str());
                let assoc = owner.and_then(|u| db.assoc_for(name, &u, part));
                if let Some(assoc) = assoc {
                    let qos = job.spec.qos.as_deref().unwrap_or(NORMAL);
                    if policy.qos && !operator && !db.allowed_qos(assoc).contains(qos) {
                        return Err(ErrorCode::InvalidQos);
                    }
                } else if policy.associations && !operator {
                    return Err(ErrorCode::InvalidAccount);
                }
                Ok(JobChange::Account {
                    name: name.clone(),
                    assoc: assoc.unwrap_or(0),
                })
            }
            JobChange::Qos(name) => {
                let name = &kept(name);
                if !self.acct.on {
                    // As at submission: there is nothing but the usual one.
                    let fine = name == NORMAL;
                    return fine
                        .then(|| JobChange::Qos(name.clone()))
                        .ok_or(ErrorCode::InvalidQos);
                }
                let Some(qos) = db.qos_id(name).and_then(|q| db.qos(q)) else {
                    return Err(ErrorCode::InvalidQos);
                };
                let assoc = job.spec.assoc;
                let allowed = assoc == 0 || db.allowed_qos(assoc).contains(name.as_str());
                let reserved = job.spec.res.reservation.is_some()
                    || !qos.flags.has(QosFlags::REQUIRES_RESERVATION);
                if !reserved || policy.qos && !allowed && !operator {
                    return Err(ErrorCode::InvalidQos);
                }
                Ok(JobChange::Qos(name.clone()))
            }
            _ => Ok(change.clone()),
        }
    }
}

impl Core {
    /// True if anything about accounts makes a difference here.
    #[must_use]
    pub fn accounting_active(&self) -> bool {
        self.acct.on
    }

    /// The accounts with what has been used and what runs now.
    #[must_use]
    pub fn accounts_view(&self) -> AccountsView {
        let half = self.cfg.params.accounting.half_life;
        let now = self.now;
        let mut usage = Books::clone(&self.st.usage);
        for kept in usage.assocs.values_mut() {
            *kept = kept.at(now, half);
        }
        let db = &self.st.accounts;
        for (id, kept) in &mut usage.qos {
            let flags = db.qos(*id).map(|q| q.flags);
            let decays = flags.is_none_or(|f| !f.has(QosFlags::NO_DECAY));
            *kept = kept.at(now, if decays { half } else { Span(0) });
        }
        let mut held: BTreeMap<Whose, (u64, Tres)> = BTreeMap::new();
        let mut remaining: BTreeMap<u32, Sums> = BTreeMap::new();
        for job in self.st.jobs.iter().filter(|j| j.holds_resources()) {
            self.running_usage(job, &mut usage, &mut held, &mut remaining);
        }
        let mut names: BTreeSet<String> = ["cpu", "mem", "energy", "node", "billing"]
            .map(str::to_owned)
            .into();
        names.extend(["fs/disk", "vmem", "pages"].map(str::to_owned));
        let kinds = self.st.gres_names.iter().map(|n| format!("gres/{n}"));
        names.extend(kinds);
        for node in self.nodes.iter().flatten() {
            for d in &node.devices {
                if let Some(model) = &d.model {
                    names.insert(format!("gres/{}:{model}", d.kind));
                }
            }
        }
        let mut tres: Vec<String> = names.into_iter().collect();
        tres.sort_by(|a, b| tres_order(a).cmp(&tres_order(b)));
        AccountsView {
            cluster: self.cfg.name.clone(),
            accounts: Arc::clone(&self.st.accounts),
            usage,
            factors: self.acct.factors.iter().map(|(&i, &f)| (i, f)).collect(),
            held: held.into_iter().map(|(w, (n, t))| (w, n, t)).collect(),
            remaining: remaining.into_iter().map(minutes).collect(),
            submitted: (self.acct.submitted.iter())
                .map(|(&w, &n)| (w, n))
                .collect::<BTreeMap<_, _>>()
                .into_iter()
                .collect(),
            tres,
            policy: self.cfg.params.accounting.clone(),
            now,
            reader: None,
            operator: false,
            may_coordinate: false,
            accruing: self.accruing(),
        }
    }

    /// Adds what one running job has gathered and holds.
    fn running_usage(
        &self,
        job: &Job,
        usage: &mut Books,
        held: &mut BTreeMap<Whose, (u64, Tres)>,
        remaining: &mut BTreeMap<u32, Sums>,
    ) {
        let Some(alloc) = &job.alloc else {
            return;
        };
        let db = &self.st.accounts;
        let half = self.cfg.params.accounting.half_life;
        let tres = self.tres_of(alloc);
        let ran = self.ran(job);
        let factor = u128::from(self.usage_factor(job));
        let left = if job.limit.is_unlimited() {
            UNENDING
        } else {
            u128::from((job.limit.0 - ran.0).max(0) as u64)
        };
        let add = |kept: &mut Usage, half: Span| {
            let of = |amount: u64| gathered(u128::from(amount) * factor, ran, half);
            kept.billing += of(alloc.billing);
            kept.wall += of(1);
            for (name, amount) in &tres {
                *kept.tres.entry(name.clone()).or_default() += of(*amount);
            }
        };
        let assocs: Vec<u32> = db.path(alloc.assoc).map(|(id, _)| id).collect();
        let mut groups: Vec<Whose> = assocs.iter().map(|&id| Whose::Assoc(id)).collect();
        for &id in &assocs {
            add(usage.assocs.entry(id).or_default(), half);
            let still = remaining.entry(id).or_default();
            for (name, amount) in &tres {
                let slot = still.entry(name.clone()).or_default();
                *slot = slot.saturating_add(u128::from(*amount) * left);
            }
        }
        let account = db.assoc(alloc.assoc).map_or(0, |a| a.parent);
        let part = job.parts.first().and_then(|p| self.part_config(*p));
        let names = [job.spec.qos.as_deref(), part.and_then(|p| p.qos.as_deref())];
        let ids: BTreeSet<u32> = (names.into_iter().flatten())
            .filter_map(|n| db.qos_id(n))
            .collect();
        for id in ids {
            let flags = db.qos(id).map(|q| q.flags);
            let decays = flags.is_none_or(|f| !f.has(QosFlags::NO_DECAY));
            add(
                usage.qos.entry(id).or_default(),
                if decays { half } else { Span(0) },
            );
            groups.extend([
                Whose::Qos(id),
                Whose::QosUser(id, job.spec.cred.uid),
                Whose::QosAccount(id, account),
            ]);
        }
        for group in groups {
            let slot = held.entry(group).or_default();
            slot.0 += 1;
            for (name, amount) in &tres {
                *slot.1.entry(name.clone()).or_default() += amount;
            }
        }
    }
}
