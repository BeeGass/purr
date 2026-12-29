//! The listing of `sinfo`: which nodes share a row, the order of the rows and how they are
//! written.

use std::cmp::Ordering;
use std::fmt::Write as _;

use purr_core::view::{ClusterView, NodeView};

use super::columns::{EXACT, Line, Look, OF_PARTITION, SPLITTING, cell};
use super::options::{Options, matches};
use crate::agent;
use crate::json::Json;
use crate::table::{Heading, Layout, among};
use crate::{nodes, text};

/// Compares two cells: numbers by value, everything else as text.
fn compare(a: &str, b: &str) -> Ordering {
    let number = |s: &str| s.trim_end_matches('+').parse::<u64>().ok();
    match (number(a), number(b)) {
        (Some(x), Some(y)) => x.cmp(&y),
        _ => a.cmp(b),
    }
}

/// The partitions that are listed, as positions in the view.
fn shown(view: &ClusterView, options: &Options) -> Vec<usize> {
    view.partitions
        .iter()
        .enumerate()
        .filter(|(_, p)| {
            let named = crate::glob::any(&options.partitions, &p.name);
            if options.partitions.is_empty() {
                options.all || !nodes::closed(p)
            } else {
                named
            }
        })
        .map(|(i, _)| i)
        .collect()
}

/// Whether the filters for nodes keep this one.
fn wanted(node: &NodeView, options: &Options, view: &ClusterView) -> bool {
    (options.nodes.is_empty() || crate::glob::any(&options.nodes, &node.config.name))
        && matches(&options.states, node, view)
        && options.responding.is_none_or(|r| node.responding == r)
}

/// One line for each node, for a program. `cluster` names the cluster where there are more.
pub(super) fn node_lines(view: &ClusterView, options: &Options, cluster: Option<&str>) -> String {
    let shown = shown(view, options);
    let each = view
        .nodes
        .iter()
        .filter(|n| wanted(n, options, view))
        .filter_map(|node| {
            let theirs = shown.iter().map(|i| &view.partitions[*i]);
            let theirs = theirs.filter(|p| p.nodes.contains(&node.config.name));
            let names: Vec<&str> = theirs.map(|p| p.name.as_str()).collect();
            (!names.is_empty()).then(|| {
                Json::compact(|j| {
                    agent::node(j, node, view, &names);
                    if let Some(cluster) = cluster {
                        j.str("cluster", cluster);
                    }
                })
            })
        });
    each.collect()
}

/// The rows of a listing, grouped and sorted.
pub(super) fn lines<'a>(look: &Look<'a>, options: &Options) -> Vec<Line<'a>> {
    let view = look.view;
    let shown = shown(view, options);
    let keep = |n: &NodeView| wanted(n, options, view);
    let columns: Vec<&str> = options.layout.keys().map(|h| h.name).collect();
    let by_partition = options.per_node || columns.iter().any(|c| among(OF_PARTITION, c));
    let members = |i: usize| {
        let names = &view.partitions[i].nodes;
        view.nodes
            .iter()
            .filter(|n| names.contains(&n.config.name) && keep(n))
    };

    // Nodes join the row of the first node they cannot be told apart from.
    let mut rows: Vec<(Vec<String>, Line<'a>)> = Vec::new();
    let mut add = |partition: Option<usize>, node: &'a NodeView| {
        let alone = Line {
            partition,
            nodes: vec![node],
        };
        let mut key: Vec<String> = columns
            .iter()
            .filter(|c| among(SPLITTING, c) || (options.exact && among(EXACT, c)))
            .map(|c| cell(c, &alone, look))
            .collect();
        key.push(partition.map_or(String::new(), |p| p.to_string()));
        if options.per_node {
            key.push(node.config.name.clone());
        }
        match rows.iter_mut().find(|r| r.0 == key) {
            Some(row) => row.1.nodes.push(node),
            None => rows.push((key, alone)),
        }
    };
    if by_partition {
        for &i in &shown {
            members(i).for_each(|n| add(Some(i), n));
        }
    } else {
        let listed = |n: &NodeView| {
            let mut parts = shown.iter();
            parts.any(|i| view.partitions[*i].nodes.contains(&n.config.name))
        };
        let all = view.nodes.iter().filter(|n| keep(n) && listed(n));
        all.for_each(|n| add(None, n));
    }
    let mut lines: Vec<Line<'a>> = rows.into_iter().map(|r| r.1).collect();
    // A partition without a matching node still shows.
    if by_partition && !options.per_node {
        let empty = shown.iter().filter(|i| members(**i).next().is_none());
        lines.extend(empty.map(|i| Line {
            partition: Some(*i),
            nodes: Vec::new(),
        }));
    }

    let rank = |l: &Line<'_>| {
        let first = l.nodes.first();
        first.map_or(0, |n| nodes::State::in_view(n, view).rank())
    };
    lines.sort_by(|a, b| {
        for (name, descending) in &options.sort {
            let order = match name {
                Some(n) => compare(&cell(n, a, look), &cell(n, b, look)),
                None => a.partition.cmp(&b.partition),
            };
            let order = if *descending { order.reverse() } else { order };
            if order != Ordering::Equal {
                return order;
            }
        }
        if options.per_node {
            let name = |l: &Line<'_>| l.nodes.first().map(|n| n.config.name.clone());
            (name(a), a.partition).cmp(&(name(b), b.partition))
        } else {
            a.partition.cmp(&b.partition).then(rank(b).cmp(&rank(a)))
        }
    });
    lines
}

