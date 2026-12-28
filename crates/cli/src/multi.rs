//! The clusters that `-M` or `SLURM_CLUSTERS` names, for every command that takes them.
//!
//! Three rules hold everywhere: an unknown name stops the command before it does anything, a
//! cluster that cannot be reached is named on standard error and never skipped silently, and
//! `--json` is always one document.

use std::fmt::Write;

use crate::ctl::{self, Controller, CtlError, Target};

/// The list to use: the option, else `SLURM_CLUSTERS`.
#[must_use]
pub fn list(option: Option<String>, env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    option
        .or_else(|| env("SLURM_CLUSTERS"))
        .filter(|l| !l.is_empty())
}

/// The clusters to act on, in the order of their names: those listed, or this one. `Err` is
/// the exit status after an unknown name.
///
/// # Errors
///
/// Returns `Err(1)` after reporting an error if `list` names an unknown cluster.
pub fn targets(cmd: &str, list: Option<&str>) -> Result<Vec<Target>, i32> {
    let Some(list) = list else {
        return Ok(vec![Target::own()]);
    };
    let mut found = ctl::clusters(list).map_err(|why| {
        crate::complain!(cmd, "{why}");
        1
    })?;
    found.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(found)
}

/// The one cluster scontrol and sdiag are to act on.
///
/// # Errors
///
/// Returns `Err(1)` after reporting an error if `list` contains a glob pattern for a mutating
/// command, names an unknown cluster, or does not resolve to exactly one cluster.
pub fn single(cmd: &str, list: Option<&str>) -> Result<Target, i32> {
    // Commands that change a single cluster must not acquire a different
    // target merely because an environment variable matches one socket.
    let read_only = matches!(
        cmd,
        "sshare"
            | "sprio"
            | "sreport"
            | "purr history"
            | "purr queue"
            | "purr status"
            | "purr logs"
            | "purr wait"
            | "purr events"
            | "purr stacks"
    );
    select_one(cmd, list, read_only)
}

pub(crate) fn select_one(cmd: &str, list: Option<&str>, patterns: bool) -> Result<Target, i32> {
    if !patterns && list.is_some_and(crate::glob::magic) {
        crate::complain!(cmd, "name one cluster explicitly for this command");
        return Err(1);
    }
    let mut found = targets(cmd, list)?;
    match found.pop() {
        Some(target) if found.is_empty() => Ok(target),
        _ => {
            eprintln!("{cmd}: fatal: Only one cluster can be used at a time with {cmd}");
            Err(1)
        }
    }
}

/// Says that a cluster of `-M` could not be asked.
pub fn unreachable(cmd: &str, target: &Target, why: &CtlError) {
    if target.name.is_empty() {
        crate::complain!(cmd, "{why}");
    } else {
        crate::complain!(cmd, "{}: {why}", target.name);
    }
}

/// Puts the same question to every cluster, one after the other, and returns what they said.
/// `complain` tells of those that could not be asked, and then the status is 1.
///
/// # Errors
///
/// This function does not return `Err`; failures from connecting to a target or calling `ask`
/// are passed to `complain` and cause the returned status to be `1`.
pub fn ask_all<T>(
    targets: &[Target],
    mut ask: impl FnMut(&mut Controller) -> Result<T, CtlError>,
    mut complain: impl FnMut(&Target, &CtlError),
) -> (Vec<(&Target, T)>, i32) {
    let (mut heard, mut status) = (Vec::new(), 0);
    for target in targets {
        match target.connect().and_then(|mut c| ask(&mut c)) {
            Ok(answer) => heard.push((target, answer)),
            Err(why) => {
                complain(target, &why);
                status = 1;
            }
        }
    }
    (heard, status)
}

/// What squeue and sinfo write for several clusters: each part under a `CLUSTER:` line, or
/// with `-h` and a default layout, the cluster's name in front of each row, written by
/// `column`. `parts` holds the text of each cluster.
#[must_use]
pub fn combine(
    parts: &[(&Target, String)],
    header: bool,
    column: Option<fn(&str) -> String>,
) -> String {
    let column = column.filter(|_| !header && parts.len() > 1);
    let mut out = String::new();
    for (i, (target, text)) in parts.iter().enumerate() {
        if header {
            let gap = if i > 0 { "\n" } else { "" };
            let _ = writeln!(out, "{gap}CLUSTER: {}", target.name);
        }
        match column {
            Some(column) => {
                let name = column(&target.name);
                out.extend(text.lines().map(|line| format!("{name}{line}\n")));
            }
            None => out.push_str(text),
        }
    }
    out
}
