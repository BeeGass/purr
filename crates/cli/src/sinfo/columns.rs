//! The columns `sinfo` can show, and what each says about a row of nodes.

use purr_core::cluster::{PartitionConfig, PartitionState};
use purr_core::view::{ClusterView, NodeView};

use crate::facts::People;
use crate::nodes;
use crate::text::{self, TimeStyle};

pub(super) const COLUMNS: &str = "\
a:Available:AVAIL A:NodeAI:NODES(A/I) b:features_act:ACTIVE_FEATURES \
B:MaxCPUsPerNode:MAX_CPUS_PER_NODE c:CPUs:CPUS C:CPUsState:CPUS(A/I/O/T) d:Disk:TMP_DISK \
D:Nodes:NODES e:FreeMem:FREE_MEM E:Reason:REASON f:Features:AVAIL_FEATURES \
F:NodeAIOT:NODES(A/I/O/T) g:Groups:GROUPS G:Gres:GRES h:OverSubscribe:OVERSUBSCRIBE \
H:TimeStamp:TIMESTAMP i:Reservation:RESERVATION I:PriorityJobFactor:PRIO_JOB_FACTOR \
l:Time:TIMELIMIT L:DefaultTime:DEFAULTTIME m:Memory:MEMORY M:PreemptMode:PREEMPT_MODE \
n:NodeHost:HOSTNAMES N:NodeList:NODELIST o:NodeAddr:NODE_ADDR O:CPUsLoad:CPU_LOAD \
p:PriorityTier:PRIO_TIER P:Partition:PARTITION r:Root:ROOT R:PartitionName:PARTITION \
s:Size:JOB_SIZE S:AllocNodes:ALLOCNODES t:StateCompact:STATE T:StateLong:STATE u:User:USER \
U:UserLong:USER v:Version:VERSION V:Cluster:CLUSTER w:Weight:WEIGHT X:Sockets:SOCKETS \
Y:Cores:CORES Z:Threads:THREADS z:SocketCoreThread:S:C:T -:StateComplete:STATECOMPLETE \
-:AllocMem:ALLOCMEM -:GresUsed:GRES_USED -:Port:PORT";

/// Columns that come from the partition: with one of them rows are kept by partition.
pub(super) const OF_PARTITION: &str = "\
Partition PartitionName Available Time DefaultTime OverSubscribe Root Groups AllocNodes \
Size PriorityTier PriorityJobFactor PreemptMode MaxCPUsPerNode";

/// Columns about nodes that keep nodes apart which differ in them.
pub(super) const SPLITTING: &str = "\
StateCompact StateLong StateComplete Reason User UserLong TimeStamp Gres GresUsed Features \
features_act NodeHost NodeAddr Port Reservation";

/// Numbers that split rows only with `--exact`; otherwise the smallest is shown with `+`.
pub(super) const EXACT: &str =
    "CPUs Memory AllocMem Disk Weight Sockets Cores Threads SocketCoreThread";

/// What a cell needs besides its row.
#[derive(Clone, Copy)]
pub(super) struct Look<'a> {
    pub(super) view: &'a ClusterView,
    pub(super) people: &'a People,
    pub(super) style: &'a TimeStyle,
    /// Named with `-M`.
    pub(super) cluster: Option<&'a str>,
}

/// One row: the nodes it stands for, in one partition unless no column depends on it.
#[derive(Clone, Debug)]
pub(super) struct Line<'a> {
    pub(super) partition: Option<usize>,
    pub(super) nodes: Vec<&'a NodeView>,
}

/// The smallest of the values, with `+` if they differ.
fn least(nodes: &[&NodeView], value: impl Fn(&NodeView) -> u64) -> String {
    let first = nodes.first().map_or(0, |n| value(n));
    let values = nodes.iter().map(|n| value(n));
    let (least, differs) = values.fold((first, false), |(l, d), v| (l.min(v), d || v != first));
    if differs {
        format!("{least}+")
    } else {
        least.to_string()
    }
}

