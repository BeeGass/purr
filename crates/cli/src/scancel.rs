//! scancel: cancels jobs and job steps, or sends them a signal.
//!
//! With several clusters an id is ambiguous, since each cluster numbers its own jobs, and
//! cancelling a stranger's job that happens to have the number is the worst this command could
//! do. So each cluster is asked first, and an id that more than one has is refused.

use std::io::BufRead;

use purr_conf::grammar;
use purr_core::job::{Job, JobState};
use purr_core::msg::{ApiError, ErrorCode, JobSel, Reply, Request, SignalScope};
use purr_core::spec::TaskRange;
use purr_core::view::{JobFilter, JobsView, ME};

use crate::agent;
use crate::args::{self, Args};
use crate::ctl::{self, CtlError, Target};
use crate::facts::covers;
use crate::{Stop, multi, text};

const OPTIONS: &str = "account=A admin-comment= batch:b cron: ctld: full:f hurry:H help: interactive:i clusters=M \
jobname=n name=n partition=p qos=q quiet:Q reservation=R sibling= signal=s state=t user=u \
usage: verbose:v version:V nodelist=w wckey= me: +undo: +glob:";

const HELP: &str = "\
Usage: scancel [options] [job[_task][.step] ...]
       scancel --undo [-M cluster] job[_task] ...
      --undo            take back a cancellation within the site's undo window
  -s, --signal=sig      send a signal instead of cancelling
  -b, --batch           signal only the batch shell
  -f, --full            signal the batch script and its children too
  -u, --user=name       jobs of this user
      --me              jobs of your own
      --glob            allow name, login, partition, account, QOS, reservation and node globs
  -n, --name=name       jobs of this name
  -p, --partition=list  jobs in these partitions
  -t, --state=state     PENDING, RUNNING or SUSPENDED jobs
  -A, --account=name    jobs of this account
  -w, --nodelist=list   jobs on these nodes
  -R, --reservation=r   jobs of this reservation
  -i, --interactive     ask about each job
  -M, --clusters=list   the clusters to act on
  -Q, --quiet           no error messages
  -v, --verbose         say what is done
  -h, --help            this text
  -V, --version         the version
";

/// An id of the command line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Named {
    pub(crate) sel: JobSel,
    /// For `123.0` and `123.batch`.
    pub(crate) step: Option<SignalScope>,
    /// As written.
    pub(crate) text: String,
}

/// Which jobs the options ask for.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Filters {
    pub(crate) glob: bool,
    /// The filters given, as the `-v` message lists them.
    pub(crate) said: Vec<String>,
    pub(crate) uid: Option<u32>,
    pub(crate) name: Vec<String>,
    pub(crate) partitions: Vec<String>,
    pub(crate) states: Vec<JobState>,
    pub(crate) account: Vec<String>,
    pub(crate) qos: Vec<String>,
    pub(crate) reservation: Vec<String>,
    pub(crate) nodes: Vec<String>,
    /// A filter on something purr does not have: nothing matches it.
    pub(crate) nothing: bool,
}

// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal CLI flags (undo, interactive, verbose, quiet, agent)
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Options {
    undo: bool,
    logins: Vec<String>,
    ids: Vec<Named>,
    filters: Filters,
    signal: Option<i32>,
    scope: SignalScope,
    interactive: bool,
    verbose: bool,
    quiet: bool,
    clusters: Option<String>,
    /// Agent mode.
    agent: bool,
    warnings: Vec<String>,
}

impl Options {
    /// Plain `scancel id` says nothing about an id that is unknown or over.
    fn plain(&self) -> bool {
        self.signal.is_none() && self.filters.said.is_empty()
    }
}

fn fail(message: impl std::fmt::Display) -> Stop {
    Stop::error("scancel", message)
}

