//! `purr why`: why jobs wait, when they can expect to start and what would let them start
//! now, in plain words.

use std::sync::Arc;

use purr_conf::grammar;
use purr_core::cluster::ClusterConfig;
use purr_core::ids::{JobId, NodeIdx, PartIdx};
use purr_core::job::{Job, JobState};
use purr_core::msg::JobSel;
use purr_core::sched::Explanation;
use purr_core::spec::DepTerm;
use purr_core::time::{Span, Time};
use purr_core::view::accounting::AccountsView;
use purr_core::view::{Answer, ClusterView, JobsView, Query};

use crate::agent;
use crate::args::Args;
use crate::ctl::{self, Controller, CtlError};
use crate::facts::{Facts, People, Row, covers};
use crate::json::Json;
use crate::{Stop, text};

mod document;
mod limits;
mod report;
mod words;

const OPTIONS: &str = "json? help:h version:V";

const HELP: &str = "\
Usage: purr why [--json] JOBID...

Says why each job waits: what it waits for, how many waiting jobs are ahead of it, when and
where it is expected to start and which job's end makes that possible, and which single
changes to its request would let it start now. An expected start assumes that nobody submits
anything more important and that every job takes as long as its time limit allows. For a job
that is not waiting any more it says what became of it, and what to ask for if it ran out of
time or memory.
";

/// A moment from now that is as good as now.
const SOON: Span = Span::from_secs(1);

/// A condition of `--dependency` that does not hold yet, in words.
struct Need {
    kind: &'static str,
    /// The job it is about, as written.
    on: String,
    /// What has to happen.
    what: String,
    /// What that job is doing.
    state: String,
    failed: bool,
}

/// What there is to say about one job, or the waiting tasks of an array.
struct Report {
    job: JobId,
    label: String,
    name: String,
    user: Arc<str>,
    state: &'static str,
    /// For a job that does not wait: what became of it.
    over: Option<String>,
    /// What to do about the way it ended.
    advice: Option<String>,
    /// Why it is kept from being considered at all.
    holds: Vec<String>,
    begin: Option<Time>,
    needs: Vec<Need>,
    /// Any one of the needs is enough.
    any: bool,
    /// The scheduler's view, for each partition it is queued in.
    parts: Vec<Explanation>,
    /// The reservation it is to run in, and the time of it that is on or comes next; none if it
    /// is gone.
    reservation: Option<(String, Option<(Time, Time)>)>,
    /// Reservations of others that keep nodes from it.
    kept: Vec<Kept>,
}

/// A reservation of others that keeps a job off some nodes of its partitions.
struct Kept {
    name: String,
    nodes: String,
    from: Time,
    until: Time,
    maintenance: bool,
}

/// Nodes that are out of service in the same way and for the same reason.
struct Missing<'a> {
    nodes: Vec<&'a str>,
    state: &'static str,
    reason: &'a str,
}

/// Everything the reports are made from.
struct World<'a> {
    facts: Facts<'a>,
    cluster: &'a ClusterView,
    /// The accounts, when a limit holds one of the jobs.
    accounts: Option<&'a AccountsView>,
}

impl<'a> World<'a> {
    fn job(&self, id: JobId) -> Option<&'a Job> {
        let jobs = &self.facts.view.jobs;
        let found = jobs.binary_search_by_key(&id, |j| j.id);
        found.ok().map(|i| &*jobs[i])
    }

    fn partition(&self, part: PartIdx) -> &'a str {
        let names = &self.facts.view.names.partitions;
        names.get(part.idx()).map_or("?", String::as_str)
    }

    fn nodes(&self, nodes: &[NodeIdx]) -> Vec<&'a str> {
        let names = &self.facts.view.names.nodes;
        let each = nodes.iter().filter_map(|n| names.get(n.idx()));
        each.map(String::as_str).collect()
    }
}

/// What the command line asks for.
struct Options {
    jobs: Vec<JobSel>,
    json: bool,
}

fn parse(args: Vec<String>) -> Result<Options, Stop> {
    let args = Args::command("purr why", OPTIONS, HELP, args, &[])?;
    let fail = |m: String| Stop::error("purr why", m);
    let mut jobs = Vec::new();
    for word in args.operands.iter().flat_map(|w| w.split(',')) {
        let sel = grammar::job_sel(word).map_err(|_| fail(format!("Invalid job id: {word}")))?;
        jobs.push(sel);
    }
    if jobs.is_empty() {
        return Err(fail("no job id given".to_owned()));
    }
    let json = args.has("json");
    Ok(Options { jobs, json })
}

/// The jobs to report about for one id of the command line, with what to call each: the job,
/// or the first of the waiting tasks of an array for all of them.
fn chosen<'a>(facts: &Facts<'a>, sel: &JobSel) -> Vec<(&'a Job, String)> {
    let view: &'a JobsView = facts.view;
    let jobs = view.jobs.iter().map(|j| &**j);
    let jobs: Vec<&'a Job> = jobs.filter(|j| covers(sel, j)).collect();
    let waiting: Vec<&'a Job> = jobs
        .iter()
        .copied()
        .filter(|j| j.state == JobState::Pending)
        .collect();
    let own = |job: &'a Job| (job, facts.id_text(&Row { job, folded: None }, 0));
    match (&jobs[..], &waiting[..]) {
        ([job], _) => vec![(*job, sel.to_string())],
        (_, [first, ..]) => {
            let tasks: Vec<u32> = waiting.iter().filter_map(|j| Some(j.array?.task)).collect();
            let set = text::task_set(&tasks, facts.throttle(first), 0);
            vec![(*first, format!("{}_[{set}]", sel.job))]
        }
        _ => jobs.iter().copied().map(own).collect(),
    }
}

