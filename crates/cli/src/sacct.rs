//! `sacct`: what became of jobs and their steps.

mod document;
mod fields;
pub(crate) mod measurements;
mod options;
mod print;

use std::collections::BTreeMap;
use std::sync::Arc;

use purr_core::cluster::ClusterConfig;
use purr_core::job::JobState;
use purr_core::view::{Answer, ClusterView, HistoryFilter, JobsView, Query};

use self::document::{json, lines};
pub(crate) use self::options::Options;
use self::options::{Part, parse, selected};
use self::print::render;
#[cfg(target_os = "linux")]
use crate::Stop;
use crate::agent;
use crate::ctl::{Controller, CtlError, Target};
use crate::facts::{Facts, People};
use crate::multi;
use crate::running;
use crate::text::{self, TimeStyle};

pub(crate) const OPTIONS: &str = "allusers:a accounts=A array: brief:b batch-script:B completion:c \
constraints=C delimiter= duplicates:D helpformat:e endtime=E env-vars: expand-patterns: file=f \
federation: flags=F gid=g group= help:h nnodes=i ncpus=I jobs=j json? timelimit-min=k \
timelimit-max=K local: long:l allclusters:L clusters=M cluster= noheader:n noconvert: \
nodelist=N name= format=o parsable:p parsable2:P qos=q partition=r reason=R state=s \
starttime=S truncate:T uid=u use-local-uid: user= units= usage: verbose:v version:V wckeys=W \
whole-hetjob? associations:x allocations:X yaml? +scope=";

/// What a caller that is no command line asks of the history: `args` as `sacct` takes them,
/// with nothing from the environment.
#[cfg(target_os = "linux")]
pub(crate) fn service_options(args: Vec<String>) -> Result<Options, Stop> {
    parse(args, &|_| None, text::now())
}

/// The members of `sacct --json` for one cluster.
#[cfg(target_os = "linux")]
pub(crate) fn members(j: &mut crate::json::Json, cluster: &Cluster, options: &Options) {
    document::members(j, std::slice::from_ref(cluster), options);
}

#[cfg(target_os = "linux")]
impl Cluster {
    pub(crate) fn name(&self) -> &str {
        &self.view.names.cluster
    }
}

/// What one cluster answered.
pub(crate) struct Cluster {
    view: JobsView,
    config: Option<Box<ClusterConfig>>,
    /// Needed to count shares of GPUs for a program.
    nodes: Option<ClusterView>,
    /// The numbers of the QOS, if `QOSRAW` is asked for.
    qos: BTreeMap<String, u32>,
}

pub(crate) fn ask(controller: &mut Controller, options: &Options) -> Result<Cluster, CtlError> {
    let filter = HistoryFilter {
        jobs: options.jobs.iter().map(|(s, _)| s.clone()).collect(),
        // A cluster may have different login names. Apply mixed UID and
        // pattern filters to the caller's authorized records in selected().
        uids: options
            .uids
            .clone()
            .filter(|_| options.user_masks.is_empty())
            .unwrap_or_default(),
        since: (options.since.0 > 0).then_some(options.since),
        until: Some(options.until),
        duplicates: options.duplicates,
        scope: options.scope.clone(),
        ..HistoryFilter::default()
    };
    let view = controller.history(filter)?;
    let nodes = if options.agent {
        agent::nodes_for_shares(controller, &view)?
    } else {
        None
    };
    let mut qos = BTreeMap::new();
    if options.fields.iter().any(|f| f.name == "QOSRAW")
        && let Answer::Accounts(accounts) = controller.ask(Query::Accounts)?
    {
        let all = accounts.accounts.all_qos();
        qos = all.map(|(id, q)| (q.name.clone(), id)).collect();
    }
    Ok(Cluster {
        view,
        config: Some(controller.config()?),
        nodes,
        qos,
    })
}