/// `123`, `123_4`, `123_[1-3]`, each perhaps with `.0` or `.batch`.
pub(crate) fn named(word: &str) -> Result<Named, Stop> {
    let bad = || fail(format_args!("Invalid job id {word}"));
    let (job, step) = match word.split_once('.') {
        None => (word, None),
        Some((job, "batch")) => (job, Some(SignalScope::Batch)),
        Some((job, step)) => {
            let step = step.parse().map_err(|_| bad())?;
            (job, Some(SignalScope::Step(step)))
        }
    };
    let sel = grammar::job_sel(job).map_err(|_| bad())?;
    let text = word.to_owned();
    Ok(Named { sel, step, text })
}

pub(crate) fn state(name: &str) -> Result<JobState, Stop> {
    match name.to_ascii_uppercase().as_str() {
        "PENDING" | "PD" => Ok(JobState::Pending),
        "RUNNING" | "R" => Ok(JobState::Running),
        "SUSPENDED" | "S" => Ok(JobState::Suspended),
        _ => Err(fail(format_args!(
            "Invalid job state specified: {name}\nscancel: error: Valid job states are PENDING, \
             RUNNING, and SUSPENDED"
        ))),
    }
}

fn parse(args: Vec<String>, env: &dyn Fn(&str) -> Option<String>) -> Result<Options, Stop> {
    let args = Args::command("scancel", OPTIONS, HELP, args, &[])?;
    let ids = || -> Result<Vec<Named>, Stop> {
        let mut ids = Vec::new();
        for word in &args.operands {
            for item in grammar::job_items(word).map_err(fail)? {
                if ids.len() >= 131_072 {
                    return Err(fail("too many job selections"));
                }
                ids.push(named(item)?);
            }
        }
        Ok(ids)
    };
    if args.has("undo") {
        // A recovery request acts only on explicit job ids. Never interpret
        // cancellation filters or signals, including defaults from SCANCEL_*.
        let other = |name| !matches!(name, "undo" | "clusters") && args.has(name);
        if args::table(OPTIONS).iter().any(|o| other(o.id)) {
            return Err(fail("--undo accepts only job ids and -M cluster"));
        }
        let ids = ids()?;
        if ids.is_empty() || ids.iter().any(|id| id.step.is_some()) {
            return Err(fail("--undo needs one or more job or array task ids"));
        }
        return Ok(Options {
            undo: true,
            ids,
            clusters: multi::list(args.get("clusters").map(str::to_owned), env),
            ..Options::default()
        });
    }
    // Every filter and switch can also come from the environment; the line wins.
    let set = |name: &str, var: &str| args.has(name) || env(var).is_some();
    let value = |name: &str, var: &str| {
        let given = args.get(name).map(str::to_owned);
        given.or_else(|| env(var).filter(|v| !v.is_empty()))
    };
    let mut options = Options {
        interactive: set("interactive", "SCANCEL_INTERACTIVE"),
        verbose: set("verbose", "SCANCEL_VERBOSE"),
        quiet: args.has("quiet"),
        clusters: multi::list(args.get("clusters").map(str::to_owned), env),
        agent: agent::formatted(env("PURR_AGENT")),
        ..Options::default()
    };
    if options.agent && options.interactive {
        return Err(fail("--interactive asks, which agent mode never does"));
    }
    if let Some(signal) = args.get("signal") {
        let unknown = |_| fail(format_args!("Unknown job signal: {signal}"));
        options.signal = Some(grammar::signal(signal).map_err(unknown)?);
    }
    if set("full", "SCANCEL_FULL") {
        options.scope = SignalScope::Full;
    } else if set("batch", "SCANCEL_BATCH") {
        options.scope = SignalScope::Batch;
    }
    for (name, why) in [
        ("hurry", "there are no burst buffers"),
        ("cron", "there are no cron jobs"),
        ("admin-comment", "jobs have no such comment"),
    ] {
        if args.has(name) {
            options.warnings.push(format!("--{name}: {why}"));
        }
    }
    let filters = &mut options.filters;
    filters.glob = args.has("glob");
    let mut said = |key: &str, value: &str| filters.said.push(format!("{key}={value} "));
    if let Some(user) = value("user", "SCANCEL_USER") {
        if user.contains(['*', '?', '[', ',']) {
            if !filters.glob || !args.has("user") {
                return Err(fail("login patterns require --glob and an explicit --user"));
            }
            options.logins = crate::glob::list(Some(&user)).map_err(fail)?;
        } else {
            let uid = args::whose(&user);
            filters.uid = Some(uid.ok_or_else(|| fail(format_args!("Invalid user id: {user}")))?);
        }
        said("user_name", &user);
    }
    if args.has("me") {
        filters.uid = Some(ME);
        said("user_name", "(me)");
    }
    if let Some(clusters) = &options.clusters {
        crate::glob::consent(clusters, filters.glob && args.has("clusters")).map_err(fail)?;
    }
    let select = |value: String| {
        crate::glob::consent(&value, filters.glob).map_err(fail)?;
        if filters.glob {
            crate::glob::list(Some(&value)).map_err(fail)
        } else if value.is_empty() {
            Err(fail("empty filter"))
        } else {
            Ok(vec![value])
        }
    };
    let name = value("name", "SCANCEL_NAME");
    let name = name.or_else(|| args.get("jobname").map(str::to_owned));
    if let Some(name) = name {
        said("job_name", &name);
        filters.name = select(name)?;
    }
    if let Some(list) = value("partition", "SCANCEL_PARTITION") {
        said("partition", &list);
        crate::glob::consent(&list, filters.glob).map_err(fail)?;
        filters.partitions = if filters.glob {
            crate::glob::list(Some(&list)).map_err(fail)?
        } else {
            if list.contains(['[', ']']) {
                return Err(fail("partition ranges require explicit --glob"));
            }
            crate::glob::list(Some(&list)).map_err(fail)?
        };
    }
    if let Some(name) = value("state", "SCANCEL_STATE") {
        said("state", &name);
        filters.states = vec![state(&name)?];
    }
    if let Some(account) = value("account", "SCANCEL_ACCOUNT") {
        said("account", &account);
        filters.account = select(account)?;
    }
    if let Some(name) = value("reservation", "") {
        said("reservation", &name);
        filters.reservation = select(name)?;
    }
    if let Some(list) = args.get("nodelist") {
        crate::glob::consent(list, filters.glob).map_err(fail)?;
        filters.nodes = crate::glob::nodes(list).map_err(fail)?;
        said("nodelist", list);
    }
    if let Some(qos) = value("qos", "SCANCEL_QOS") {
        said("qos", &qos);
        filters.qos = select(qos)?;
    }
    for (name, var, why) in [
        ("wckey", "SCANCEL_WCKEY", "there are no wckeys"),
        ("sibling", "", "there are no federations"),
    ] {
        if let Some(value) = value(name, var) {
            said(name, &value);
            filters.nothing = true;
            options.warnings.push(format!("--{name}={value}: {why}"));
        }
    }
    options.ids = ids()?;
    if options.ids.is_empty() && options.filters.said.is_empty() {
        return Err(fail("No job identification provided"));
    }
    Ok(options)
}

