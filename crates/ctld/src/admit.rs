//! What may be asked of the controller. The state machine and the nodes take what is passed
//! on to them on trust, so what would cost time or memory without end, or could not be carried
//! out on a node, is turned away here.

use std::collections::HashSet;
use std::hash::Hash;

use purr_core::msg::{JobChange, JobSel, Request};
use purr_core::outcome::{self, Condition};
use purr_core::spec::{Constraint, DepTerm, Dependency, JobKind, JobSpec};
use purr_core::state::State;
use purr_core::view::Query;

mod accounts;

/// Names of jobs, accounts, partitions, nodes, hosts, resources and features.
const NAME: usize = 1024;
/// No longer path can be opened.
const PATH: usize = 4096;
/// Comments and reasons. They reach the environment of hooks.
const COMMENT: usize = 64 << 10;
/// The longest argument or variable that Linux passes to a program.
const ARGUMENT: usize = (128 << 10) - 1;
/// Partitions, generic resources and resource limits of one job.
const FEW: usize = 64;
/// Parts of a `--constraint`.
const CONSTRAINT: usize = 256;
/// Nodes in `--nodelist` or `--exclude`.
const NODES: usize = 1 << 16;
/// How many conditions all tasks of an array may wait for between them. Each is
/// looked at again whenever one of the jobs it names moves.
const WAITS: usize = 100_000;
/// Jobs one request may name: `scancel` names every task it means by itself.
const NAMED: usize = 1 << 17;
/// Entries of a list in a question.
const LIST: usize = 10_000;
/// Ranges of task indices in one selector.
const RANGES: usize = 1024;
/// What it may cost to find the jobs a request names: for each selector, the tasks it has to
/// look through times the ranges each is compared with. It is charged to the turns of its
/// user.
const LOOKUPS: usize = 1 << 27;
/// Changes to a job in one request.
const CHANGES: usize = 32;
/// Jobs, ranges and users a follower may ask for. All of it is compared with every event.
const FOLLOWED: usize = 1024;
/// No path of a scope that the state machine accepts is longer.
const SCOPE_PATH: usize = 1024;
/// `--key`: kept for as long as the job, and up to 65,536 of them beyond.
const KEY: usize = 256;
/// `--label`s of one job, and the length of their names and values.
const LABELS: usize = 32;
const LABEL_NAME: usize = 64;
const LABEL_VALUE: usize = 1024;
/// The most of the end of an output that is kept with a job's record.
const TAIL: u32 = 64 << 10;
/// Names of reservations; the state machine takes no longer ones.
const RESERVATION: usize = 64;
/// Users or groups that a reservation is for.
const MEMBERS: usize = 4096;
/// Operations of a file that `sacctmgr load` sends.
const LOADED: usize = 1 << 17;

type Check = Result<(), String>;

fn at_most(length: usize, most: usize, what: &str) -> Check {
    if length > most {
        return Err(format!("too many {what}: the limit is {most}"));
    }
    Ok(())
}

/// A string that can be handed to a program: not too long, and without the byte that would
/// end it early.
fn text(text: &str, most: usize, what: &str) -> Check {
    if text.len() > most {
        return Err(format!("the {what} is longer than {most} bytes"));
    }
    if text.bytes().any(|b| b == 0) {
        return Err(format!("the {what} contains a NUL byte"));
    }
    Ok(())
}

fn once<K: Hash + Eq, T>(list: &mut Vec<T>, key: impl Fn(&T) -> K) {
    let mut seen = HashSet::new();
    list.retain(|item| seen.insert(key(item)));
}

/// Names of partitions, each once: a job waits once in each.
fn partitions(names: &mut Vec<String>) -> Check {
    once(names, String::clone);
    at_most(names.len(), FEW, "partitions")?;
    names
        .iter()
        .try_for_each(|n| text(n, NAME, "partition name"))
}

