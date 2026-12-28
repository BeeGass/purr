//! The documents of `sinfo --json`, and the object for a partition that `scontrol` shares.

use purr_core::cluster::PartitionConfig;
use purr_core::spec::MemReq;
use purr_core::view::{ClusterView, NodeView};

use super::columns::{COLUMNS, Line, Look, availability, cell, cpu_counts, groups, node_counts};
use super::options::Options;
use super::print::lines;
use crate::facts::People;
use crate::json::{Json, Num};
use crate::table::{self, Layout};
use crate::{limits, nodes, text};

/// The partition object of `sinfo --json` and `scontrol show partition --json`.
pub(crate) fn partition_json(
    j: &mut Json,
    p: &PartitionConfig,
    view: &ClusterView,
    people: &People,
) {
    let members: Vec<&NodeView> = view
        .nodes
        .iter()
        .filter(|n| p.nodes.contains(&n.config.name))
        .collect();
    let cpus: u32 = members.iter().map(|n| n.config.cpus()).sum();
    let number = |m: Option<MemReq>, per_cpu: bool| match m {
        Some(MemReq::PerCpu(v)) if per_cpu => Num::Is(v as i64),
        Some(MemReq::PerNode(v)) if !per_cpu => Num::Is(v as i64),
        _ => Num::Unset,
    };
    let minutes = |s: purr_core::time::Span| {
        if s.is_unlimited() {
            Num::Infinite
        } else {
            Num::Is(s.secs() / 60)
        }
    };
    j.obj("nodes", |j| {
        j.str("allowed_allocation", "");
        j.str("configured", &text::node_list(&p.nodes));
        j.raw("total", members.len());
    });
    j.obj("accounts", |j| {
        j.str("allowed", &p.allow_accounts.join(","));
        j.str("deny", &p.deny_accounts.join(","));
    });
    j.obj("groups", |j| {
        let all = p.allow_gids.is_empty();
        j.str(
            "allowed",
            &if all {
                String::new()
            } else {
                groups(p, people)
            },
        );
    });
    j.obj("qos", |j| {
        j.str("allowed", &p.allow_qos.join(","));
        j.str("deny", &p.deny_qos.join(","));
        j.str("assigned", p.qos.as_deref().unwrap_or(""));
    });
    j.str("alternate", "");
    j.obj("tres", |j| {
        let tres = partition_tres(p, view).listing(true, true);
        j.str(
            "billing_weights",
            &limits::billing_weights(&p.billing_weights),
        );
        j.str("configured", &tres);
    });
    j.str("cluster", "");
    j.arr("select_type", |_| {});
    j.obj("cpus", |j| {
        j.raw("task_binding", 0);
        j.raw("total", cpus);
    });
    // Slurm also shows the raw value, in which the top bit means per CPU.
    let raw = |m: Option<MemReq>| match m {
        Some(MemReq::PerCpu(v)) => i64::MIN | v as i64,
        Some(MemReq::PerNode(v)) => v as i64,
        _ => 0,
    };
    j.obj("defaults", |j| {
        j.raw("memory_per_cpu", raw(p.def_mem));
        j.num("partition_memory_per_cpu", number(p.def_mem, true));
        j.num("partition_memory_per_node", number(p.def_mem, false));
        j.num("time", p.default_time.map_or(Num::Unset, minutes));
        j.str("job", "");
    });
    let grace = if p.sharing.spare {
        p.sharing.grace.secs()
    } else {
        0
    };
    j.raw("grace_time", grace);
    j.obj("maximums", |j| {
        j.num("cpus_per_node", Num::Infinite);
        j.num("cpus_per_socket", Num::Infinite);
        j.raw("memory_per_cpu", raw(p.max_mem));
        j.num("partition_memory_per_cpu", number(p.max_mem, true));
        // No limit per node is reported as a limit of nothing.
        let per_node = match p.max_mem {
            None => Num::Is(0),
            some => number(some, false),
        };
        j.num("partition_memory_per_node", per_node);
        j.num(
            "nodes",
            p.max_nodes.map_or(Num::Infinite, |n| Num::Is(n.into())),
        );
        j.raw("shares", 1);
        j.obj("oversubscribe", |j| {
            j.raw("jobs", 1);
            j.arr("flags", |_| {});
        });
        j.num("time", minutes(p.max_time));
        j.num("over_time_limit", p.over_time.map_or(Num::Unset, minutes));
    });
    j.obj("minimums", |j| j.raw("nodes", p.min_nodes));
    j.str("name", &p.name);
    j.str("node_sets", "");
    j.obj("priority", |j| {
        j.raw("job_factor", p.priority_factor);
        j.raw("tier", p.priority_tier);
    });
    j.obj("timeouts", |j| {
        j.num("resume", Num::Unset);
        j.num("suspend", Num::Unset);
    });
    j.str("topology", "");
    j.obj("partition", |j| {
        j.strs("state", [availability(p.state).to_ascii_uppercase()]);
    });
    j.num("suspend_time", Num::Unset);
}