/// `min-max`, or the one value there is.
fn span(
    nodes: &[&NodeView],
    value: impl Fn(&NodeView) -> u64,
    show: impl Fn(u64) -> String,
) -> String {
    let values = || nodes.iter().map(|n| value(n));
    match (values().min(), values().max()) {
        (Some(low), Some(high)) if low != high => format!("{}-{}", show(low), show(high)),
        (Some(low), _) => show(low),
        _ => "N/A".to_owned(),
    }
}

/// The distinct values of the nodes, in order.
fn distinct(nodes: &[&NodeView], value: impl Fn(&NodeView) -> String) -> String {
    let mut all: Vec<String> = Vec::new();
    for node in nodes {
        let v = value(node);
        if !all.contains(&v) {
            all.push(v);
        }
    }
    all.join(",")
}

/// CPUs allocated, idle and unavailable.
pub(super) fn cpu_counts(nodes: &[&NodeView]) -> [u32; 4] {
    let mut counts = [0; 4];
    for node in nodes {
        let state = nodes::State::of(node);
        let total = node.config.cpus();
        let out = state.unavailable();
        let other = if out {
            total.saturating_sub(node.alloc_cpus)
        } else {
            total
                .saturating_sub(node.config.usable_cpus())
                .min(total.saturating_sub(node.alloc_cpus))
        };
        counts[0] += node.alloc_cpus;
        counts[1] += total.saturating_sub(node.alloc_cpus + other);
        counts[2] += other;
        counts[3] += total;
    }
    counts
}

/// Nodes allocated, idle, unavailable, and all of them.
pub(super) fn node_counts(nodes: &[&NodeView]) -> [usize; 4] {
    let mut counts = [0, 0, 0, nodes.len()];
    for node in nodes {
        let state = nodes::State::of(node);
        let at = if state.busy || state.completing {
            0
        } else if state.unavailable() {
            2
        } else {
            1
        };
        counts[at] += 1;
    }
    counts
}

pub(super) fn availability(state: PartitionState) -> &'static str {
    match state {
        PartitionState::Up => "up",
        PartitionState::Down => "down",
        PartitionState::Drain => "drain",
        PartitionState::Inactive => "inactive",
    }
}

fn limit(span: purr_core::time::Span) -> String {
    if span.is_unlimited() {
        "infinite".to_owned()
    } else {
        text::short_duration(span.secs())
    }
}

/// `1-infinite`: the node counts a partition takes.
fn job_size(partition: &PartitionConfig) -> String {
    let least = partition.min_nodes.max(1);
    match partition.max_nodes {
        Some(most) if most == least => least.to_string(),
        Some(most) => format!("{least}-{most}"),
        None => format!("{least}-infinite"),
    }
}

pub(super) fn groups(partition: &PartitionConfig, people: &People) -> String {
    if partition.allow_gids.is_empty() {
        return "all".to_owned();
    }
    let names: Vec<_> = partition
        .allow_gids
        .iter()
        .map(|g| people.group(*g))
        .collect();
    names.join(",")
}

