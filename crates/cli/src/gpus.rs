//! `purr gpus`: every card, who holds it, and who does not use what they hold.

use std::fmt::Write;
use std::sync::Arc;

use purr_core::ids::Run;
use purr_core::job::{Job, JobState};
use purr_core::msg::{GpuState, Hardware};
use purr_core::time::{Span, Time};
use purr_core::view::{ClusterView, JobFilter, JobsView, NodeView};

use crate::agent;
use crate::args::Args;
use crate::ctl::{Controller, CtlError};
use crate::facts::People;
use crate::json::Json;
use crate::{multi, text};

const OPTIONS: &str = "clusters=M nodelist=w json? help:h version:V";

const HELP: &str = "\
Usage: purr gpus [-M clusters] [-w nodes] [--json]

One block for each GPU: what it does, and each job that holds it or a share of it, with what
the job holds, what it uses now and has used at most, and how busy it keeps its GPUs or for
how long it has left them idle. Guests are jobs that run on what others leave idle.
";

/// A job on a card.
pub(crate) struct Holder {
    pub(crate) run: Run,
    pub(crate) job: String,
    pub(crate) user: Arc<str>,
    pub(crate) name: String,
    since: Time,
    guest: bool,
    /// Its share of the card's memory, in MB.
    holds_mb: u64,
    /// Memory it uses on this card now and at its most, in MB.
    pub(crate) uses: Option<(u64, u64)>,
    /// How busy it keeps its GPUs, for how long it has used none, and whether it is stopped.
    pub(crate) activity: Option<(u8, Span, bool)>,
}

pub(crate) struct Card {
    /// The GPU's registration index can differ from its configured position.
    registration: Option<(Arc<Hardware>, usize)>,
    pub(crate) node: String,
    /// Among the GPUs of its node.
    pub(crate) index: usize,
    model: String,
    pub(crate) state: Option<GpuState>,
    pub(crate) total_mb: u64,
    pub(crate) responding: bool,
    pub(crate) jobs: Vec<Holder>,
}

/// The jobs on the device at position `at` of a node, those who came first on top.
fn holders(
    node: &NodeView,
    at: usize,
    total_mb: u64,
    jobs: &JobsView,
    people: &People,
) -> Vec<Holder> {
    let units = node.config.devices.get(at).map_or(1, |d| d.units.max(1));
    let holder = |job: &Job| {
        let alloc = job.alloc.as_ref()?;
        let nodes = alloc.nodes.iter().filter(|n| n.node == node.node);
        let mine: Vec<_> = nodes
            .flat_map(|n| &n.devices)
            .filter(|d| usize::from(d.device) == at)
            .collect();
        let kind = jobs.names.gres.get(usize::from(mine.first()?.kind.0));
        let share = kind.is_some_and(|k| k != "gpu");
        let held: u32 = mine.iter().map(|d| d.units).sum();
        let run = job.run();
        let report = node.gpus.as_deref();
        let used = report.and_then(|r| r.runs.iter().find(|u| u.run == run));
        let memory = used.and_then(|u| u.memory.iter().find(|m| usize::from(m.device) == at));
        Some(Holder {
            run,
            job: text::job_id(job),
            user: people.user_in(jobs, job.spec.cred.uid),
            name: job.spec.name.clone(),
            since: job.start.unwrap_or_default(),
            guest: alloc.guest,
            holds_mb: if share {
                total_mb * u64::from(held) / u64::from(units)
            } else {
                total_mb
            },
            uses: memory.map(|m| (m.used_mb, m.peak_mb)),
            activity: used.map(|u| (u.busy, u.idle, u.frozen)),
        })
    };
    let mut found: Vec<Holder> = jobs.jobs.iter().filter_map(|j| holder(j)).collect();
    found.sort_by_key(|h| h.since);
    found
}

/// Every card of the nodes wanted.
pub(crate) fn cards(
    cluster: &ClusterView,
    jobs: &JobsView,
    wanted: Option<&[String]>,
    people: &People,
) -> Vec<Card> {
    let mut cards = Vec::new();
    let nodes = cluster.nodes.iter();
    for node in nodes.filter(|n| wanted.is_none_or(|w| crate::glob::any(w, &n.config.name))) {
        let found = node.hardware.as_ref().map_or(&[][..], |h| &h.gpus[..]);
        let devices = node.config.devices.iter().enumerate();
        let gpus = devices.filter(|(_, d)| d.kind == "gpu");
        for (index, (at, device)) in gpus.enumerate() {
            let detected = match &device.file {
                Some(file) => found.iter().position(|g| g.file == *file),
                None => (index < found.len()).then_some(index),
            };
            let registration = node.hardware.clone().zip(detected);
            let detected = detected.and_then(|i| found.get(i));
            let model = device.model.clone();
            let model = model.or_else(|| detected.map(|g| g.model.clone()));
            let report = node.gpus.as_ref();
            let state = report.and_then(|r| r.devices.get(at).copied().flatten());
            let known = detected.map_or(0, |g| g.mem_mb);
            let total_mb = state.map_or(known, |s| s.mem_mb);
            cards.push(Card {
                registration,
                node: node.config.name.clone(),
                index,
                model: model.unwrap_or_default(),
                state,
                total_mb,
                responding: node.responding,
                jobs: holders(node, at, total_mb, jobs, people),
            });
        }
    }
    cards
}