/// The selection that means this job and no other.
pub(crate) fn only(job: &Job) -> JobSel {
    job.array.map_or(JobSel::job(job.id), |a| JobSel {
        job: a.base,
        tasks: Some(vec![TaskRange {
            first: a.task,
            last: a.task,
            step: 1,
        }]),
    })
}

impl Filters {
    pub(crate) fn matches(&self, job: &Job, view: &JobsView) -> bool {
        let spec = &job.spec;
        let live = matches!(
            job.state,
            JobState::Pending | JobState::Running | JobState::Suspended
        );
        let listed = |names: &[String], all: &[String], at: usize| {
            all.get(at).is_some_and(|n| {
                if self.glob {
                    crate::glob::any(names, n)
                } else {
                    names.contains(n)
                }
            })
        };
        let named = |wanted: &[String], name: Option<&str>, fold: bool| {
            wanted.is_empty()
                || name.is_some_and(|name| {
                    wanted.iter().any(|pattern| {
                        if self.glob {
                            crate::glob::matches(pattern, name, fold)
                        } else if fold {
                            pattern.eq_ignore_ascii_case(name)
                        } else {
                            pattern == name
                        }
                    })
                })
        };
        let partitions = &view.names.partitions;
        let nodes = &view.names.nodes;
        !self.nothing
            && live
            && (self.states.is_empty() || self.states.contains(&job.state))
            && self.uid.is_none_or(|u| view.asked_for(&[u], spec.cred.uid))
            && named(&self.name, Some(&spec.name), false)
            && named(&self.account, spec.account.as_deref(), true)
            && named(&self.qos, Some(crate::facts::qos(job)), true)
            && named(&self.reservation, spec.res.reservation.as_deref(), false)
            && (self.partitions.is_empty()
                || (job.parts.iter()).any(|p| listed(&self.partitions, partitions, p.idx())))
            && (self.nodes.is_empty()
                || (job.alloc.iter().flat_map(|a| &a.nodes))
                    .any(|n| listed(&self.nodes, nodes, n.node.idx())))
    }
}

