//! What the query commands say about a job, worked out from the controller's record. squeue,
//! scontrol, sacct and `--json` must agree, so it is worked out here once.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt::Write;
use std::sync::Arc;

use purr_core::cluster::{ClusterConfig, Params};
use purr_core::ids::{JobId, PartIdx};
use purr_core::job::{Exit, Hold, Job, JobState, Reason, Step, StepId, Usage};
use purr_core::msg::JobSel;
use purr_core::outcome;
use purr_core::spec::{DepTerm, JobKind};
use purr_core::time::{Span, Time};
use purr_core::view::JobsView;

use crate::text;

mod resources;

pub use resources::{Asked, Tres, dimension, gres_per, topology, tres_per_task};

/// Per-package GPU counts. Totals are already included in requested TRES.
pub(crate) fn tres_per_socket(job: &Job) -> String {
    job.spec
        .res
        .socket_gpus()
        .map(|g| format!("gres/gpu:{g}"))
        .collect::<Vec<_>>()
        .join(",")
}

/// Slurm's only quality of service on a cluster that does not define any.
pub const QOS: &str = "normal";

/// The quality of service of a job.
#[must_use]
pub fn qos(job: &Job) -> &str {
    job.spec.qos.as_deref().unwrap_or(QOS)
}

/// The association a job is charged to, zero without one.
#[must_use]
pub fn association(job: &Job) -> u32 {
    let held = job.alloc.as_ref().map_or(0, |a| a.assoc);
    if held == 0 { job.spec.assoc } else { held }
}

/// The accepted terms of this attempt. A completed record has the debit
/// and refund even after the operator changes prices or disables credits.
pub(crate) fn credits(j: &mut crate::json::Json, job: &Job) {
    let Some(price) = job.spec.price() else {
        return;
    };
    j.obj("credits", |j| {
        j.raw("spot", job.spec.credit_order().spot);
        j.raw("rate_per_second", price.rate);
        j.raw("reservation", price.reserve);
        if let Some(end) = job.end {
            let debit = price.debit(job.elapsed(end));
            j.raw("spent", debit);
            j.raw("refund", price.reserve - debit);
        }
    });
}

/// Optional capacity requests, counted once across the entire allocation.
/// Preserve the existing text and JSON of jobs without a declaration.
pub(crate) fn declared_capacity(
    job: &Job,
) -> impl Iterator<Item = (&'static str, &'static str, u32)> {
    let demand = job.spec.res.budget();
    [
        ("PowerWatts", "power_watts", demand.watts),
        ("IOMiBps", "io_mibps", demand.io_mibps),
        ("NetworkMbps", "network_mbps", demand.network_mbps),
        ("MetadataOps", "metadata_ops", demand.metadata_ops),
        ("NvmeMiB", "nvme_mib", demand.nvme_mib),
    ]
    .into_iter()
    .filter(|(_, _, value)| *value > 0)
}

/// Names of users and groups, each looked up once.
#[derive(Debug, Default)]
pub struct People {
    users: RefCell<HashMap<u32, Arc<str>>>,
    groups: RefCell<HashMap<u32, Arc<str>>>,
}

impl People {
    /// The login name of a user of one of these jobs. Another cluster says itself who they are.
    #[must_use]
    pub fn user_in(&self, view: &JobsView, uid: u32) -> Arc<str> {
        let named = view.users.iter().find(|(known, _)| *known == uid);
        named.map_or_else(|| self.user(uid), |(_, name)| name.as_str().into())
    }

    /// Calls `f` with the login name for `uid` without cloning `Arc<str>` or allocating a `String`.
    pub fn with_user_in(&self, view: &JobsView, uid: u32, f: impl FnOnce(&str)) {
        if !view.users.is_empty()
            && let Some((_, name)) = view.users.iter().find(|(known, _)| *known == uid)
        {
            f(name);
            return;
        }
        let mut users = self.users.borrow_mut();
        let entry = users.entry(uid).or_insert_with(|| {
            purr_sys::user::by_uid(uid)
                .map_or_else(|| uid.to_string(), |u| u.name)
                .into()
        });
        f(entry);
    }

