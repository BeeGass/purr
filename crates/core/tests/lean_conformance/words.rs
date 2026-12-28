//! Writing commands and answers the way the model reads and writes them.

use super::*;

/// A list as the model reads it: its length, then its items.
pub(super) fn words<T>(items: &[T], mut word: impl FnMut(&T) -> String) -> String {
    let mut out = items.len().to_string();
    for item in items {
        out.push(' ');
        out.push_str(&word(item));
    }
    out
}

/// A list as the model writes it.
pub(super) fn list<T>(items: impl IntoIterator<Item = T>, show: impl FnMut(T) -> String) -> String {
    let items: Vec<String> = items.into_iter().map(show).collect();
    format!("[{}]", items.join(","))
}

pub(super) fn or_dash<T: std::fmt::Display>(value: Option<T>) -> String {
    value.map_or_else(|| "-".to_owned(), |v| v.to_string())
}

fn mem_words(mem: Option<MemReq>) -> String {
    match mem {
        None => "-".into(),
        Some(MemReq::PerNode(m)) => format!("node {m}"),
        Some(MemReq::PerCpu(m)) => format!("cpu {m}"),
        Some(MemReq::PerGpu(m)) => format!("gpu {m}"),
        Some(MemReq::WholeNode) => "whole".into(),
    }
}

pub(super) fn request_words(res: &Resources) -> String {
    let gres = words(&res.gres, |g| {
        let per = match g.per {
            Per::Node => "node",
            Per::Task => "task",
            Per::Job => "job",
        };
        format!("{} {} {} {per}", g.kind, or_dash(g.model.as_ref()), g.count)
    });
    format!(
        "{} {} {} {} {} {} {} {gres} {} {} {}",
        res.min_nodes,
        or_dash(res.max_nodes),
        or_dash(res.ntasks),
        or_dash(res.ntasks_per_node),
        or_dash(res.cpus_per_task),
        u8::from(res.one_thread_per_core),
        mem_words(res.mem),
        u8::from(res.exclusive),
        words(&res.nodelist, Clone::clone),
        words(&res.exclude, Clone::clone),
    )
}

pub(super) fn node_words((cfg, usable): &(Option<NodeConfig>, bool)) -> String {
    let cfg = cfg.as_ref().map_or_else(
        || "-".to_owned(),
        |c| {
            let counts = words(&c.counts, |x| {
                format!("{} {} {}", x.kind, or_dash(x.model.as_ref()), x.count)
            });
            let devices = words(&c.devices, |d| {
                format!(
                    "{} {} {} {}",
                    d.kind,
                    or_dash(d.model.as_ref()),
                    d.units,
                    or_dash(d.shared_as.as_ref())
                )
            });
            format!(
                "{} {} {} {} {counts} {devices}",
                c.cores(),
                c.threads_per_core,
                c.mem_mb,
                c.weight
            )
        },
    );
    format!("{cfg} {}", u8::from(*usable))
}

pub(super) fn part_words(part: Option<&(PartitionConfig, Vec<NodeIdx>)>) -> String {
    let Some((cfg, nodes)) = part else {
        return "-".into();
    };
    let down = if cfg.state == PartitionState::Inactive {
        "PartitionInactive"
    } else {
        "PartitionDown"
    };
    format!(
        "{} {} {down} {} {} {} {} {} {} {}",
        words(nodes, |n| n.0.to_string()),
        u8::from(cfg.state.starts()),
        cfg.max_time.0,
        cfg.min_nodes,
        or_dash(cfg.max_nodes),
        u8::from(cfg.exclusive),
        mem_words(cfg.def_mem),
        mem_words(cfg.max_mem),
        cfg.priority_tier
    )
}

pub(super) fn show_start(start: &Start) -> String {
    let places = list(&start.alloc.nodes, |a| {
        let devices = list(&a.devices, |d| {
            format!("{}:{}:{}", d.kind, d.device, d.units)
        });
        let counts = list(&a.counts, |c| format!("{}:{}:{}", c.kind, c.item, c.units));
        format!(
            "({} {} {} {} {} {devices} {counts})",
            a.node,
            a.tasks,
            a.cores.len(),
            a.cpus,
            a.mem_mb
        )
    });
    format!("({} {} {places})", start.job, start.part)
}

pub(super) fn show_waiting(waiting: Waiting) -> String {
    format!("({} {})", waiting.job, waiting.reason.name())
}

pub(super) fn show_check(result: &Result<Option<Reason>, Impossible>) -> String {
    match result {
        Ok(blocked) => format!("check ok {}", or_dash(blocked.map(Reason::name))),
        Err(e) => {
            let kind = match e {
                Impossible::Nodes(_) => "Nodes",
                Impossible::Memory(_) => "Memory",
                Impossible::Gres(_) => "Gres",
                Impossible::NodeName(_) => "NodeName",
                Impossible::Feature(_) => "Feature",
                Impossible::Reservation(_) => "Reservation",
                Impossible::License(_) => "License",
                Impossible::Prefer(_) => "Prefer",
                Impossible::Topology(_) => "Topology",
            };
            format!("check err {kind}")
        }
    }
}