/// `40.0` GB.
fn gb(mb: u64) -> String {
    format!("{:.1}", mb as f64 / 1024.0)
}

/// `3h12m`, as a person would say it.
fn lapse(span: Span) -> String {
    let s = span.secs().max(0);
    match s {
        86_400.. => format!("{}d{}h", s / 86_400, s / 3600 % 24),
        3600.. => format!("{}h{:02}m", s / 3600, s / 60 % 60),
        60.. => format!("{}m", s / 60),
        _ => format!("{s}s"),
    }
}

pub(crate) fn render(cards: &[Card]) -> String {
    if cards.is_empty() {
        return "There are no GPUs here.\n".to_owned();
    }
    let holders = || cards.iter().flat_map(|c| &c.jobs);
    let width = |each: &dyn Fn(&Holder) -> usize| holders().map(each).max().unwrap_or(0);
    let id = width(&|h| h.job.len());
    let user = width(&|h| h.user.len());
    let name = width(&|h| h.name.len());
    let mut out = String::new();
    for card in cards {
        let _ = write!(out, "{} gpu {}", card.node, card.index);
        if !card.model.is_empty() {
            let _ = write!(out, "  {}", card.model);
        }
        match card.state {
            _ if !card.responding => out.push_str("   the node does not answer"),
            Some(s) => {
                let all = u16::from(s.owners) + u16::from(s.guests);
                let _ = write!(out, "   compute {all}%");
                if s.guests > 0 {
                    let _ = write!(out, " (guests {}%)", s.guests);
                }
                let (used, total) = (gb(s.used_mb), gb(s.mem_mb));
                let _ = write!(out, "   memory {used} of {total} GB   {} C", s.temp);
                if s.slowed {
                    out.push_str("   slowed by heat or a power limit");
                }
            }
            // Nothing is measured while no job holds a GPU.
            None if card.jobs.is_empty() => out.push_str("   free"),
            None => out.push_str("   cannot be measured"),
        }
        out.push('\n');
        for h in &card.jobs {
            let uses = match h.uses {
                None => String::new(),
                Some((0, 0)) => "uses 0".to_owned(),
                Some((used, peak)) if gb(peak) == gb(used) => format!("uses {}", gb(used)),
                Some((used, peak)) => format!("uses {}, at most {}", gb(used), gb(peak)),
            };
            let activity = match h.activity {
                Some((0, idle, false)) if idle.secs() >= 60 => format!("idle for {}", lapse(idle)),
                Some((busy, ..)) => format!("busy {busy}%"),
                None => String::new(),
            };
            let mut notes = Vec::new();
            if h.guest {
                notes.push("guest");
            }
            if h.activity.is_some_and(|a| a.2) {
                notes.push("stopped while others compute");
            }
            let line = format!(
                "  {:<id$}  {:<user$}  {:<name$}  holds {:>5} GB   {uses:<22}  {activity:<16} {}",
                h.job,
                h.user,
                h.name,
                gb(h.holds_mb),
                notes.join(", ")
            );
            out.push_str(&text::safe(line.trim_end()));
            out.push('\n');
        }
    }
    out
}