    /// The login name of a user, or the number if there is none.
    #[must_use]
    pub fn user(&self, uid: u32) -> Arc<str> {
        let find = || purr_sys::user::by_uid(uid).map_or_else(|| uid.to_string(), |u| u.name);
        Arc::clone(
            self.users
                .borrow_mut()
                .entry(uid)
                .or_insert_with(|| find().into()),
        )
    }

    /// The name of a group, or the number if there is none.
    #[must_use]
    pub fn group(&self, gid: u32) -> Arc<str> {
        let find = || purr_sys::user::group_name(gid).unwrap_or_else(|| gid.to_string());
        Arc::clone(
            self.groups
                .borrow_mut()
                .entry(gid)
                .or_insert_with(|| find().into()),
        )
    }

    /// Fixed names, so that tests do not depend on the machine's user database.
    #[cfg(test)]
    pub fn of(names: &[(u32, &str)]) -> Self {
        let table = |_| {
            let pairs = names.iter().map(|(id, n)| (*id, Arc::from(*n)));
            RefCell::new(pairs.collect())
        };
        Self {
            users: table(0),
            groups: table(1),
        }
    }
}

/// The state shown for a job: a flag such as `COMPLETING` takes the place of the state.
pub fn state(job: &Job) -> (&'static str, &'static str) {
    if job.ending.is_some() {
        ("COMPLETING", "CG")
    } else if special_exit(job) {
        ("SPECIAL_EXIT", "SE")
    } else if requeue_held(job) {
        ("REQUEUE_HOLD", "RH")
    } else {
        (job.state.name(), job.state.code())
    }
}

/// Waiting for the owner's release after a configured batch exit.
pub fn special_exit(job: &Job) -> bool {
    job.state == JobState::Pending && job.hold == Some(Hold::SpecialExit)
}

/// Waiting after `requeuehold` or after exhausting automatic retries.
pub fn requeue_held(job: &Job) -> bool {
    job.state == JobState::Pending && job.attempt > 0 && job.hold.is_some() && !special_exit(job)
}

/// The base state followed by its flags, as JSON documents list them.
pub fn state_list(job: &Job) -> Vec<&'static str> {
    let mut list = vec![job.state.name()];
    if job.ending.is_some() {
        list.push("COMPLETING");
    } else if special_exit(job) {
        list.push("SPECIAL_EXIT");
    } else if requeue_held(job) {
        list.push("REQUEUE_HOLD");
    }
    list
}

/// Why the job waits or how it ended, in words where there are any.
pub fn reason(job: &Job) -> &str {
    job.note
        .as_deref()
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| job.reason.name())
}

/// The priority as Slurm reports it: zero for a held job.
pub fn priority(job: &Job) -> u32 {
    if job.hold.is_some() { 0 } else { job.priority }
}

/// `LicensesAlloc`: what a job holds, as `foo:3;bar:1`.
pub fn licenses_held(job: &Job) -> Option<String> {
    let held = job.alloc.as_ref().map(|a| a.licenses.as_slice())?;
    let each = held.iter().map(|(name, n)| format!("{name}:{n}"));
    let all = each.collect::<Vec<_>>().join(";");
    (!all.is_empty()).then_some(all)
}

/// The command line of a job: the script and its arguments, what `srun` was given, or the
/// command of `purr agent run`. A batch job from `--wrap` or from standard input has none.
pub fn command(job: &Job) -> Option<String> {
    let spec = &job.spec;
    let script = (spec.kind == JobKind::Batch).then_some(spec.script_path.as_str());
    let script = script.filter(|path| !path.is_empty());
    let words = script
        .into_iter()
        .chain(spec.argv.iter().map(String::as_str));
    let words: Vec<&str> = words.collect();
    (!words.is_empty()).then(|| words.join(" "))
}

/// The highest exit status of the steps started with srun.
pub fn derived_exit(job: &Job) -> Exit {
    let steps = job.steps.iter().filter(|s| s.id != StepId::Batch);
    steps.fold(Exit::default(), |worst, s| worst.worst(s.exit))
}

