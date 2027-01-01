//! The promises that limits make, held against the jobs themselves and apart from the
//! controller's bookkeeping: a job starts within every limit on it, is queued within every
//! limit on submission, waits for a limit only while it would break it, and what the
//! controller counts of each group is what its jobs come to.

mod grants;
#[cfg(test)]
mod tests;

pub(in crate::world) use grants::Grants;

use std::collections::BTreeMap;

use purr_core::acct::{Accounts, Amount, Bound, Count, Limits, QosFlags, TresClass, Whose};
use purr_core::event::Event;
use purr_core::ids::PartIdx;
use purr_core::job::{Job, Reason};
use purr_core::machine::Core;
use purr_core::spec::Resources;
use purr_core::state::State;
use purr_core::time::Span;

/// One limit on a job: what, on the jobs of which group, and how much. No group stands for a
/// limit on each job by itself.
#[derive(Clone, Copy, Debug)]
struct Limit {
    bound: Bound,
    group: Option<Whose>,
    max: u64,
}

/// A job waiting for guests to leave already counts in its chosen partition, for the CPUs
/// of its actual allocation. Until it starts that allocation is only in the scheduler.
fn holding(core: &Core, db: &Accounts, job: &Job) -> Option<(Vec<Whose>, u64)> {
    let (part, alloc) = if job.holds_resources() {
        (*job.parts.first()?, job.alloc.as_deref()?)
    } else {
        let start = core.scheduler().arrival(job.id)?;
        (start.part, &start.alloc)
    };
    let groups = groups_in(
        core,
        db,
        job,
        association(core, db, job, Some(part)),
        Some(part),
    );
    let cpus = alloc.nodes.iter().map(|n| u64::from(n.cpus)).sum();
    Some((groups, cpus))
}

/// Conservative bounds for the simulator's two-thread cores and explicit task counts.
fn at_most(res: &Resources) -> Option<Takes> {
    if res.exclusive {
        return None;
    }
    // Each counted node needs a task. A preference replaces the ordinary
    // constraint, so sum within a shape and take the larger feasible count.
    let counted = res
        .constraint
        .iter()
        .chain(res.prefer())
        .map(|c| {
            c.parts()
                .counts
                .iter()
                .map(|&(_, n)| u64::from(n))
                .sum::<u64>()
        })
        .filter(|&n| res.max_nodes.is_none_or(|cap| n <= u64::from(cap)))
        .max()
        .unwrap_or_default();
    let requested = u64::from(res.ntasks.unwrap_or(res.min_nodes).max(res.min_nodes));
    let tasks = requested.max(counted).max(res.nodelist.len() as u64);
    let per_task = 2 * u64::from(res.cpus_per_task.unwrap_or(1));
    // Extra tasks needed to cover additional nodes cannot all land on one node.
    Some(Takes {
        all: tasks * per_task,
        most: requested * per_task,
    })
}

/// What a job takes of processors, together and on the node where it takes most.
#[derive(Clone, Copy, Debug)]
struct Takes {
    all: u64,
    most: u64,
}

/// The association a job is charged to.
fn assoc_of(job: &Job) -> u32 {
    let held = job.alloc.as_ref().map_or(0, |a| a.assoc);
    if held == 0 { job.spec.assoc } else { held }
}

/// Before an allocation is recorded, resolve its user association for the
/// partition of this grant, which need not be the first one requested.
fn association(core: &Core, db: &Accounts, job: &Job, part: Option<PartIdx>) -> u32 {
    if job.holds_resources() {
        return assoc_of(job);
    }
    let assoc = job.spec.assoc;
    let selected = part.and_then(|p| core.part_config(p));
    let specific = selected.and_then(|p| {
        let a = db.assoc(assoc)?;
        db.assoc_for(&a.account, a.user.as_deref()?, &p.name)
    });
    specific.unwrap_or(assoc)
}

/// The QOS a job is under in a partition, in order of precedence.
fn qos_of(core: &Core, db: &Accounts, job: &Job, part: Option<PartIdx>) -> Vec<u32> {
    let id = |name: Option<&str>| name.and_then(|n| db.qos_id(n));
    let part = part.and_then(|p| core.part_config(p));
    let of_part = id(part.and_then(|p| p.qos.as_deref()));
    let own = id(job.spec.qos.as_deref());
    let over = own.and_then(|q| db.qos(q));
    let over = over.is_some_and(|q| q.flags.has(QosFlags::OVER_PART_QOS));
    let order = if over { [own, of_part] } else { [of_part, own] };
    let mut list: Vec<u32> = order.into_iter().flatten().collect();
    list.dedup();
    list
}