/// Which cluster each id is for, given what each cluster said of the ids (`None` if it could
/// not be asked): an index per id, or the message that refuses it.
fn owners(
    ids: &[Named],
    clusters: &[(&str, Option<JobsView>)],
) -> Vec<Result<Option<usize>, String>> {
    let one = |id: &Named| {
        let has = |view: &JobsView| {
            let mut jobs = view.jobs.iter();
            jobs.any(|j| !j.state.is_final() && covers(&id.sel, j))
        };
        let found: Vec<usize> = (0..clusters.len())
            .filter(|i| clusters[*i].1.as_ref().is_some_and(has))
            .collect();
        let silent: Vec<&str> = clusters
            .iter()
            .filter(|c| c.1.is_none())
            .map(|c| c.0)
            .collect();
        match found[..] {
            [] => Ok(None),
            [at] if silent.is_empty() => Ok(Some(at)),
            [_] => Err(format!(
                "Job {}: not cancelled, as {} could not be asked whether it has it too. Name one \
                 with -M.",
                id.sel,
                silent.join(", ")
            )),
            _ => {
                let names: Vec<&str> = found.iter().map(|i| clusters[*i].0).collect();
                Err(format!(
                    "Job {} is on more than one cluster: {}. Name one with -M.",
                    id.sel,
                    names.join(", ")
                ))
            }
        }
    };
    ids.iter().map(one).collect()
}

/// One thing to cancel or signal.
struct Aim {
    sel: JobSel,
    scope: SignalScope,
    /// How messages call it.
    label: String,
}

/// What `-v` says before doing it.
fn announce(signal: Option<i32>, scope: SignalScope, label: &str) -> String {
    let what = match scope {
        SignalScope::Batch => "batch job",
        SignalScope::Full => "full job",
        SignalScope::Step(_) => "step",
        SignalScope::Steps => "job",
    };
    match signal {
        None => format!("scancel: Terminating {what} {label}"),
        Some(signal) => format!("scancel: Signal {signal} to {what} {label}"),
    }
}

/// What `-i` asks about one job, whose name is its owner's text.
fn question(label: &str, name: &str, partition: &str, cluster: &str) -> String {
    let name = text::safe(name);
    format!("Cancel job_id={label} name={name} partition={partition}{cluster} [y/n]? ")
}

/// The jobs a cluster has of these.
fn jobs_of(target: &Target, sels: Vec<JobSel>) -> Result<JobsView, CtlError> {
    let filter = JobFilter {
        jobs: sels,
        brief: true,
        ..JobFilter::default()
    };
    target.connect()?.jobs(filter)
}

/// One run of scancel.
struct Scancel {
    options: Options,
    /// Whether clusters were named.
    named: bool,
    status: i32,
}

impl Scancel {
    fn error(&mut self, message: impl std::fmt::Display) {
        self.status = 1;
        if !self.options.quiet {
            eprintln!("scancel: error: {message}");
        }
    }

