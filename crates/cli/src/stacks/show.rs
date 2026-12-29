//! Lists together the processes that stand at the same place.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use purr_core::hostlist;

use super::report::{Process, Waits};
use crate::json::Json;
use crate::text;

/// Processes of one node shown by number; the rest are counted.
const SHOWN: usize = 12;

/// Processes that stand at the same place.
pub(super) struct Group<'a> {
    /// What they are all: the program, where its first thread stands, and the Python stacks.
    pub(super) alike: &'a Process,
    /// Each with its node, in the order of nodes and numbers.
    pub(super) members: Vec<(&'a str, &'a Process)>,
}

/// The name of the program of a command line.
fn program(command: &str) -> &str {
    let first = command.split(' ').next().unwrap_or_default();
    let name = Path::new(first).file_name().and_then(|n| n.to_str());
    name.unwrap_or(first)
}

/// The processes of a job, those that stand at the same place together: those that cannot be
/// interrupted first, then the largest group.
pub(super) fn groups<'a>(processes: &'a [(String, Process)]) -> Vec<Group<'a>> {
    type Place<'a> = (
        &'a str,
        &'a Waits,
        Vec<&'a Waits>,
        &'a Option<Result<String, String>>,
    );
    let mut found: BTreeMap<Place<'a>, Vec<(&'a str, &'a Process)>> = BTreeMap::new();
    for (node, process) in processes {
        let mut others: Vec<&Waits> = process.others.iter().map(|(_, w)| w).collect();
        others.sort();
        let place = (
            program(&process.command),
            &process.main,
            others,
            &process.python,
        );
        found.entry(place).or_default().push((node, process));
    }
    let mut groups: Vec<Group<'a>> = found
        .into_values()
        .filter_map(|mut members| {
            members.sort_by_key(|&(node, p)| (node, p.pid));
            let alike = members.first()?.1;
            Some(Group { alike, members })
        })
        .collect();
    groups.sort_by_key(|g| {
        let stuck = g.alike.main.state != 'D';
        (
            stuck,
            std::cmp::Reverse(g.members.len()),
            g.members[0].1.pid,
        )
    });
    groups
}

/// What a state of `ps` means.
fn state_word(state: char) -> &'static str {
    match state {
        'R' => "running",
        'S' => "sleeping",
        'D' => "stuck in the kernel",
        'T' | 't' => "stopped",
        'Z' => "ended, not collected",
        'I' => "idle",
        'X' => "ending",
        _ => "in state",
    }
}

/// `sleeping (S) in futex_wait_queue`.
fn place(waits: &Waits) -> String {
    let mut text = format!("{} ({})", state_word(waits.state), waits.state);
    if !waits.wchan.is_empty() {
        let _ = write!(text, " in {}", text::safe(&waits.wchan));
    }
    text
}

fn plural(n: usize, word: &str) -> String {
    let es = if word.ends_with('s') { "es" } else { "s" };
    let tail = if n == 1 { "" } else { es };
    format!("{n} {word}{tail}")
}

/// The command line of the first, and how many others there are.
fn commands(group: &Group<'_>) -> String {
    let mut different: Vec<&str> = group.members.iter().map(|m| &*m.1.command).collect();
    different.sort_unstable();
    different.dedup();
    let first = text::safe(&group.alike.command).into_owned();
    match different.len() {
        0 | 1 => first,
        n => format!("{first}  (and {} like it)", n - 1),
    }
}

/// The processes of a node: `n1: 1201 rank 0, 1202 rank 1`.
fn members(group: &Group<'_>, steps: bool) -> String {
    let mut by_node: BTreeMap<&str, Vec<&Process>> = BTreeMap::new();
    for &(node, process) in &group.members {
        by_node.entry(node).or_default().push(process);
    }
    let mut out = String::new();
    for (node, processes) in by_node {
        let shown: Vec<String> = processes
            .iter()
            .take(SHOWN)
            .map(|p| {
                let mut one = p.pid.to_string();
                if let Some(rank) = p.rank {
                    let _ = write!(one, " rank {rank}");
                }
                if steps && !p.step.is_empty() {
                    let _ = write!(one, " step {}", text::safe(&p.step));
                }
                one
            })
            .collect();
        let _ = write!(out, "    {}: {}", text::safe(node), shown.join(", "));
        if processes.len() > SHOWN {
            let _ = write!(out, " and {} more", processes.len() - SHOWN);
        }
        out.push('\n');
    }
    out
}

/// The whole answer for people. `nodes` are those of the job, `silent` those that did not
/// answer.
pub(super) fn words(head: &str, groups: &[Group<'_>], silent: &[String]) -> String {
    let processes: usize = groups.iter().map(|g| g.members.len()).sum();
    let count = plural(processes, "process");
    let places = plural(groups.len(), "place");
    let mut out = format!("{head}: {count} at {places}\n");
    let mut steps: Vec<&str> = groups
        .iter()
        .flat_map(|g| g.members.iter().map(|m| &*m.1.step))
        .collect();
    steps.sort_unstable();
    steps.dedup();
    let steps = steps.len() > 1;
    for group in groups {
        let count = plural(group.members.len(), "process");
        let _ = writeln!(out, "\n{count}: {}", place(&group.alike.main));
        let _ = writeln!(out, "  {}", commands(group));
        for function in &group.alike.main.stack {
            let _ = writeln!(out, "    {}", text::safe(function));
        }
        match &group.alike.python {
            Some(Ok(stacks)) => {
                for line in stacks.lines() {
                    let _ = writeln!(out, "    {}", text::safe(line));
                }
            }
            Some(Err(why)) => {
                let _ = writeln!(out, "  no Python stack: {}", text::safe(why));
            }
            None => {}
        }
        let others: Vec<String> = group
            .alike
            .others
            .iter()
            .map(|(n, waits)| format!("{n} {}", place(waits)))
            .collect();
        if !others.is_empty() {
            let _ = writeln!(out, "  other threads: {}", others.join(", "));
        }
        out.push_str(&members(group, steps));
    }
    if !silent.is_empty() {
        let nodes = hostlist::compress(silent);
        let _ = writeln!(out, "\nno answer from {}", text::safe(&nodes));
    }
    out
}

fn waits_json(j: &mut Json, waits: &Waits) {
    j.str("state", &waits.state.to_string());
    j.str("wchan", &waits.wchan);
    if !waits.stack.is_empty() {
        j.strs("stack", &waits.stack);
    }
}

/// The group as an object's members.
pub(super) fn group_json(j: &mut Json, group: &Group<'_>) {
    waits_json(j, &group.alike.main);
    match &group.alike.python {
        Some(Ok(stacks)) => j.str("python", stacks),
        Some(Err(why)) => j.str("python_error", why),
        None => {}
    }
    j.arr("other_threads", |j| {
        for (count, waits) in &group.alike.others {
            j.obj("", |j| {
                j.raw("count", count);
                waits_json(j, waits);
            });
        }
    });
    j.arr("processes", |j| {
        for &(node, process) in &group.members {
            j.obj("", |j| {
                j.str("node", node);
                j.raw("pid", process.pid);
                if let Some(rank) = process.rank {
                    j.raw("rank", rank);
                }
                j.str("step", &process.step);
                j.str("command", &process.command);
            });
        }
    });
}
