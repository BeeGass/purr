//! `squeue`: the jobs that are waiting, running or ending.

mod columns;
mod options;
mod print;

use std::thread;

use purr_core::cluster::ClusterConfig;
use purr_core::view::{ClusterView, JobFilter, JobsView};

use self::columns::Look;
use self::options::{Options, parse};
use self::print::{render, select, shuts_out};
use crate::agent;
use crate::ctl::{Controller, CtlError, Target};
use crate::facts::{Facts, People};
use crate::json::Json;
use crate::text::TimeStyle;
use crate::{jobjson, multi};

pub(crate) const OPTIONS: &str = "account=A all:a array:r array-unique: cluster-constraint= clusters=M \
expand-patterns: federation: help: helpformat: helpFormat: hide: iterate=i jobs?j json? \
licenses=L local: long:l me: name=n noconvert: nodelist=w noheader:h notme: format=o Format=O \
only-job-state: partition=p priority:P qos=q reservation=R running-over= running-under= \
sibling: sort=S start: states=t steps?s usage: user=u verbose:v version:V yaml? +scope=";

/// Columns whose values depend on the configuration.
fn needs_config(options: &Options) -> bool {
    let columns = ["MinMemory", "tres-alloc", "Tres", "Requeue", "SchedNodes"];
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
    let unknown = options.nodes.iter().find(|n| !view.names.nodes.contains(n));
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
    let set_limit = std::env::var("SLURM_BITSTR_LEN").ok();
    let set_limit = match set_limit.and_then(|v| v.parse().ok()) {
        Some(0) => 0,
        Some(n) => usize::min(n, 4096) - 1,
        None => 63,
    };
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
    let (answers, mut status) = multi::ask_all(targets, |c| ask(c, options), complain);
    let people = People::default();
    let out = if options.json {
        let looks: Vec<Look<'_>> = answers
            .iter()
            .map(|(_, a)| look((&a.0, &a.1), options, style, &people))
            .collect();
        let parts: Vec<_> = looks.iter().map(|l| (select(l), l.facts)).collect();
        if parts.is_empty() {
            String::new()
        } else {
            jobjson::document(&parts, command)
        }
    } else {
        let mut parts = Vec::new();
        for (target, answer) in &answers {
            match listing(answer, options, style, &people) {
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