    /// The message about an id that could not be cancelled or signalled.
    fn refused(&mut self, scope: SignalScope, label: &str, why: impl std::fmt::Display) {
        let step = match scope {
            SignalScope::Step(_) => "step ",
            SignalScope::Steps | SignalScope::Batch | SignalScope::Full => "",
        };
        self.error(format_args!(
            "Kill job error on job {step}id {label}: {why}"
        ));
    }

    /// The same for a program: a line about the job.
    fn tell(&self, label: &str, why: &ApiError) {
        if self.options.agent {
            agent::Error::refused(why, None).report(Some(label));
        }
    }

    /// An id that no cluster has.
    fn unknown(&mut self, scope: SignalScope, label: &str) {
        self.refused(scope, label, ErrorCode::InvalidJobId.text());
        self.tell(label, &ErrorCode::InvalidJobId.into());
    }

    fn lost(&mut self, target: &Target, why: &CtlError) {
        self.status = 1;
        multi::unreachable("scancel", target, why);
    }

    /// Gives each cluster the ids that are its own.
    fn share(&mut self, targets: &[Target]) -> Vec<Vec<Named>> {
        let ids = self.options.ids.clone();
        let mut shares = vec![Vec::new(); targets.len()];
        if targets.len() == 1 || ids.is_empty() {
            shares.fill(ids);
            return shares;
        }
        let mut views = Vec::new();
        for target in targets {
            let sels = ids.iter().map(|id| JobSel::job(id.sel.job)).collect();
            let view = jobs_of(target, sels).map_err(|why| self.lost(target, &why));
            views.push((target.name.as_str(), view.ok()));
        }
        for (id, owner) in ids.iter().zip(owners(&ids, &views)) {
            match owner {
                Ok(Some(at)) => shares[at].push(id.clone()),
                Ok(None) if views.iter().any(|v| v.1.is_none()) => {}
                Ok(None) if self.options.plain() && id.step.is_none() => {}
                Ok(None) => self.unknown(id.step.unwrap_or(self.options.scope), &id.text),
                Err(why) => self.error(why),
            }
        }
        shares
    }

    /// What to aim at on one cluster. Without filters or questions the ids say it all.
    fn aims(&mut self, target: &Target, ids: &[Named]) -> Option<Vec<Aim>> {
        let by_id = |id: &Named, scope| Aim {
            sel: id.sel.clone(),
            scope: id.step.unwrap_or(scope),
            label: id.text.clone(),
        };
        if self.options.filters.said.is_empty() && !self.options.interactive {
            return Some(ids.iter().map(|id| by_id(id, self.options.scope)).collect());
        }
        let sels = ids.iter().map(|id| id.sel.clone()).collect();
        let view = match jobs_of(target, sels) {
            Ok(view) => view,
            Err(why) => {
                self.lost(target, &why);
                return None;
            }
        };
        let mut aims = Vec::new();
        let people = crate::facts::People::default();
        let mut unmatched: Vec<&Named> = ids.iter().collect();
        for job in &view.jobs {
            if !self.options.filters.matches(job, &view) {
                continue;
            }
            if !self.options.logins.is_empty()
                && !crate::glob::any(
                    &self.options.logins,
                    &people.user_in(&view, job.spec.cred.uid),
                )
            {
                continue;
            }
            let id = ids.iter().find(|id| covers(&id.sel, job));
            if id.is_none() && !ids.is_empty() {
                continue;
            }
            unmatched.retain(|u| !covers(&u.sel, job));
            let sel = only(job);
            let step = id.and_then(|id| id.step);
            let label = id.filter(|id| id.step.is_some());
            let label = label.map_or_else(|| sel.to_string(), |id| id.text.clone());
            if self.options.interactive && !self.confirmed(target, job, &view, &label) {
                continue;
            }
            aims.push(Aim {
                sel,
                scope: step.unwrap_or(self.options.scope),
                label,
            });
        }
        if !self.options.plain() {
            for id in unmatched {
                self.unknown(id.step.unwrap_or(self.options.scope), &id.text);
            }
        }
        if aims.is_empty() && ids.is_empty() && self.options.verbose {
            let said = self.options.filters.said.concat();
            eprintln!("scancel: No active jobs match ALL job filters, including: {said}");
        }
        Some(aims)
    }