fn hosts(names: &mut Vec<String>) -> Check {
    once(names, String::clone);
    at_most(names.len(), NODES, "nodes")?;
    names.iter().try_for_each(|n| text(n, NAME, "node name"))
}

fn constraint(part: &Constraint, left: &mut usize) -> Check {
    let Some(rest) = left.checked_sub(1) else {
        return Err(format!("the constraint has more than {CONSTRAINT} parts"));
    };
    *left = rest;
    match part {
        Constraint::Has(name) => text(name, NAME, "feature name"),
        Constraint::All(parts) | Constraint::Any(parts) => {
            parts.iter().try_for_each(|p| constraint(p, left))
        }
        Constraint::Not(part) | Constraint::Count(part, _) => constraint(part, left),
        Constraint::OneOf(parts) => parts.iter().try_for_each(|p| constraint(p, left)),
    }
}

/// `tasks`: how many jobs will wait for these conditions.
fn dependency(dependency: &mut Dependency, tasks: usize) -> Check {
    at_most(
        dependency.terms.len(),
        Dependency::MAX_TERMS,
        "dependencies",
    )?;
    once(&mut dependency.terms, |term| {
        let (kind, job, task, delay) = match term {
            DepTerm::After(t, delay) => (0_u8, t.job.0, t.task, delay.0),
            DepTerm::AfterAny(t) => (1, t.job.0, t.task, 0),
            DepTerm::AfterOk(t) => (2, t.job.0, t.task, 0),
            DepTerm::AfterNotOk(t) => (3, t.job.0, t.task, 0),
            DepTerm::AfterCorr(t) => (4, t.job.0, t.task, 0),
            DepTerm::Singleton => (5, 0, None, 0),
            DepTerm::AfterIf(t, _) => (6, t.job.0, t.task, 0),
        };
        let conditions = match term {
            DepTerm::AfterIf(_, conditions) => outcome::written(conditions),
            DepTerm::After(_, _)
            | DepTerm::AfterAny(_)
            | DepTerm::AfterOk(_)
            | DepTerm::AfterNotOk(_)
            | DepTerm::AfterCorr(_)
            | DepTerm::Singleton => String::new(),
        };
        (kind, job, task, delay, conditions)
    });
    for term in &dependency.terms {
        if let DepTerm::AfterIf(_, conditions) = term {
            at_most(conditions.len(), outcome::MOST, "conditions on one job")?;
            let fine =
                |c: &Condition| outcome::valid_key(&c.key) && c.value.len() <= outcome::VALUE;
            if !conditions.iter().all(fine) {
                return Err("a condition is not NAME.OP.VALUE".to_owned());
            }
        }
    }
    let waits = dependency.terms.len().saturating_mul(tasks.max(1));
    at_most(waits, WAITS, "dependencies for an array of this size")
}

fn outcomes(entries: &[(String, String)]) -> Check {
    at_most(entries.len(), outcome::MOST, "outcomes")?;
    let fine = |(key, value): &(String, String)| {
        outcome::valid_key(key)
            && value.len() <= outcome::VALUE
            && !value.contains(char::is_control)
    };
    if entries.iter().all(fine) {
        Ok(())
    } else {
        Err("an outcome is not a name and a value".to_owned())
    }
}

fn reservation_name(name: Option<&str>) -> Check {
    let Some(name) = name else {
        return Ok(());
    };
    let Some(items) = purr_core::reserve::parse_list(name) else {
        return Err("invalid reservation list".to_owned());
    };
    at_most(items.len(), FEW, "reservations")?;
    items
        .into_iter()
        .try_for_each(|item| text(item, RESERVATION, "reservation name"))
}

/// The path of a scope, whose form the state machine checks: bounded first, as it may quote
/// it in full when it refuses it.
pub(crate) fn scope_path(path: &str) -> Check {
    text(path, SCOPE_PATH, "path of the scope")
}