/// Widens the name columns of the built-in layouts to their longest content.
fn fit(
    layout: &Layout<Heading>,
    lines: &[Line<'_>],
    look: &Look<'_>,
    per_node: bool,
) -> Layout<Heading> {
    let mut layout = layout.clone();
    for column in &mut layout.columns {
        let Some(heading) = column.key else { continue };
        let widest = match heading.name {
            "Partition" if column.width == 9 => look
                .view
                .partitions
                .iter()
                .map(|p| p.name.len() + usize::from(p.default))
                .max(),
            "NodeList" if per_node => lines.iter().map(|l| cell("NodeList", l, look).len()).max(),
            _ => continue,
        };
        column.width = widest.unwrap_or(0).max(9);
    }
    layout
}

/// `-T`: the reservations.
fn reservation_table(look: &Look<'_>, header: bool) -> String {
    let view = look.view;
    let named = view.reservations.iter().map(|r| r.name.len()).max();
    let Some(widest) = named else {
        return "No reservations in the system\n".to_owned();
    };
    let width = widest.max(9);
    let mut out = String::new();
    let mut row = |cells: [&str; 6]| {
        let [name, state, start, end, duration, nodes] = cells;
        let _ = writeln!(
            out,
            "{name:<width$}  {state:>8}  {start:>19}  {end:>19}  {duration:>11}  {nodes}"
        );
    };
    if header {
        row([
            "RESV_NAME",
            "STATE",
            "START_TIME",
            "END_TIME",
            "DURATION",
            "NODELIST",
        ]);
    }
    for r in &view.reservations {
        let Some((from, until)) = r.period.next(view.now) else {
            continue;
        };
        let state = if from <= view.now {
            "ACTIVE"
        } else {
            "INACTIVE"
        };
        let start = look.style.show(from, view.now);
        let end = look.style.show(until, view.now);
        let lasts = text::long_duration((until - from).secs());
        let nodes = text::node_list(&r.nodes);
        row([&r.name, state, &start, &end, &lasts, &nodes]);
    }
    out
}

/// The listing of one cluster.
pub(super) fn render(look: &Look<'_>, options: &Options) -> String {
    let mut out = String::new();
    if options.reservations {
        return reservation_table(look, options.header);
    }
    let lines = lines(look, options);
    let layout = if options.fitted {
        fit(&options.layout, &lines, look, options.per_node)
    } else {
        options.layout.clone()
    };
    if options.banner {
        out.push_str(&text::date_banner(look.view.now));
        out.push('\n');
    }
    if options.header {
        layout.line(&mut out, |heading, buffer| {
            buffer.push_str(heading.header);
            matches!(heading.name, "NodeList" | "NodeAddr" | "NodeHost")
        });
    }
    let mut named = layout.columns.iter();
    let named = named.find(|c| c.key.is_some_and(|h| h.name == "Partition"));
    let partition_width = named.map_or(0, |c| c.width);
    for line in &lines {
        layout.line(&mut out, |heading, buffer| {
            buffer.push_str(&cell(heading.name, line, look));
            // A default partition too long for its column keeps the mark that says so.
            let marked = heading.name == "Partition" && buffer.ends_with('*');
            if marked && partition_width > 0 && buffer.len() > partition_width {
                buffer.truncate(buffer.floor_char_boundary(partition_width - 1));
                buffer.push('*');
            }
            false
        });
    }
    out
}