pub(super) fn cell(name: &str, line: &Line<'_>, look: &Look<'_>) -> String {
    let view = look.view;
    let partition = line.partition.map(|i| &view.partitions[i]);
    let part = |f: &dyn Fn(&PartitionConfig) -> String| partition.map(f).unwrap_or_default();
    let nodes = &line.nodes[..];
    let first = nodes.first();
    let state = |f: &dyn Fn(nodes::State) -> String| {
        first.map_or_else(|| "n/a".to_owned(), |n| f(nodes::State::in_view(n, view)))
    };
    let reason = first.and_then(|n| n.status.reason.as_ref());
    let names = |value: &dyn Fn(&NodeView) -> &str| {
        let each: Vec<&str> = nodes.iter().map(|n| value(n)).collect();
        text::node_list(&each)
    };
    match name {
        "Partition" => part(&|p| format!("{}{}", p.name, if p.default { "*" } else { "" })),
        "PartitionName" => part(&|p| p.name.clone()),
        "Available" => part(&|p| availability(p.state).to_owned()),
        "Time" => part(&|p| limit(p.max_time)),
        "DefaultTime" => part(&|p| p.default_time.map_or_else(|| "n/a".to_owned(), limit)),
        "OverSubscribe" => part(&|p| if p.exclusive { "EXCLUSIVE" } else { "NO" }.to_owned()),
        "Root" => part(&|p| if p.root_only { "yes" } else { "no" }.to_owned()),
        "Groups" => part(&|p| groups(p, look.people)),
        "AllocNodes" => part(&|_| "all".to_owned()),
        "Size" => part(&job_size),
        "PriorityTier" => part(&|p| p.priority_tier.to_string()),
        "PriorityJobFactor" => part(&|p| p.priority_factor.to_string()),
        "PreemptMode" => part(&|p| p.preempt.name().to_owned()),
        "MaxCPUsPerNode" => "UNLIMITED".to_owned(),
        "Nodes" => nodes.len().to_string(),
        "StateCompact" => state(&|s| s.word(false)),
        "StateLong" => state(&|s| s.word(true)),
        "StateComplete" => state(&|s| s.list().join("+").to_ascii_lowercase()),
        "NodeList" => names(&|n| &n.config.name),
        "NodeHost" => names(&|n| &n.config.hostname),
        "NodeAddr" => names(&|n| &n.config.addr),
        "CPUs" => least(nodes, |n| n.config.cpus().into()),
        "CPUsState" => cpu_counts(nodes).map(|c| c.to_string()).join("/"),
        "NodeAI" => {
            let [a, i, ..] = node_counts(nodes);
            format!("{a}/{i}")
        }
        "NodeAIOT" => node_counts(nodes).map(|c| c.to_string()).join("/"),
        "Memory" => least(nodes, |n| n.config.mem_mb),
        "AllocMem" => least(nodes, |n| n.alloc_mem_mb),
        "FreeMem" => span(nodes, |n| n.free_mem_mb, |v| v.to_string()),
        "CPUsLoad" => {
            let load = |v: u64| format!("{}.{:02}", v / 100, v % 100);
            span(nodes, |n| n.load.into(), load)
        }
        "Gres" => distinct(nodes, |n| {
            Some(nodes::gres(&n.config))
                .filter(|g| !g.is_empty())
                .unwrap_or_else(|| "(null)".into())
        }),
        "GresUsed" => distinct(nodes, nodes::gres_used),
        "Features" | "features_act" => distinct(nodes, |n| {
            Some(n.config.features.join(","))
                .filter(|f| !f.is_empty())
                .unwrap_or_else(|| "(null)".into())
        }),
        "Reason" => reason.map_or_else(|| "none".to_owned(), |r| r.text.clone()),
        "Reservation" => {
            let held = first.and_then(|n| nodes::kept(view, n));
            held.map_or_else(String::new, |r| r.name.clone())
        }
        "User" => reason.map_or_else(
            || "Unknown".to_owned(),
            |r| look.people.user(r.uid).to_string(),
        ),
        "UserLong" => reason.map_or_else(
            || "Unknown".to_owned(),
            |r| format!("{}({})", look.people.user(r.uid), r.uid),
        ),
        "TimeStamp" => {
            reason.map_or_else(|| "Unknown".to_owned(), |r| look.style.show(r.at, view.now))
        }
        "Weight" => least(nodes, |n| n.config.weight.into()),
        "Disk" => least(nodes, |n| n.config.tmp_mb),
        "Sockets" => least(nodes, |n| n.config.sockets.into()),
        "Cores" => least(nodes, |n| n.config.cores_per_socket.into()),
        "Threads" => least(nodes, |n| n.config.threads_per_core.into()),
        "SocketCoreThread" => distinct(nodes, |n| {
            let c = &n.config;
            format!(
                "{}:{}:{}",
                c.sockets, c.cores_per_socket, c.threads_per_core
            )
        }),
        "Version" => env!("CARGO_PKG_VERSION").to_owned(),
        "Cluster" => look.cluster.unwrap_or("N/A").to_owned(),
        "Port" => least(nodes, |n| n.config.port.into()),
        // Reservations and the like, which do not exist here.
        _ => String::new(),
    }
}