fn optional_scope(path: Option<&str>) -> Check {
    path.map_or(Ok(()), scope_path)
}

/// What a submission says beyond Slurm's: its key, its labels and what is kept of its output.
fn agent_options(spec: &JobSpec) -> Check {
    optional_scope(spec.scope.as_deref())?;
    if let Some(key) = &spec.key
        && (key.is_empty() || key.len() > KEY || key.chars().any(char::is_control))
    {
        return Err(format!(
            "a key has 1 to {KEY} bytes, without control characters"
        ));
    }
    at_most(spec.labels.len(), LABELS, "labels")?;
    for (name, value) in &spec.labels {
        let odd = name.chars().any(|c| c.is_control() || c == '=');
        if name.is_empty() || name.len() > LABEL_NAME || odd {
            return Err(format!(
                "the name of a label has 1 to {LABEL_NAME} bytes, without '=' or control \
                 characters"
            ));
        }
        text(value, LABEL_VALUE, "value of a label")?;
    }
    if spec.tail > TAIL {
        return Err(format!(
            "no more than {TAIL} bytes of the output can be kept with a job"
        ));
    }
    if spec.tied && spec.kind != JobKind::Batch {
        return Err("only a batch job can end with those who wait for it".to_owned());
    }
    Ok(())
}

/// Checks a submission, and drops what it says twice. `tasks` is the number of its array
/// tasks.
pub(crate) fn job(spec: &mut JobSpec, env: &[u8], tasks: usize) -> Check {
    text(&spec.name, NAME, "job name")?;
    if let Some(account) = &spec.account {
        text(account, NAME, "account name")?;
    }
    if let Some(comment) = &spec.comment {
        text(comment, COMMENT, "comment")?;
    }
    text(&spec.submit_host, NAME, "host name")?;
    text(&spec.submit_line, usize::MAX, "command line")?;
    text(&spec.cwd, PATH, "working directory")?;
    text(&spec.script_path, PATH, "path of the script")?;
    let stdio = [&spec.stdio.stdin, &spec.stdio.stdout, &spec.stdio.stderr];
    for path in stdio.into_iter().flatten() {
        text(path, PATH, "path of a standard stream")?;
    }
    for arg in &spec.argv {
        text(arg, ARGUMENT, "argument")?;
    }
    if env.split(|b| *b == 0).any(|var| var.len() > ARGUMENT) {
        return Err(format!(
            "a variable of the environment is longer than {ARGUMENT} bytes"
        ));
    }
    if spec.kind == JobKind::Run && spec.argv.first().is_none_or(String::is_empty) {
        return Err("there is no command to run".to_owned());
    }
    partitions(&mut spec.partitions)?;
    let res = &mut spec.res;
    at_most(res.gres.len(), FEW, "generic resources")?;
    for gres in &res.gres {
        text(&gres.kind, NAME, "name of a resource")?;
        if let Some(model) = &gres.model {
            text(model, NAME, "model of a resource")?;
        }
    }
    reservation_name(res.reservation.as_deref())?;
    if let Some(part) = &res.constraint {
        constraint(part, &mut CONSTRAINT.clone())?;
    }
    hosts(&mut res.nodelist)?;
    hosts(&mut res.exclude)?;
    at_most(spec.rlimits.len(), FEW, "resource limits")?;
    agent_options(spec)?;
    match &mut spec.dependency {
        Some(d) => dependency(d, tasks),
        None => Ok(()),
    }
}

/// The number of jobs a selector has to look through.
fn looked_through(sel: &JobSel, st: &State) -> usize {
    st.array_ids(sel.job).map_or(1, |ids| ids.len())
}