/// `--batch-script`: the script of every job that was named.
fn scripts(controller: &mut Controller, options: &Options) -> Result<String, CtlError> {
    let mut out = String::new();
    for (sel, _) in &options.jobs {
        let id = if sel.tasks.is_some() {
            let tasks = controller.look_up(vec![sel.clone()])?;
            let Some(task) = tasks.jobs.iter().find(|job| crate::facts::covers(sel, job)) else {
                return Err(CtlError::Refused(
                    purr_core::msg::ErrorCode::InvalidJobId.into(),
                ));
            };
            task.id
        } else {
            sel.job
        };
        let script = controller.script(id)?;
        let script = script.map(|s| String::from_utf8_lossy(&s).into_owned());
        let dashes = "-".repeat(80);
        let script = text::safe_lines(script.as_deref().unwrap_or("NONE"));
        out = format!("{out}Batch Script for {sel}\n{dashes}\n{script}\n");
    }
    Ok(out)
}

/// The controller knows a step once it is over. Those that run are asked of the job's nodes:
/// for the caller's own jobs, and for root also for the jobs it named.
fn running_steps(home: &Target, cluster: &mut Cluster, options: &Options) {
    let step_named = options.jobs.iter().any(|(_, p)| matches!(p, Part::Step(_)));
    let shown = options.json || !options.agent && (!options.allocations || step_named);
    if !shown {
        return;
    }
    let me = rustix::process::getuid().as_raw();
    let people = People::default();
    let facts = Facts {
        view: &cluster.view,
        config: cluster.config.as_deref(),
        people: &people,
    };
    let mut told = Vec::new();
    for (at, job) in cluster.view.jobs.iter().enumerate() {
        let holds = matches!(job.state, JobState::Running | JobState::Suspended);
        let may = job.spec.cred.uid == me || me == 0 && !options.jobs.is_empty();
        if holds && may && selected(job, &facts, options) {
            let nodes = facts.node_names(job);
            told.push((at, running::ask(home, job.id, &nodes, true)));
        }
    }
    let now = cluster.view.now;
    for (at, heard) in told {
        if let Some(job) = cluster.view.jobs.get_mut(at) {
            running::fill(Arc::make_mut(job), &heard, now);
        }
    }
}

/// Runs the command and returns its exit status.
#[must_use]
pub fn run(args: Vec<String>) -> i32 {
    let flags = args.iter().filter(|a| a.starts_with('-')).cloned();
    let command: Vec<String> = std::iter::once("sacct".to_owned()).chain(flags).collect();
    let command: Vec<&str> = command.iter().map(String::as_str).collect();
    let env = |name: &str| std::env::var(name).ok();
    let options = match parse(args, &env, text::now()) {
        Ok(options) => options,
        Err(stop) => return stop.report(),
    };
    if !options.agent {
        agent::as_slurm();
    }
    for warning in &options.warnings {
        eprint!("{warning}");
    }
    let targets = match multi::targets("sacct", options.clusters.as_deref()) {
        Ok(targets) => targets,
        Err(status) => return status,
    };
    let ask_one = |c: &mut Controller| {
        if options.scripts {
            scripts(c, &options).map(|text| (text, None))
        } else {
            ask(c, &options).map(|cluster| (String::new(), Some(cluster)))
        }
    };
    let complain = |t: &_, why: &_| multi::unreachable("sacct", t, why);
    let (answers, status) = multi::ask_all(&targets, ask_one, complain);
    let mut listed = String::new();
    let mut clusters = Vec::new();
    for (target, (text, cluster)) in answers {
        listed.push_str(&text);
        if let Some(mut cluster) = cluster {
            running_steps(target, &mut cluster, &options);
            clusters.push(cluster);
        }
    }
    let out = if options.scripts {
        listed
    } else if clusters.is_empty() {
        String::new()
    } else if options.json {
        json(&clusters, &options, &command)
    } else if options.agent {
        lines(&clusters, &options)
    } else {
        render(
            &clusters,
            &People::default(),
            &options,
            &TimeStyle::from_env(),
        )
    };
    crate::emit(&out);
    status
}

#[cfg(test)]
mod tests;