/// True for a job the scheduler may have something to say about.
fn considered(job: &Job) -> bool {
    job.state == JobState::Pending && job.hold.is_none() && job.ending.is_none()
}

fn answer(controller: &mut Controller, options: &Options) -> Result<(String, i32), CtlError> {
    let mut view = controller.look_up(options.jobs.clone())?;
    let people = People::default();
    // The jobs that those shown wait for, directly or by way of the scheduler.
    let mut wanted: Vec<JobSel> = Vec::new();
    let mut explained: Vec<(JobId, Vec<Explanation>)> = Vec::new();
    let facts = Facts {
        view: &view,
        config: None,
        people: &people,
    };
    for (job, _) in options.jobs.iter().flat_map(|sel| chosen(&facts, sel)) {
        let terms = job.spec.dependency.iter().flat_map(|d| &d.terms);
        wanted.extend(terms.filter_map(|term| match term {
            DepTerm::After(t, _)
            | DepTerm::AfterAny(t)
            | DepTerm::AfterOk(t)
            | DepTerm::AfterNotOk(t)
            | DepTerm::AfterCorr(t)
            | DepTerm::AfterIf(t, _) => Some(JobSel::job(t.job)),
            DepTerm::Singleton => None,
        }));
        if considered(job) {
            let Answer::Explained(parts) = controller.ask(Query::Explain(job.id))? else {
                return Err(CtlError::Unexpected);
            };
            let after = parts.iter().flat_map(|e| &e.after);
            wanted.extend(after.map(|id| JobSel::job(*id)));
            explained.push((job.id, parts));
        }
    }
    wanted.retain(|sel| !view.jobs.iter().any(|j| covers(sel, j)));
    wanted.sort_by_key(|sel| sel.job);
    wanted.dedup();
    if !wanted.is_empty() {
        view.jobs.extend(controller.look_up(wanted)?.jobs);
        ctl::latest(&mut view.jobs);
    }
    let (config, cluster) = (controller.config()?, controller.cluster()?);
    let limited = explained
        .iter()
        .flat_map(|(_, parts)| parts)
        .any(|e| e.limit.is_some());
    let accounts = if limited {
        match controller.ask(Query::Accounts)? {
            Answer::Accounts(view) => Some(view),
            Answer::Jobs(_)
            | Answer::Queue(_)
            | Answer::Cluster(_)
            | Answer::Config(_)
            | Answer::Stats(_)
            | Answer::History(_)
            | Answer::Script(_)
            | Answer::Pong { .. }
            | Answer::Explained(_)
            | Answer::News(_)
            | Answer::Scopes(_, _)
            | Answer::Priorities(_)
            | Answer::Report(_)
            | Answer::Accounting(_)
            | Answer::Bundle(_)
            | Answer::ConfigFile(_, _, _)
            | Answer::Crontab(_)
            | Answer::Triggers(_)
            | Answer::Ecosystem(_) => return Err(CtlError::Unexpected),
        }
    } else {
        None
    };
    let cluster = (&*config, &cluster, accounts.as_deref());
    Ok(render(&view, cluster, &people, options, &explained))
}

/// The output and the exit status. Ids that name nothing are told to standard error.
fn render(
    view: &JobsView,
    (config, cluster, accounts): (&ClusterConfig, &ClusterView, Option<&AccountsView>),
    people: &People,
    options: &Options,
    explained: &[(JobId, Vec<Explanation>)],
) -> (String, i32) {
    let facts = Facts {
        view,
        config: Some(config),
        people,
    };
    let world = World {
        facts,
        cluster,
        accounts,
    };
    let mut reports = Vec::new();
    let mut status = 0;
    for sel in &options.jobs {
        let shown = chosen(&world.facts, sel);
        if shown.is_empty() {
            eprintln!("purr why: error: Invalid job id specified: {sel}");
            status = 1;
        }
        for (job, label) in shown {
            let found = explained.iter().find(|e| e.0 == job.id);
            let parts = found.map_or_else(Vec::new, |e| e.1.clone());
            reports.push(world.report(job, label, parts));
        }
    }
    let compact = agent::on() && !options.json;
    let out = if options.json || compact {
        Json::shaped(compact, |j| {
            j.arr("jobs", |j| {
                for report in &reports {
                    j.obj("", |j| world.json(j, report));
                }
            });
        })
    } else {
        let each: Vec<String> = reports.iter().map(|r| world.words(r)).collect();
        each.join("\n")
    };
    (out, status)
}

/// What there is to say about one job, as the command prints it.
pub(crate) fn told(controller: &mut Controller, job: &JobSel) -> Result<String, CtlError> {
    let options = Options {
        jobs: vec![job.clone()],
        json: false,
    };
    Ok(answer(controller, &options)?.0)
}

/// What `purr why` says about a job, for `purr top`; nothing if there is no such job.
pub(crate) fn words_for(controller: &mut Controller, job: JobSel) -> Result<String, CtlError> {
    // Whoever asks for a job that is gone would be told on standard error, which is
    // somebody's screen here.
    if controller.look_up(vec![job.clone()])?.jobs.is_empty() {
        return Ok(String::new());
    }
    told(controller, &job)
}

/// Runs the command and returns its exit status.
#[must_use]
pub fn run(args: Vec<String>) -> i32 {
    let options = match parse(args) {
        Ok(options) => options,
        Err(stop) => return stop.report(),
    };
    if options.json {
        agent::as_slurm();
    }
    match Controller::connect().and_then(|mut c| answer(&mut c, &options)) {
        Ok((out, status)) => {
            crate::emit(&out);
            status
        }
        Err(why) => {
            crate::complain!("purr why", "{why}");
            1
        }
    }
}

#[cfg(test)]
mod tests;
