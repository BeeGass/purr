//! `sinfo`: partitions and the states of their nodes.

mod columns;
mod document;
mod options;
mod print;

use std::thread;

pub(crate) use self::document::{partition_json, partition_tres};

use self::columns::Look;
use self::document::json;
use self::options::{Options, parse};
use self::print::{node_lines, render};
use crate::agent;
use crate::ctl::{Controller, CtlError, Target};
use crate::facts::People;
use crate::json::Json;
use crate::multi;
use crate::text::TimeStyle;

pub(crate) const OPTIONS: &str = "all:a dead:d exact:e federation: future:F help: helpformat: helpFormat: \
hide: iterate=i json? local: long:l clusters=M nodes=n noconvert: noheader:h Node:N format=o \
Format=O partition=p responding:r list-reasons:R summarize:s sort=S states=t reservation:T \
usage: verbose:v version:V yaml?";

/// Asks the clusters and writes what they hold once.
fn list_once(targets: &[Target], options: &Options, style: &TimeStyle, command: &[&str]) -> i32 {
    let complain = |target: &Target, why: &CtlError| {
        if options.clusters.is_some() {
            multi::unreachable("sinfo", target, why);
        } else {
            eprintln!("slurm_load_partitions: {why}");
        }
    };
    let (views, status) = multi::ask_all(targets, Controller::cluster, complain);
    let people = People::default();
    let many = options.clusters.is_some();
    let looks: Vec<(&Target, Look<'_>)> = views
        .iter()
        .map(|(target, view)| {
            let look = Look {
                view,
                people: &people,
                style,
                cluster: many.then_some(view.name.as_str()),
            };
            (*target, look)
        })
        .collect();
    let out = if options.agent && options.reservations {
        let each = looks.iter().flat_map(|(_, l)| {
            let all = l.view.reservations.iter();
            all.map(|r| Json::compact(|j| agent::reservation(j, r, l.view)))
        });
        each.collect()
    } else if options.agent {
        let each = looks
            .iter()
            .map(|(_, l)| node_lines(l.view, options, l.cluster));
        each.collect()
    } else if options.json {
        let looks: Vec<Look<'_>> = looks.iter().map(|l| l.1).collect();
        if looks.is_empty() {
            String::new()
        } else {
            json(&looks, options, command)
        }
    } else if many {
        let parts: Vec<_> = looks
            .iter()
            .map(|(t, l)| (*t, render(l, options)))
            .collect();
        let column: fn(&str) -> String = |name| format!("{name:<8.8}");
        multi::combine(&parts, options.header, options.fitted.then_some(column))
    } else {
        looks.iter().map(|(_, l)| render(l, options)).collect()
    };
    crate::emit(&out);
    status
}

/// Runs the command and returns its exit status.
#[must_use]
pub fn run(args: Vec<String>) -> i32 {
    let flags = args.iter().filter(|a| a.starts_with('-')).cloned();
    let command: Vec<String> = std::iter::once("sinfo".to_owned()).chain(flags).collect();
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
    let targets = match multi::targets("sinfo", options.clusters.as_deref()) {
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
