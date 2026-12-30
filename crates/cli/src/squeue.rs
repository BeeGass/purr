//! `squeue`: the jobs that are waiting, running or ending.

mod columns;
mod fast;
mod options;
mod print;

use std::sync::Arc;
use std::thread;

use purr_core::cluster::ClusterConfig;
use purr_core::queue_view::{QueueFilter, QueueView};
use purr_core::view::{ClusterView, JobFilter, JobsView};

use self::columns::Look;
pub use self::fast::project_jobs_view;
use self::options::{Options, parse};
use self::print::{render, select, shuts_out};
use crate::agent;
use crate::ctl::{Controller, CtlError, Target};
use crate::facts::{Facts, People};
use crate::json::Json;
use crate::text::TimeStyle;
use crate::{facts, jobjson, multi, running};
use purr_core::job::{Job, JobState, StepId};

pub(crate) const OPTIONS: &str = "account=A all:a array:r array-unique: cluster-constraint= clusters=M \
expand-patterns: federation: help: helpformat: helpFormat: hide: iterate=i jobs?j json? \
licenses=L local: long:l me: name=n noconvert: nodelist=w noheader:h notme: format=o Format=O \
only-job-state: partition=p priority:P qos=q reservation=R running-over= running-under= \
sibling: sort=S start: states=t steps?s usage: user=u verbose:v version:V yaml? +scope=";

/// Columns whose values depend on the configuration.
fn needs_config(options: &Options) -> bool {
    let columns = [
        "MinMemory",
        "tres-alloc",
        "Tres",
        "Requeue",
        "SchedNodes",
        "Wait4Switch",
    ];
    let asked = options.layout.keys().any(|c| columns.contains(&c.name));
    options.json || options.agent || shuts_out(options) || asked
}

fn ask(controller: &mut Controller, options: &Options) -> Result<Answered, CtlError> {
    // The end of the output only comes with jobs that are asked for by id.
    let ends = options.agent && !options.jobs.is_empty();
    let filter = JobFilter {
        jobs: options.jobs.clone(),
        brief: !options.json && !ends,
        scope: options.scope.clone(),
        ..JobFilter::default()
    };
    let view = controller.jobs(filter)?;
    let nodes = if options.agent {
        agent::nodes_for_shares(controller, &view)?
    } else {
        None
    };
    let config = needs_config(options).then(|| controller.config());
    Ok((view, config.transpose()?, nodes))
}

/// What one cluster answered.
type Answered = (JobsView, Option<Box<ClusterConfig>>, Option<ClusterView>);

enum QueueAnswer {
    Fast(QueueView, Option<Box<ClusterConfig>>),
    Full(Answered),
}

fn ask_queue(controller: &mut Controller, options: &Options) -> Result<QueueAnswer, CtlError> {
    if fast::can_use_queue_fast_path(options) {
        let filter = QueueFilter {
            jobs: options.jobs.clone(),
            scope: options.scope.clone(),
            ..QueueFilter::default()
        };
        let view = controller.queue(filter)?;
        let config = shuts_out(options)
            .then(|| controller.config())
            .transpose()?;
        return Ok(QueueAnswer::Fast(view, config));
    }
    Ok(QueueAnswer::Full(ask(controller, options)?))
}

fn bitstr_limit() -> usize {
    let set_limit = std::env::var("SLURM_BITSTR_LEN").ok();
    match set_limit.and_then(|v| v.parse().ok()) {
        Some(0) => 0,
        Some(n) => usize::min(n, 4096) - 1,
        None => 63,
    }
}

impl Options {
    fn wants_step(&self, job: &Job, step: StepId) -> bool {
        self.step_ids.is_empty()
            || self
                .step_ids
                .iter()
                .any(|(sel, wanted)| *wanted == step && facts::covers(sel, job))
    }
}

/// Only a job's owner or root may ask its nodes about its live steps.
/// The ordinary job listing never needs a connection to a node.
fn live_steps(home: &Target, view: &mut JobsView, options: &Options) {
    let privileged = rustix::process::getuid().is_root() && !options.jobs.is_empty();
    for job in &mut view.jobs {
        if !matches!(job.state, JobState::Running | JobState::Suspended)
            || job.spec.cred.uid != view.me && !privileged
            || !options.step_ids.is_empty()
                && !options
                    .step_ids
                    .iter()
                    .any(|(id, _)| facts::covers(id, job))
        {
            continue;
        }
        let names = job
            .alloc
            .iter()
            .flat_map(|a| &a.nodes)
            .filter_map(|n| view.names.nodes.get(n.node.idx()).map(String::as_str))
            .collect::<Vec<_>>();
        let heard = running::ask(home, job.id, &names, false);
        running::fill(Arc::make_mut(job), &heard, view.now);
    }
}