/// True if the selection names the job: the array, the task, or the job itself.
pub fn covers(sel: &JobSel, job: &Job) -> bool {
    match job.array {
        Some(a) if a.base == sel.job => sel.includes(Some(a.task)),
        _ => job.id == sel.job && sel.tasks.is_none(),
    }
}

/// A standard stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stream {
    /// `--input`.
    In,
    /// `--output`.
    Out,
    /// `--error`.
    Err,
}

/// The file of a stream as it was asked for, `%j` and all, made absolute. A batch job has
/// defaults; a stream without a file belongs to the client and gives an empty string.
pub fn stream_pattern(job: &Job, stream: Stream) -> String {
    let io = &job.spec.stdio;
    let batch = job.spec.kind == JobKind::Batch;
    let out = || {
        let default = if job.array.is_some() {
            "slurm-%A_%a.out"
        } else {
            "slurm-%j.out"
        };
        io.stdout
            .clone()
            .or_else(|| batch.then(|| default.to_owned()))
    };
    let path = match stream {
        Stream::Out => out(),
        Stream::Err => io.stderr.clone().or_else(out),
        Stream::In => io
            .stdin
            .clone()
            .or_else(|| batch.then(|| "/dev/null".to_owned())),
    };
    match path {
        Some(p) if !p.starts_with('/') && !job.spec.cwd.is_empty() => {
            format!("{}/{p}", job.spec.cwd.trim_end_matches('/'))
        }
        p => p.unwrap_or_default(),
    }
}

/// The steps of a job: those reported, or while it runs, the one it must be running.
pub fn steps(job: &Job, now: Time) -> Vec<Cow<'_, Step>> {
    let running = matches!(job.state, JobState::Running | JobState::Suspended);
    let mut steps: Vec<Cow<'_, Step>> = job.steps.iter().map(Cow::Borrowed).collect();
    let Some(alloc) = job.alloc.as_ref().filter(|_| running && steps.is_empty()) else {
        return steps;
    };
    let (id, name, tasks, cpus, nodes) = match job.spec.kind {
        JobKind::Batch => {
            let cpus = alloc.nodes.first().map_or(0, |n| n.cpus);
            (StepId::Batch, "batch".to_owned(), 1, cpus, 1)
        }
        JobKind::Run => {
            let command = job.spec.argv.first().map_or("", String::as_str);
            let name = command.rsplit('/').next().unwrap_or_default().to_owned();
            let nodes = alloc.nodes.len() as u32;
            (StepId::Num(0), name, alloc.tasks(), alloc.cpus(), nodes)
        }
        JobKind::Alloc => return steps,
    };
    steps.push(Cow::Owned(Step {
        id,
        name,
        start: job.start.unwrap_or(now),
        end: now,
        exit: Exit::default(),
        state: job.state,
        tasks,
        cpus,
        nodes,
        usage: Usage::default(),
    }));
    steps
}

/// A line of a job listing: one job, or the waiting tasks of an array shown together.
#[derive(Clone, Debug)]
pub struct Row<'a> {
    /// The job, or the first of the tasks.
    pub job: &'a Job,
    /// Task indices and reasons of the tasks shown together.
    pub folded: Option<(Vec<u32>, Vec<&'a str>)>,
}

/// Jobs as rows. With `fold`, the tasks of an array that never started and share name and
/// partitions become one row, at the position of the first.
pub fn rows<'a>(jobs: impl IntoIterator<Item = &'a Arc<Job>>, fold: bool) -> Vec<Row<'a>> {
    let mut rows: Vec<Row<'a>> = Vec::new();
    let mut groups: HashMap<(JobId, &str, &[PartIdx]), usize> = HashMap::new();
    for job in jobs {
        let job: &'a Job = job;
        let waits = job.state == JobState::Pending && job.attempt == 0 && job.ending.is_none();
        let Some(array) = job.array.filter(|_| fold && waits) else {
            rows.push(Row { job, folded: None });
            continue;
        };
        let key = (array.base, job.spec.name.as_str(), job.parts.as_slice());
        let at = *groups.entry(key).or_insert_with(|| {
            let folded = Some((Vec::new(), Vec::new()));
            rows.push(Row { job, folded });
            rows.len() - 1
        });
        if let Some((tasks, reasons)) = &mut rows[at].folded {
            tasks.push(array.task);
            let why = reason(job);
            if !reasons.contains(&why) {
                reasons.push(why);
            }
        }
    }
    rows
}