    /// `-i`: asks about one job.
    fn confirmed(&self, target: &Target, job: &Job, view: &JobsView, label: &str) -> bool {
        let partition = job.parts.first();
        let partition = partition.and_then(|p| view.names.partitions.get(p.idx()));
        let partition = partition.map_or("", String::as_str);
        let cluster = if self.named {
            format!(" cluster={}", target.name)
        } else {
            String::new()
        };
        crate::emit(&question(label, &job.spec.name, partition, &cluster));
        let mut line = String::new();
        let read = std::io::stdin().lock().read_line(&mut line);
        read.is_ok() && line.trim_start().starts_with(['y', 'Y'])
    }

    /// Sends the requests for one cluster.
    fn strike(&mut self, target: &Target, aims: Vec<Aim>) {
        let mut scopes: Vec<SignalScope> = Vec::new();
        for aim in &aims {
            if !scopes.contains(&aim.scope) {
                scopes.push(aim.scope);
            }
        }
        let signal = self.options.signal;
        for scope in scopes {
            let these: Vec<&Aim> = aims.iter().filter(|a| a.scope == scope).collect();
            if self.options.verbose {
                for aim in &these {
                    eprintln!("{}", announce(signal, scope, &aim.label));
                }
            }
            let request = Request::Cancel {
                jobs: these.iter().map(|a| a.sel.clone()).collect(),
                signal,
                scope,
            };
            let failed = match target.connect().and_then(|mut c| c.request(request)) {
                Ok(Reply::Failed(failed)) => failed,
                Ok(Reply::Refused(why)) => {
                    let all = these.iter().map(|a| (a.sel.clone(), why.clone()));
                    all.collect()
                }
                Ok(_) => return self.lost(target, &CtlError::Unexpected),
                Err(why) if self.named => return self.lost(target, &why),
                Err(why) => {
                    for aim in &these {
                        self.refused(scope, &aim.label, &why);
                    }
                    return;
                }
            };
            for (sel, why) in failed {
                let over = matches!(why.code, ErrorCode::InvalidJobId | ErrorCode::AlreadyDone);
                // A job picked by a filter may have ended since.
                let quiet = over
                    && !matches!(scope, SignalScope::Step(_))
                    && (self.options.plain() || self.options.ids.is_empty());
                if quiet {
                    continue;
                }
                let aim = these.iter().find(|a| a.sel == sel);
                let label = aim.map_or_else(|| sel.to_string(), |a| a.label.clone());
                self.refused(scope, &label, &why);
                if let Some(detail) = ctl::detail(&why).filter(|_| !self.options.quiet) {
                    eprintln!("{detail}");
                }
                self.tell(&label, &why);
            }
        }
    }

    fn run(&mut self, targets: &[Target]) {
        let shares = self.share(targets);
        for (target, ids) in targets.iter().zip(shares) {
            if ids.is_empty() && !self.options.ids.is_empty() {
                continue;
            }
            if let Some(aims) = self.aims(target, &ids) {
                self.strike(target, aims);
            }
        }
    }
}

/// Runs the command and returns its exit status.
#[must_use]
pub fn run(args: Vec<String>) -> i32 {
    let options = match parse(args, &|name| std::env::var(name).ok()) {
        Ok(options) => options,
        Err(stop) => return stop.report(),
    };
    if options.undo {
        let jobs = options.ids.into_iter().map(|id| id.sel).collect();
        return crate::undo::scancel(jobs, options.clusters);
    }
    for warning in &options.warnings {
        crate::complain!("scancel", "{warning}");
    }
    let targets = match multi::targets("scancel", options.clusters.as_deref()) {
        Ok(targets) => targets,
        Err(status) => return status,
    };
    let mut scancel = Scancel {
        named: options.clusters.is_some(),
        options,
        status: 0,
    };
    scancel.run(&targets);
    if scancel.options.agent && scancel.status == 0 {
        agent::ok();
    }
    scancel.status
}

#[cfg(test)]
mod tests;