/// Returns what finding the jobs will cost.
fn selectors(sels: &[JobSel], most: usize, st: &State) -> Result<usize, String> {
    at_most(sels.len(), most, "jobs named at once")?;
    let mut lookups = 0_usize;
    for sel in sels {
        let ranges = sel.tasks.as_ref().map_or(0, Vec::len);
        at_most(ranges, RANGES, "ranges of tasks")?;
        let cost = looked_through(sel, st).saturating_mul(ranges.max(1));
        lookups = lookups.saturating_add(cost);
    }
    at_most(lookups, LOOKUPS, "array tasks to look through")?;
    Ok(lookups)
}

/// Checks a change to jobs, and drops what it says twice. Returns what finding the jobs it
/// names will cost.
pub(crate) fn request(request: &mut Request, st: &State) -> Result<usize, String> {
    match request {
        Request::Top(jobs) => {
            let work = selectors(jobs, NAMED, st)?.saturating_add(st.jobs.len());
            at_most(work, LOOKUPS, "jobs to look through")?;
            Ok(work)
        }
        Request::Cancel { jobs, .. }
        | Request::Hold { jobs, .. }
        | Request::Release(jobs)
        | Request::Undo(jobs)
        | Request::Requeue { jobs, .. }
        | Request::Suspend { jobs, .. } => selectors(jobs, NAMED, st),
        Request::Update { jobs, changes } => {
            let cost = selectors(std::slice::from_ref(jobs), 1, st)?;
            at_most(changes.len(), CHANGES, "changes in one request")?;
            let tasks = looked_through(jobs, st);
            changes.iter_mut().try_for_each(|change| match change {
                JobChange::Name(name) => text(name, NAME, "job name"),
                JobChange::Comment(Some(comment)) => text(comment, COMMENT, "comment"),
                JobChange::Partitions(names) => partitions(names),
                JobChange::Reservation(name) => reservation_name(name.as_deref()),
                JobChange::Dependency(Some(d)) => dependency(d, tasks),
                JobChange::Outcome(entries) => outcomes(entries),
                JobChange::Limit(_)
                | JobChange::Priority(_)
                | JobChange::Nice(_)
                | JobChange::Comment(None)
                | JobChange::Begin(_)
                | JobChange::Dependency(None)
                | JobChange::Requeue(_)
                | JobChange::Throttle(_)
                | JobChange::Account { .. }
                | JobChange::Qos(_)
                | JobChange::Licenses(_)
                | JobChange::Switches(_)
                | JobChange::Deadline(_)
                | JobChange::Specialization(_)
                | JobChange::NumNodes { .. } => Ok(()),
            })?;
            Ok(cost)
        }
        Request::Reboot(nodes, order) => {
            hosts(nodes)?;
            if let Some(r) = order {
                text(&r.reason, COMMENT, "reason")?;
            }
            Ok(0)
        }
        Request::UpdateNode { nodes, reason, .. } => {
            hosts(nodes)?;
            if let Some(why) = reason {
                text(why, COMMENT, "reason")?;
            }
            Ok(0)
        }
        Request::UpdatePartition { name, .. } => text(name, NAME, "partition name").map(|()| 0),
        Request::UpdatePartitionConfig { name, config } => {
            text(name, NAME, "partition name")?;
            if let Some(nodes) = &config.nodes {
                let mut check_nodes = nodes.clone();
                hosts(&mut check_nodes)?;
            }
            for list in [
                &config.allow_accounts,
                &config.deny_accounts,
                &config.allow_qos,
                &config.deny_qos,
            ]
            .into_iter()
            .flatten()
            {
                at_most(list.len(), MEMBERS, "partition access entries")?;
                list.iter().try_for_each(|n| text(n, NAME, "access name"))?;
            }
            if let Some(Some(qos)) = &config.qos {
                text(qos, NAME, "QOS name")?;
            }
            Ok(0)
        }
        Request::Reserve(spec) => {
            reservation_name(spec.name.as_deref())?;
            if let Some(partition) = &spec.partition {
                text(partition, NAME, "partition name")?;
            }
            if let Some(nodes) = &mut spec.nodes {
                hosts(nodes)?;
            }
            for ids in [&spec.uids, &spec.gids].into_iter().flatten() {
                at_most(ids.len(), MEMBERS, "users or groups")?;
            }
            Ok(0)
        }
        Request::Unreserve(name) => reservation_name(Some(name)).map(|()| 0),
        Request::OpenScope { path, limits } => {
            scope_path(path)?;
            limits.race.check()?;
            partitions(&mut limits.partitions).map(|()| 0)
        }
        Request::EndScope(path) | Request::ResumeScope(path) => scope_path(path).map(|()| 0),
        Request::Account { op, .. } => accounts::operation(op).map(|()| 0),
        Request::Service(_, command) => {
            if let purr_core::service::Command::Save(_, _, saved) = command {
                text(&saved.id, purr_core::work::MAX_ID, "checkpoint identifier")?;
            }
            Ok(purr_core::service::MAX as usize)
        }
        Request::Sweep { op, .. } => {
            if let purr_core::sweep::Operation::Open(plan) = op {
                at_most(
                    plan.array.ranges.len(),
                    purr_core::sweep::MAX_RANGES,
                    "sweep ranges",
                )?;
            }
            Ok(0)
        }
        Request::Work { update, .. } => {
            if let purr_core::work::Update::Checkpoint(id) = update {
                text(id, purr_core::work::MAX_ID, "checkpoint identifier")?;
            }
            Ok(1)
        }
        Request::Federation(_) => Ok(1),
        Request::Group(_)
        | Request::Submit(_)
        | Request::TestSubmit(_)
        | Request::Watch(_)
        | Request::Reattach(_)
        | Request::Relinquish { .. }
        | Request::SetCrontab(_)
        | Request::RemoveCrontab(_)
        | Request::SetTrigger(_)
        | Request::ClearTrigger(_) => Ok(0),
    }
}