fn steps_json(looks: &[Look<'_>], command: &[&str]) -> String {
    Json::document(|j| {
        j.arr("steps", |j| {
            for look in looks {
                for row in select(look) {
                    let job = row.job;
                    if !matches!(job.state, JobState::Running | JobState::Suspended) {
                        continue;
                    }
                    for step in facts::steps(job, look.facts.view.now) {
                        if step.state.is_final() || !look.options.wants_step(job, step.id) {
                            continue;
                        }
                        j.obj("", |j| {
                            j.str("cluster", &look.facts.view.names.cluster);
                            j.raw("job_id", job.id);
                            if let Some(array) = job.array {
                                j.raw("array_job_id", array.base);
                                j.raw("array_task_id", array.task);
                            }
                            let id = match step.id {
                                StepId::Batch => "batch".to_owned(),
                                StepId::Num(n) => n.to_string(),
                            };
                            j.str("step_id", &id);
                            j.str("name", &step.name);
                            j.str("state", step.state.name());
                            j.raw("start", step.start.secs());
                            j.raw("tasks", step.tasks);
                            j.raw("cpus", step.cpus);
                            j.raw("nodes", step.nodes);
                        });
                    }
                }
            }
        });
        j.trailer(
            command,
            looks.first().map_or("", |l| &l.facts.view.names.cluster),
        );
    })
}

/// The jobs of one cluster for a program.
fn lines(look: &Look<'_>, nodes: Option<&ClusterView>, cluster: Option<&str>) -> String {
    let each = select(look).into_iter().map(|row| {
        Json::compact(|j| {
            agent::job(j, row.job, &look.facts, nodes);
            if let Some(cluster) = cluster {
                j.str("cluster", cluster);
            }
        })
    });
    each.collect()
}

/// The listing of one cluster's jobs, or the exit status after saying what is wrong.
fn listing(
    (view, config, nodes): &Answered,
    options: &Options,
    style: &TimeStyle,
    people: &People,
) -> Result<String, i32> {
    // One job asked for and unknown is an error; of several, the others are shown.
    if options.jobs.len() == 1 && !view.missing.is_empty() {
        eprintln!("slurm_load_jobs error: Invalid job id specified");
        return Err(1);
    }
    let unknown = options
        .nodes
        .iter()
        .find(|n| !crate::glob::magic(n) && !view.names.nodes.contains(n));
    if let Some(node) = unknown {
        crate::complain!("squeue", "Invalid node name {node}");
        return Err(1);
    }
    let look = look((view, config), options, style, people);
    Ok(if options.agent {
        let cluster = options
            .clusters
            .as_ref()
            .map(|_| view.names.cluster.as_str());
        lines(&look, nodes.as_ref(), cluster)
    } else {
        render(&look)
    })
}

fn look<'a>(
    (view, config): (&'a JobsView, &'a Option<Box<ClusterConfig>>),
    options: &'a Options,
    style: &'a TimeStyle,
    people: &'a People,
) -> Look<'a> {
    let set_limit = bitstr_limit();
    let facts = Facts {
        view,
        config: config.as_deref(),
        people,
    };
    Look {
        facts,
        style,
        options,
        set_limit,
    }
}

/// Asks the clusters and writes what they hold once.
fn list_once(targets: &[Target], options: &Options, style: &TimeStyle, command: &[&str]) -> i32 {
    let complain = |target: &Target, why: &CtlError| {
        if options.clusters.is_some() {
            multi::unreachable("squeue", target, why);
        } else {
            eprintln!("slurm_load_jobs error: {why}");
        }
    };
    let (mut answers, mut status) = multi::ask_all(targets, |c| ask_queue(c, options), complain);
    if options.steps {
        for (home, answer) in &mut answers {
            if let QueueAnswer::Full(full) = answer {
                live_steps(home, &mut full.0, options);
            }
        }
    }
    let people = People::default();
    let out = if options.json {
        let looks: Vec<Look<'_>> = answers
            .iter()
            .filter_map(|(_, a)| match a {
                QueueAnswer::Full(full) => Some(look((&full.0, &full.1), options, style, &people)),
                QueueAnswer::Fast(..) => None,
            })
            .collect();
        let parts: Vec<_> = looks.iter().map(|l| (select(l), l.facts)).collect();
        if parts.is_empty() {
            String::new()
        } else if options.steps {
            steps_json(&looks, command)
        } else {
            jobjson::document(&parts, command)
        }
    } else {
        let set_limit = bitstr_limit();
        let mut parts = Vec::new();
        for (target, answer) in &answers {
            let rendered = match answer {
                QueueAnswer::Fast(view, config) => {
                    fast::render_queue(view, config.as_deref(), options, style, &people, set_limit)
                }
                QueueAnswer::Full(full) => listing(full, options, style, &people),
            };
            match rendered {
                Ok(text) => parts.push((*target, text)),
                Err(failed) => status = failed,
            }
        }
        // Each line for a program says which cluster it is from.
        if options.clusters.is_some() && !options.agent {
            let column: fn(&str) -> String = |name| format!("{name:<10.10} ");
            multi::combine(&parts, options.header, (!options.custom).then_some(column))
        } else {
            parts.into_iter().map(|p| p.1).collect()
        }
    };
    crate::emit(&out);
    status
}

/// Runs the command and returns its exit status.
#[must_use]
pub fn run(args: Vec<String>) -> i32 {
    let flags = args.iter().filter(|a| a.starts_with('-')).cloned();
    let command: Vec<String> = std::iter::once("squeue".to_owned()).chain(flags).collect();
    let command: Vec<&str> = command.iter().map(String::as_str).collect();
    let options = match parse(args, &|name| std::env::var(name).ok()) {
        Ok(options) => options,
        Err(stop) => return stop.report(),
    };
    if !options.agent {
        agent::as_slurm();
    }
    for warning in &options.warnings {
        eprint!("{warning}");
    }
    let targets = match multi::targets("squeue", options.clusters.as_deref()) {
        Ok(targets) => targets,
        Err(status) => return status,
    };
    let style = TimeStyle::from_env();
    loop {
        let status = list_once(&targets, &options, &style, &command);
        let Some(wait) = options.iterate.filter(|_| status == 0) else {
            return status;
        };
        thread::sleep(wait);
        if !options.agent {
            crate::emit("\n");
        }
    }
}

#[cfg(test)]
mod tests;