/// The trackable resources of all nodes of a partition.
pub(crate) fn partition_tres(p: &PartitionConfig, view: &ClusterView) -> crate::facts::Tres {
    let mut total = crate::facts::Tres::default();
    let members = view
        .nodes
        .iter()
        .filter(|n| p.nodes.contains(&n.config.name));
    for node in members {
        let tres = nodes::configured(&node.config);
        total.cpu += tres.cpu;
        total.mem_mb += tres.mem_mb;
        total.node += 1;
        for (name, n) in tres.gres {
            *total.gres.entry(name).or_default() += n;
        }
    }
    total
}

/// `sinfo --json`: one entry for each partition and state, of every cluster asked.
pub(super) fn json(looks: &[Look<'_>], options: &Options, command: &[&str]) -> String {
    let by_state = Options {
        layout: Layout::named("partition,statecomplete", |n| table::by_name(COLUMNS, n)).0,
        per_node: false,
        partitions: options.partitions.clone(),
        nodes: options.nodes.clone(),
        states: options.states.clone(),
        sort: Vec::new(),
        warnings: Vec::new(),
        clusters: None,
        ..*options
    };
    Json::document(|j| {
        j.arr("sinfo", |j| {
            for look in looks {
                for line in lines(look, &by_state)
                    .iter()
                    .filter(|l| !l.nodes.is_empty())
                {
                    j.obj("", |j| entry(j, line, look));
                }
            }
        });
        j.trailer(command, looks.first().map_or("", |l| &l.view.name));
    })
}

fn entry(j: &mut Json, line: &Line<'_>, look: &Look<'_>) {
    let nodes = &line.nodes[..];
    let Some(first) = nodes.first() else { return };
    let range = |j: &mut Json, key: &str, value: &dyn Fn(&NodeView) -> u64| {
        j.obj(key, |j| {
            j.raw("minimum", nodes.iter().map(|n| value(n)).min().unwrap_or(0));
            j.raw("maximum", nodes.iter().map(|n| value(n)).max().unwrap_or(0));
        });
    };
    let text = |name: &str| cell(name, line, look);
    let [alloc, idle, other, total] = cpu_counts(nodes);
    let counts = node_counts(nodes);
    j.raw("port", first.config.port);
    let state = nodes::State::in_view(first, look.view);
    j.obj("node", |j| j.strs("state", state.list()));
    j.obj("nodes", |j| {
        j.raw("allocated", counts[0]);
        j.raw("idle", counts[1]);
        j.raw("other", counts[2]);
        j.raw("total", counts[3]);
        j.strs("hostnames", [""; 0]);
        j.strs("addresses", [""; 0]);
        j.strs("nodes", nodes.iter().map(|n| n.config.name.as_str()));
    });
    j.obj("cpus", |j| {
        j.raw("allocated", alloc);
        j.raw("idle", idle);
        j.raw("other", other);
        j.raw("total", total);
        j.raw(
            "minimum",
            nodes.iter().map(|n| n.config.cpus()).min().unwrap_or(0),
        );
        j.raw(
            "maximum",
            nodes.iter().map(|n| n.config.cpus()).max().unwrap_or(0),
        );
        range(j, "load", &|n| n.load.into());
        j.obj("per_node", |j| j.num("max", Num::Infinite));
    });
    range(j, "sockets", &|n| n.config.sockets.into());
    range(j, "cores", &|n| n.config.cores_per_socket.into());
    range(j, "threads", &|n| n.config.threads_per_core.into());
    range(j, "disk", &|n| n.config.tmp_mb);
    j.obj("memory", |j| {
        j.raw(
            "minimum",
            nodes.iter().map(|n| n.config.mem_mb).min().unwrap_or(0),
        );
        j.raw(
            "maximum",
            nodes.iter().map(|n| n.config.mem_mb).max().unwrap_or(0),
        );
        j.obj("free", |j| {
            j.num("minimum", nodes.iter().map(|n| n.free_mem_mb as i64).min());
            j.num("maximum", nodes.iter().map(|n| n.free_mem_mb as i64).max());
        });
        j.raw(
            "allocated",
            nodes.iter().map(|n| n.alloc_mem_mb).sum::<u64>(),
        );
    });
    range(j, "weight", &|n| n.config.weight.into());
    j.obj("features", |j| {
        let features = first.config.features.join(",");
        j.str("total", &features);
        j.str("active", &features);
    });
    j.obj("gres", |j| {
        j.str("total", &nodes::gres(&first.config));
        j.str("used", &nodes::gres_used(first));
    });
    j.str("cluster", look.cluster.unwrap_or(""));
    j.str("comment", "");
    j.str("extra", "");
    j.obj("reason", |j| {
        let reason = first.status.reason.as_ref();
        j.str("description", reason.map_or("", |r| &r.text));
        j.raw("time", reason.map_or(0, |r| r.at.secs()));
        j.str("user", &reason.map(|_| text("User")).unwrap_or_default());
    });
    let held = nodes::kept(look.view, first).map_or("", |r| r.name.as_str());
    j.str("reservation", held);
    j.obj("resource_spec", |j| {
        j.str("cpus", "");
        j.raw("memory", 0);
    });
    if let Some(p) = line.partition.map(|i| &look.view.partitions[i]) {
        j.obj("partition", |j| {
            partition_json(j, p, look.view, look.people);
        });
    }
}