fn filter(sels: &[JobSel], uids: &[u32], lists: [&[String]; 2], st: &State) -> Check {
    selectors(sels, LIST, st)?;
    at_most(uids.len(), LIST, "users")?;
    for list in lists {
        at_most(list.len(), LIST, "names")?;
        list.iter().try_for_each(|n| text(n, NAME, "name"))?;
    }
    Ok(())
}

/// Checks a question.
pub(crate) fn query(query: &Query, st: &State) -> Check {
    match query {
        Query::Jobs(f) => {
            at_most(f.states.len(), FEW, "states")?;
            optional_scope(f.scope.as_deref())?;
            filter(&f.jobs, &f.uids, [&f.partitions, &f.names], st)
        }
        Query::Queue(f) => {
            at_most(f.states.len(), FEW, "states")?;
            optional_scope(f.scope.as_deref())?;
            filter(&f.jobs, &f.uids, [&f.partitions, &f.names], st)
        }
        Query::History(f) => {
            optional_scope(f.scope.as_deref())?;
            filter(&f.jobs, &f.uids, [&f.partitions, &f.names], st)
        }
        Query::News(f) => {
            optional_scope(f.scope.as_deref())?;
            let ranges = |sel: &JobSel| sel.tasks.as_ref().map_or(1, |r| r.len().max(1));
            let followed: usize = f.jobs.iter().map(ranges).sum();
            at_most(followed, FOLLOWED, "jobs to follow")?;
            at_most(f.uids.len(), FOLLOWED, "users to follow")
        }
        Query::Cluster
        | Query::Config
        | Query::ExportConfig
        | Query::Stats
        | Query::Script(_)
        | Query::Bundle(_)
        | Query::Ping
        | Query::Accounts
        | Query::Priorities
        | Query::Accounting
        | Query::Explain(_)
        | Query::Crontab(_)
        | Query::Triggers(_)
        | Query::Ecosystem => Ok(()),
        Query::Scopes(f) => optional_scope(f.within.as_deref()),
        Query::Report(f) => at_most(f.sizes.len(), MEMBERS, "job sizes"),
    }
}