/// A condition of `--dependency` that does not hold.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unmet<'a> {
    /// As it was asked.
    pub term: &'a DepTerm,
    /// The job it is about: `12`, `12_3` or `12_*`; empty for `singleton`.
    pub on: String,
    /// It can no longer hold.
    pub failed: bool,
}

/// The jobs of one cluster with what it takes to describe them.
#[derive(Clone, Copy, Debug)]
pub struct Facts<'a> {
    /// The controller's answer.
    pub view: &'a JobsView,
    /// Needed for the defaults of jobs that hold nothing yet, when something asks for them.
    pub config: Option<&'a ClusterConfig>,
    /// User and group names.
    pub people: &'a People,
}

impl<'a> Facts<'a> {
    /// The login name of a user of one of the jobs, or the number if there is none.
    pub fn user(&self, uid: u32) -> Arc<str> {
        self.people.user_in(self.view, uid)
    }

    /// The partitions a job asked for, or the one it runs in, borrowed when there is at most one.
    #[must_use]
    pub fn partitions_cow(&self, job: &Job) -> Cow<'a, str> {
        let names = &self.view.names.partitions;
        match job.parts.as_slice() {
            [] => Cow::Borrowed(""),
            [one] => Cow::Borrowed(names.get(one.idx()).map_or("", String::as_str)),
            many => {
                let mut out = String::new();
                for p in many {
                    if let Some(name) = names.get(p.idx()) {
                        if !out.is_empty() {
                            out.push(',');
                        }
                        out.push_str(name);
                    }
                }
                Cow::Owned(out)
            }
        }
    }

    /// The partitions a job asked for, or the one it runs in.
    pub fn partitions(&self, job: &Job) -> String {
        self.partitions_cow(job).into_owned()
    }

    /// Names of the nodes a job holds or held, in the order of its tasks.
    pub fn node_names(&self, job: &Job) -> Vec<&'a str> {
        let names = &self.view.names.nodes;
        let nodes = job.alloc.iter().flat_map(|a| a.nodes.iter());
        let each = nodes.filter_map(|n| names.get(n.node.idx()));
        each.map(String::as_str).collect()
    }

    /// The nodes of a job as a compressed list; empty while it waits.
    pub fn node_list(&self, job: &Job) -> String {
        text::node_list(&self.node_names(job))
    }

    /// The node that runs the batch script.
    pub fn batch_host(&self, job: &Job) -> Option<&'a str> {
        self.node_names(job).first().copied()
    }

    /// `--switches`: the most leaf switches, and the longest the job waits for that.
    pub fn switches(&self, job: &Job) -> Option<(u32, Span)> {
        let (most, wait) = job.spec.res.switches()?;
        let limit = |c: &ClusterConfig| c.params.max_switch_wait;
        let longest = self
            .config
            .map_or_else(|| Params::default().max_switch_wait, limit);
        Some((most, wait.map_or(longest, |wait| wait.min(longest))))
    }

    /// The array limit on tasks running at once.
    pub fn throttle(&self, job: &Job) -> Option<u32> {
        let base = job.array?.base;
        let found = self.view.throttles.iter().find(|t| t.0 == base);
        found.map(|t| t.1).filter(|n| *n > 0)
    }

    /// `123`, `123_4`, or `123_[5-9%2]` for tasks shown together; `limit` bounds the set.
    pub fn id_text(&self, row: &Row<'_>, limit: usize) -> String {
        match (&row.folded, row.job.array) {
            (Some((tasks, _)), Some(a)) => {
                let set = text::task_set(tasks, self.throttle(row.job), limit);
                format!("{}_[{set}]", a.base)
            }
            _ => text::job_id(row.job),
        }
    }

    /// When the job started, or when the scheduler expects it to.
    pub fn start(&self, job: &Job) -> Option<Time> {
        if job.start.is_some() || job.state != JobState::Pending {
            return job.start;
        }
        let at = self.view.planned.binary_search_by_key(&job.id, |p| p.0);
        let planned = at.ok().map(|i| self.view.planned[i].1);
        planned.max(job.spec.begin.filter(|t| *t > self.view.now))
    }

    /// The node a waiting job is planned to use. The controller reports planned starts, not
    /// places, so this is only known where the partition has a single node.
    pub fn planned_node(&self, job: &Job) -> Option<&'a str> {
        self.start(job).filter(|_| job.state == JobState::Pending)?;
        let name = self.view.names.partitions.get(job.parts.first()?.idx())?;
        let mut partitions = self.config?.partitions.iter();
        match &partitions.find(|p| p.name == *name)?.nodes[..] {
            [only] => self
                .view
                .names
                .nodes
                .iter()
                .find(|n| *n == only)
                .map(String::as_str),
            _ => None,
        }
    }

    /// When the job ended, or when it will have to at the latest.
    pub fn end(&self, job: &Job) -> Option<Time> {
        if job.end.is_some() || job.limit.is_unlimited() {
            return job.end;
        }
        self.start(job).map(|s| s + job.limit + job.suspended_for)
    }

    /// When the job first could have started; `None` while something other than resources
    /// stands in its way.
    pub fn eligible(&self, job: &Job) -> Option<Time> {
        match job.reason {
            Reason::BeginTime if job.state == JobState::Pending => job.spec.begin,
            Reason::JobHeldUser | Reason::JobHeldAdmin | Reason::Dependency
                if job.state == JobState::Pending =>
            {
                None
            }
            Reason::DependencyNeverSatisfied => None,
            _ => Some(job.eligible),
        }
    }

    /// Jobs named by a dependency: the job, or every task of the array.
    fn members(&self, id: JobId) -> impl Iterator<Item = &'a Job> {
        let jobs = &self.view.jobs;
        let from = jobs.partition_point(|j| j.id < id);
        let theirs = move |j: &&Arc<Job>| j.id == id || j.array.is_some_and(|a| a.base == id);
        jobs[from..].iter().take_while(theirs).map(|j| &**j)
    }

    /// The conditions of `--dependency` that do not hold, as squeue and scontrol print them.
    pub fn dependency(&self, job: &Job) -> String {
        let shown = self.unmet(job).into_iter().map(|unmet| {
            let (kind, after) = match unmet.term {
                DepTerm::After(_, delay) if delay.secs() >= 60 => {
                    ("after", format!("+{}", delay.secs() / 60))
                }
                DepTerm::After(..) => ("after", String::new()),
                DepTerm::AfterAny(_) => ("afterany", String::new()),
                DepTerm::AfterOk(_) => ("afterok", String::new()),
                DepTerm::AfterNotOk(_) => ("afternotok", String::new()),
                DepTerm::AfterCorr(_) => ("aftercorr", String::new()),
                DepTerm::AfterIf(_, conditions) => {
                    ("afterif", format!(":{}", outcome::written(conditions)))
                }
                DepTerm::Singleton => return "singleton(unfulfilled)".to_owned(),
            };
            let how = if unmet.failed {
                "failed"
            } else {
                "unfulfilled"
            };
            format!("{kind}:{}{after}({how})", unmet.on)
        });
        let any = job.spec.dependency.as_ref().is_some_and(|d| !d.all);
        shown.collect::<Vec<_>>().join(if any { "?" } else { "," })
    }

    /// The conditions of `--dependency` that do not hold.
    pub fn unmet<'j>(&self, job: &'j Job) -> Vec<Unmet<'j>> {
        let Some(dependency) = &job.spec.dependency else {
            return Vec::new();
        };
        let waits = matches!(
            job.reason,
            Reason::Dependency
                | Reason::DependencyNeverSatisfied
                | Reason::JobHeldUser
                | Reason::JobHeldAdmin
                | Reason::None
        );
        let queued = job.state == JobState::Pending && waits;
        if !queued && job.reason != Reason::DependencyNeverSatisfied {
            return Vec::new();
        }
        let mut unmet = Vec::new();
        for term in &dependency.terms {
            let target = match term {
                DepTerm::After(t, _)
                | DepTerm::AfterAny(t)
                | DepTerm::AfterOk(t)
                | DepTerm::AfterNotOk(t)
                | DepTerm::AfterCorr(t)
                | DepTerm::AfterIf(t, _) => *t,
                DepTerm::Singleton => {
                    let (on, failed) = (String::new(), false);
                    unmet.push(Unmet { term, on, failed });
                    continue;
                }
            };
            let (mut known, mut array) = (false, false);
            let (mut started, mut over, mut succeeded) = (true, true, true);
            let mut found = true;
            let meant = |j: &Job| target.task.is_none() || j.array.map(|a| a.task) == target.task;
            for other in self.members(target.job).filter(|j| meant(j)) {
                known = true;
                array |= other.array.is_some();
                started &= other.start.is_some() || other.state.is_final();
                over &= other.state.is_final();
                succeeded &= !other.state.is_final() || other.state == JobState::Completed;
                if let DepTerm::AfterIf(_, conditions) = term {
                    let meets = conditions.iter().all(|c| c.holds(&other.spec.labels));
                    found &= !other.state.is_final() || meets;
                }
            }
            let (met, failed) = match term {
                DepTerm::After(..) => (started, false),
                DepTerm::AfterAny(_) => (over, false),
                DepTerm::AfterNotOk(_) => (over && !succeeded, over && succeeded),
                DepTerm::AfterIf(..) => (over && succeeded && found, !succeeded || !found),
                _ => (over && succeeded, !succeeded),
            };
            if known && met {
                continue;
            }
            let on = if array && target.task.is_none() {
                format!("{target}_*")
            } else {
                target.to_string()
            };
            let failed = known && failed;
            unmet.push(Unmet { term, on, failed });
        }
        unmet
    }

    /// A `--output` pattern with the fields of this job filled in.
    pub fn expand(&self, job: &Job, pattern: &str) -> String {
        if pattern.contains('\\') {
            return pattern.replace('\\', "");
        }
        let mut out = String::new();
        let mut rest = pattern;
        while let Some(at) = rest.find('%') {
            out.push_str(&rest[..at]);
            let spec = &rest[at + 1..];
            let digits = spec.bytes().take_while(u8::is_ascii_digit).count();
            let width = spec[..digits].parse::<usize>().unwrap_or(0).min(10);
            let Some(letter) = spec[digits..].chars().next() else {
                out.push_str(&rest[at..]);
                return out;
            };
            let base = job.array.map_or(job.id, |a| a.base);
            let task = job.array.map_or(u32::MAX - 1, |a| a.task);
            let number = match letter {
                'A' => Some(base.0),
                'a' => Some(task),
                'b' => Some(task % 10),
                'j' | 'J' => Some(job.id.0),
                'n' | 't' => Some(0),
                'r' => Some(job.attempt),
                _ => None,
            };
            match (number, letter) {
                (Some(n), _) => {
                    let _ = write!(out, "{n:0width$}");
                }
                (None, '%') => out.push('%'),
                (None, 's') => out.push_str("batch"),
                (None, 'u') => out.push_str(&self.user(job.spec.cred.uid)),
                (None, 'x') => out.push_str(&job.spec.name),
                (None, 'N') => out.push_str(self.batch_host(job).unwrap_or_default()),
                (None, _) => out.push_str(&rest[at..at + 1 + digits + letter.len_utf8()]),
            }
            rest = &spec[digits + letter.len_utf8()..];
        }
        out.push_str(rest);
        out
    }
}

#[cfg(test)]
pub(crate) mod fixture;

#[cfg(test)]
mod tests;