/// Every group that a job charged to `assoc` counts in.
fn groups(core: &Core, db: &Accounts, job: &Job, assoc: u32) -> Vec<Whose> {
    groups_in(core, db, job, assoc, job.parts.first().copied())
}

/// The same in a partition.
fn groups_in(
    core: &Core,
    db: &Accounts,
    job: &Job,
    assoc: u32,
    part: Option<PartIdx>,
) -> Vec<Whose> {
    let account = db.assoc(assoc).map_or(0, |a| a.parent);
    let mut out: Vec<Whose> = db.path(assoc).map(|(id, _)| Whose::Assoc(id)).collect();
    for q in qos_of(core, db, job, part) {
        let uid = job.spec.cred.uid;
        out.extend([
            Whose::Qos(q),
            Whose::QosUser(q, uid),
            Whose::QosAccount(q, account),
        ]);
    }
    out
}

/// The limits on a job in a partition by Slurm's precedence: of each kind what the first QOS
/// says that has one, and else what the associations say.
fn limits_on(core: &Core, db: &Accounts, job: &Job, part: Option<PartIdx>) -> Vec<Limit> {
    let assoc = association(core, db, job, part);
    let account = db.assoc(assoc).map_or(0, |a| a.parent);
    let uid = job.spec.cred.uid;
    let order = qos_of(core, db, job, part);
    let of_qos = |find: &dyn Fn(&Limits) -> Option<u64>| {
        let mut each = order.iter().filter_map(|&q| Some((q, db.qos(q)?)));
        each.find_map(|(id, q)| Some((id, find(&q.limits)?)))
    };
    let near = db.inherited(assoc);
    let mut out = Vec::new();
    let mut add = |bound, group, max| out.push(Limit { bound, group, max });
    // Of a whole group: the QOS, or else every association that has one.
    for (kind, bound) in [
        (Count::GrpJobs, Bound::GrpJobs),
        (Count::GrpSubmit, Bound::GrpSubmit),
    ] {
        match of_qos(&|l| l.count(kind)) {
            Some((q, max)) => add(bound, Some(Whose::Qos(q)), max),
            None => {
                for (id, a) in db.path(assoc) {
                    if let Some(max) = a.limits.count(kind) {
                        add(bound, Some(Whose::Assoc(id)), max);
                    }
                }
            }
        }
    }
    match of_qos(&|l| l.amount(Amount::GrpTres, "cpu")) {
        Some((q, max)) => add(Bound::GrpTres, Some(Whose::Qos(q)), max),
        None => {
            for (id, a) in db.path(assoc) {
                if let Some(max) = a.limits.amount(Amount::GrpTres, "cpu") {
                    add(Bound::GrpTres, Some(Whose::Assoc(id)), max);
                }
            }
        }
    }
    // Of each user: the QOS, or else the association.
    for (of_qos_kind, kind, qos_bound, bound) in [
        (
            Count::MaxJobsPu,
            Count::MaxJobs,
            Bound::MaxJobsPu,
            Bound::MaxJobs,
        ),
        (
            Count::MaxSubmitPu,
            Count::MaxSubmit,
            Bound::MaxSubmitPu,
            Bound::MaxSubmit,
        ),
    ] {
        match of_qos(&|l| l.count(of_qos_kind)) {
            Some((q, max)) => add(qos_bound, Some(Whose::QosUser(q, uid)), max),
            None => {
                if let Some(max) = near.count(kind) {
                    add(bound, Some(Whose::Assoc(assoc)), max);
                }
            }
        }
    }
    for (kind, bound) in [
        (Count::MaxJobsPa, Bound::MaxJobsPa),
        (Count::MaxSubmitPa, Bound::MaxSubmitPa),
    ] {
        if let Some((q, max)) = of_qos(&|l| l.count(kind)) {
            add(bound, Some(Whose::QosAccount(q, account)), max);
        }
    }
    if let Some((q, max)) = of_qos(&|l| l.amount(Amount::MaxTresPu, "cpu")) {
        add(Bound::MaxTresPu, Some(Whose::QosUser(q, uid)), max);
    }
    if let Some((q, max)) = of_qos(&|l| l.amount(Amount::MaxTresPa, "cpu")) {
        add(Bound::MaxTresPa, Some(Whose::QosAccount(q, account)), max);
    }
    // Of each job.
    for (kind, bound) in [
        (Amount::MaxTresPj, Bound::MaxTresPj),
        (Amount::MaxTresPn, Bound::MaxTresPn),
    ] {
        let max = of_qos(&|l| l.amount(kind, "cpu")).map(|(_, max)| max);
        if let Some(max) = max.or_else(|| near.amount(kind, "cpu")) {
            add(bound, None, max);
        }
    }
    let wall = of_qos(&|l| l.count(Count::MaxWall)).map(|(_, max)| max);
    if let Some(max) = wall.or_else(|| near.count(Count::MaxWall)) {
        add(Bound::MaxWall, None, max);
    }
    out
}