/// Registration evidence only. Jobs recheck active port state before binding.
fn locality(j: &mut Json, card: &Card) {
    let Some((hardware, index)) = &card.registration else {
        return;
    };
    let Some(gpu) = hardware.gpus.get(*index) else {
        return;
    };
    let io = &hardware.io_topology;
    let Some(place) = io.gpus.get(&gpu.file) else {
        return;
    };
    j.obj("affinity", |j| {
        j.str("source", "registration");
        j.str("file", &gpu.file);
        if let Some(numa) = place.numa {
            j.raw("numa_node", numa);
        }
        if let Some(root) = &place.root {
            j.str("pci_root", root);
        }
        if !place.path.is_empty() {
            j.strs("pci_path", &place.path);
        }
        if let Some(switches) = &place.switches {
            j.strs("switch_upstream_ports", switches);
        }
        j.raw("observed_rdma_ports", io.ports.len());
        if let Some(port) = io.nearest(&[gpu.file.as_str()], &gpu.cores, |_| true) {
            let route = place.distance(&port.endpoint);
            j.obj("nearest_hca", |j| {
                j.str("id", &port.id());
                j.str("transport", port.transport.name());
                j.str("basis", if route.known() { "gpu" } else { "cpu" });
                if let Some(numa) = port.endpoint.numa {
                    j.raw("numa_node", numa);
                }
                if let Some(pci) = port.endpoint.path.last() {
                    j.str("pci_address", pci);
                }
                if let Some(same) = route.same_numa {
                    j.raw("same_numa", same);
                }
                if let Some(host) = route.via_host {
                    j.raw("via_host", host);
                }
                if let Some(edges) = route.edges {
                    j.raw("pci_edges", edges);
                }
                if let Some(count) = route.switches {
                    j.raw("pcie_switches", count);
                }
            });
        }
    });
}

fn json(j: &mut Json, cards: &[Card], cluster: &str) {
    for card in cards {
        j.obj("", |j| {
            j.str("cluster", cluster);
            j.str("node", &card.node);
            j.raw("index", card.index);
            j.str("model", &card.model);
            j.raw("responding", card.responding);
            j.raw("measured", card.state.is_some());
            j.raw("memory_total_mb", card.total_mb);
            locality(j, card);
            if let Some(s) = card.state {
                j.raw("memory_used_mb", s.used_mb);
                j.raw("compute_percent", u16::from(s.owners) + u16::from(s.guests));
                j.raw("guest_percent", s.guests);
                j.raw("temperature_c", s.temp);
                j.raw("slowed", s.slowed);
                if s.clock_mhz != 0 {
                    j.raw("clock_mhz", s.clock_mhz);
                }
            }
            j.arr("jobs", |j| {
                for h in &card.jobs {
                    j.obj("", |j| {
                        j.str("job_id", &h.job);
                        j.str("user", &h.user);
                        j.str("name", &h.name);
                        j.raw("guest", h.guest);
                        j.raw("holds_mb", h.holds_mb);
                        if let Some((used, peak)) = h.uses {
                            j.raw("uses_mb", used);
                            j.raw("peak_mb", peak);
                        }
                        if let Some((busy, idle, stopped)) = h.activity {
                            j.raw("busy_percent", busy);
                            j.raw("idle_seconds", idle.secs());
                            j.raw("stopped", stopped);
                        }
                    });
                }
            });
        });
    }
}

fn ask(controller: &mut Controller) -> Result<(ClusterView, JobsView), CtlError> {
    let cluster = controller.cluster()?;
    let filter = JobFilter {
        states: vec![JobState::Running, JobState::Suspended],
        ..JobFilter::default()
    };
    Ok((cluster, controller.jobs(filter)?))
}

/// Runs the command and returns its exit status.
#[must_use]
pub fn run(args: Vec<String>) -> i32 {
    let args = match Args::command("purr gpus", OPTIONS, HELP, args, &[]) {
        Ok(args) => args,
        Err(stop) => return stop.report(),
    };
    if args.has("json") {
        agent::as_slurm();
    }
    let list = args.get("clusters").map(str::to_owned);
    let list = multi::list(list, &|name| std::env::var(name).ok());
    let targets = match multi::targets("purr gpus", list.as_deref()) {
        Ok(targets) => targets,
        Err(status) => return status,
    };
    let wanted = match args.get("nodelist").map(crate::glob::nodes).transpose() {
        Ok(names) => names,
        Err(why) => {
            crate::complain!("purr gpus", "{why}");
            return 1;
        }
    };
    let people = People::default();
    let complain = |t: &_, why: &_| multi::unreachable("purr gpus", t, why);
    let (heard, status) = multi::ask_all(&targets, ask, complain);
    let found: Vec<_> = heard
        .into_iter()
        .map(|(target, (cluster, jobs))| {
            let cards = cards(&cluster, &jobs, wanted.as_deref(), &people);
            (target, cluster.name, cards)
        })
        .collect();
    let compact = agent::on() && !args.has("json");
    let out = if args.has("json") || compact {
        Json::shaped(compact, |j| {
            j.arr("gpus", |j| {
                for (_, cluster, cards) in &found {
                    json(j, cards, cluster);
                }
            });
        })
    } else {
        let parts: Vec<_> = found.iter().map(|(t, _, c)| (*t, render(c))).collect();
        multi::combine(&parts, list.is_some(), None)
    };
    crate::emit(&out);
    status
}

#[cfg(test)]
mod tests;