/// True if a limit on submitted jobs.
const fn of_submission(bound: Bound) -> bool {
    matches!(
        bound,
        Bound::GrpSubmit | Bound::MaxSubmit | Bound::MaxSubmitPu | Bound::MaxSubmitPa
    )
}

/// True if a job that takes so much breaks a limit on starting beside the running jobs of its
/// group.
fn breaks(
    core: &Core,
    db: &Accounts,
    state: &State,
    job: &Job,
    limit: Limit,
    takes: Takes,
) -> bool {
    let usage = |group| {
        let others = state.jobs.iter().filter(|j| j.id != job.id);
        let running = others.filter_map(|j| {
            let (groups, cpus) = holding(core, db, j)?;
            groups.contains(&group).then_some(cpus)
        });
        running.fold((0, 0), |(jobs, cpus), n| (jobs + 1, cpus + n))
    };
    over(limit, takes, job.limit, usage)
}

fn over(limit: Limit, takes: Takes, wall: Span, usage: impl FnOnce(Whose) -> (u64, u64)) -> bool {
    let (jobs, cpus) = limit.group.map(usage).unwrap_or_default();
    match limit.bound {
        Bound::GrpJobs | Bound::MaxJobs | Bound::MaxJobsPu | Bound::MaxJobsPa => jobs >= limit.max,
        Bound::GrpTres | Bound::MaxTresPu | Bound::MaxTresPa => {
            takes.all > 0 && cpus + takes.all > limit.max
        }
        Bound::MaxTresPj => takes.all > limit.max,
        Bound::MaxTresPn => takes.most > limit.max,
        Bound::MaxWall => wall > Span::from_mins(limit.max as i64),
        Bound::GrpSubmit
        | Bound::GrpWall
        | Bound::GrpTresMins
        | Bound::GrpTresRunMins
        | Bound::MaxSubmit
        | Bound::MaxTresMinsPj
        | Bound::MaxSubmitPu
        | Bound::MaxSubmitPa
        | Bound::MaxTresRunMinsPu
        | Bound::MaxTresRunMinsPa
        | Bound::MinTresPj => false,
    }
}

/// Submission limits apply when queued. The grant observer separately checks
/// the running limits in placement order, before the launch events.
pub(in crate::world) fn decision(core: &Core, state: &State, event: &Event) -> Result<(), String> {
    if !core.accounting_active() || !core.config().params.accounting.enforce.limits {
        return Ok(());
    }
    let db = &state.accounts;
    match event {
        Event::Submitted { first, .. } => {
            let Some(job) = state.jobs.get(*first) else {
                return Ok(());
            };
            // With a QOS on a partition, which partition took the job says which limit holds.
            let mut parts = job.parts.iter().filter_map(|p| core.part_config(*p));
            if parts.any(|p| p.qos.is_some()) {
                return Ok(());
            }
            let limits = limits_on(core, db, job, None);
            let mut each = limits.iter().filter(|l| of_submission(l.bound));
            // The new jobs are all there: with them a group may not have more than its limit.
            let over = each.find(|l| {
                let queued = state.jobs.iter().filter(|j| j.end.is_none());
                let inside = queued.filter(|j| {
                    let groups = groups(core, db, j, j.spec.assoc);
                    l.group.is_some_and(|g| groups.contains(&g))
                });
                inside.count() as u64 > l.max
            });
            match over {
                Some(l) => Err(format!("job {first} was queued over {l:?}")),
                None => Ok(()),
            }
        }
        Event::Named(_, _)
        | Event::Started { .. }
        | Event::Ending { .. }
        | Event::NodeDone { .. }
        | Event::Finished { .. }
        | Event::Requeued { .. }
        | Event::Held { .. }
        | Event::Changed { .. }
        | Event::Suspended { .. }
        | Event::Resumed { .. }
        | Event::Purged(_)
        | Event::NodeSet { .. }
        | Event::NodeSeen { .. }
        | Event::PartitionSet { .. }
        | Event::Reprioritized(_)
        | Event::Layouts(_)
        | Event::ScopeOpened { .. }
        | Event::ScopeEnded { .. }
        | Event::ScopeResumed { .. }
        | Event::ScopeSpent { .. }
        | Event::ScopesForgotten { .. }
        | Event::Reserved(_)
        | Event::Unreserved(_)
        | Event::Accounts(_)
        | Event::Relicensed { .. }
        | Event::Undone { .. }
        | Event::Work { .. }
        | Event::Service(_)
        | Event::Sweep { .. }
        | Event::GpuProfile { .. }
        | Event::PowerProfile { .. }
        | Event::Routed { .. }
        | Event::Artifact(_)
        | Event::Phase { .. }
        | Event::Accrual(_)
        | Event::Eligible { .. }
        | Event::Mail(_)
        | Event::Reboot(_, _)
        | Event::MemoryReleased(_, _)
        | Event::Crontab(_)
        | Event::Trigger(_)
        | Event::SuspendUpdated { .. }
        | Event::EpochFence { .. }
        | Event::DynamicNode(_)
        | Event::Ecosystem(_)
        | Event::JobResized { .. }
        | Event::PartitionConfigUpdated { .. } => Ok(()),
    }
}

/// The controller's counts are those of the jobs, and whoever waits for a limit would break it.
pub(in crate::world) fn settled(core: &Core) -> Result<(), String> {
    if !core.accounting_active() {
        return Ok(());
    }
    counted(core)?;
    waiting(core)?;
    usage_adds_up(core)
}

fn counted(core: &Core) -> Result<(), String> {
    let state = core.state();
    let db = &state.accounts;
    let mut held: BTreeMap<Whose, (u64, u64)> = BTreeMap::new();
    for (groups, cpus) in state.jobs.iter().filter_map(|j| holding(core, db, j)) {
        for group in groups {
            let slot = held.entry(group).or_default();
            *slot = (slot.0 + 1, slot.1 + cpus);
        }
    }
    let ledger: BTreeMap<Whose, (u64, u64)> = (core.scheduler().ledger().holdings())
        .into_iter()
        .filter(|(_, jobs, _)| *jobs > 0)
        .map(|(whose, jobs, tres)| {
            let cpu = tres.iter().find(|(n, _)| *n == "cpu");
            (whose, (jobs, cpu.map_or(0, |(_, v)| *v)))
        })
        .collect();
    if held != ledger {
        return Err(format!("the jobs hold {held:?}, the scheduler {ledger:?}"));
    }
    let mut queued: BTreeMap<Whose, u64> = BTreeMap::new();
    for job in state.jobs.iter().filter(|j| j.end.is_none()) {
        for group in groups(core, db, job, job.spec.assoc) {
            *queued.entry(group).or_default() += 1;
        }
    }
    let view = core.accounts_view();
    let kept: BTreeMap<Whose, u64> = (view.submitted.into_iter())
        .filter(|(_, n)| *n > 0)
        .collect();
    if queued != kept {
        return Err(format!("{queued:?} jobs are queued, {kept:?} counted"));
    }
    Ok(())
}

fn waiting(core: &Core) -> Result<(), String> {
    let state = core.state();
    let db = &state.accounts;
    for job in state.jobs.iter().filter(|j| j.end.is_none()) {
        let Reason::Limit(said) = job.reason else {
            continue;
        };
        let checked = matches!(
            said.bound,
            Bound::GrpJobs
                | Bound::MaxJobs
                | Bound::MaxJobsPu
                | Bound::MaxJobsPa
                | Bound::GrpTres
                | Bound::MaxTresPu
                | Bound::MaxTresPa
                | Bound::MaxTresPj
                | Bound::MaxTresPn
                | Bound::MaxWall
        );
        if !checked
            || said.tres != TresClass::Cpu
            || job.holds_resources()
            || core.scheduler().is_arriving(job.id)
        {
            continue;
        }
        let Some(takes) = at_most(&job.spec.res) else {
            continue;
        };
        let held = job.parts.iter().any(|&p| {
            let limits = limits_on(core, db, job, Some(p));
            let mut each = limits.into_iter().filter(|l| l.bound == said.bound);
            each.any(|l| breaks(core, db, state, job, l, takes))
        });
        if !held {
            let limits = limits_on(core, db, job, job.parts.first().copied());
            return Err(format!(
                "job {} waits for {:?}, which it does not break: CPU bounds {takes:?}, request {:?}, limits {limits:?}",
                job.id, said.bound, job.spec.res
            ));
        }
    }
    Ok(())
}

/// Without decay an account has used at least what is below it has, exactly and at all times.
fn usage_adds_up(core: &Core) -> Result<(), String> {
    if core.config().params.accounting.half_life.0 != 0 {
        return Ok(());
    }
    let view = core.accounts_view();
    let billing = |id| view.usage.assocs.get(&id).map_or(0, |u| u.billing);
    for (id, _) in view.accounts.assocs() {
        let below: u128 = view.accounts.below(id).map(billing).sum();
        if below > billing(id) {
            return Err(format!(
                "association {id} has used {}, and those below it {below}",
                billing(id)
            ));
        }
    }
    Ok(())
}
