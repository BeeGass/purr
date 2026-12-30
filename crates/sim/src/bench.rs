//! Timing the scheduler on a full machine with a long queue: what a submission costs, what
//! the pass that follows it costs, and what a pass over the whole queue costs.

use std::sync::Arc;
use std::time::{Duration, Instant};

use purr_core::bits::BitSet;
use purr_core::cluster::{NodeConfig, Params, PartitionConfig, SelectBy};
use purr_core::ids::{GresIdx, JobId, NodeIdx, PartIdx};
use purr_core::job::{Alloc, NodeAlloc};
use purr_core::reserve::Period;
use purr_core::sched::{Holder, NodeInput, Scheduler};
use purr_core::spec::{MemReq, Resources};
use purr_core::time::{Span, Time};
use purr_sim::rng::Rng;

const CORES: u16 = 16;
const MEM_MB: u64 = 64 * 1024;
/// Jobs that fill each node.
const FILLERS: u32 = 4;
/// Single submissions timed after the queue is full.
const SUBMISSIONS: u32 = 200;
/// Waiting jobs are numbered from here.
const FIRST_WAITING: u32 = 10_000_000;

/// What the waiting jobs ask for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Width {
    /// Some cores of one node.
    One,
    /// Some cores on each of 2 to 16 nodes.
    Some,
    /// A task for every hardware thread of 2 to 16 nodes, as programs that use MPI often do.
    Whole,
}

/// One situation to time.
#[derive(Clone, Copy)]
struct Scenario {
    nodes: u32,
    pending: u32,
    /// Every job asks for something of its own, with a limit of its own.
    distinct: bool,
    width: Width,
    /// Cores of each node that the running jobs leave free.
    spare: u16,
    /// Of so many nodes one is out of service; none if zero.
    away: u32,
    /// All nodes are kept for a maintenance that begins after so many minutes.
    maintenance: Option<i64>,
}

struct Timing {
    queued: u32,
    setup: Duration,
    first_pass: Duration,
    full_pass: Duration,
    submit: Duration,
    continued: Duration,
    rss_mb: u64,
}

fn gres(_: &str) -> Option<GresIdx> {
    None
}

fn node_name(_: &str) -> Option<NodeIdx> {
    None
}

/// A cluster with every core of every node taken by running jobs that end at various times.
fn full_machine(sc: Scenario, rng: &mut Rng) -> Scheduler {
    let nodes = sc.nodes;
    let inputs: Vec<NodeInput> = (0..nodes)
        .map(|i| NodeInput {
            cfg: Some(Arc::new(NodeConfig::simple(
                &format!("n{i}"),
                CORES,
                2,
                MEM_MB,
            ))),
            caches: Vec::new(),
            usable: sc.away == 0 || i % sc.away != sc.away - 1,
        })
        .collect();
    let names = (0..nodes).map(|i| format!("n{i}")).collect();
    let part = PartitionConfig::simple("all", names);
    let members: Vec<NodeIdx> = (0..nodes).map(NodeIdx).collect();
    let depth = Params::default().reserve_depth;
    let mut s = Scheduler::new(
        &inputs,
        &[Some((part, members.clone()))],
        SelectBy::Core,
        true,
        depth,
        &gres,
        Time(0),
    );
    if let Some(minutes) = sc.maintenance {
        let from = Time(0) + Span::from_mins(minutes);
        let period = Period {
            from,
            until: from + Span::from_mins(240),
            every: None,
        };
        s.set_reservations(vec![Holder {
            name: "maintenance".into(),
            period,
            nodes: members.into(),
            maintenance: true,
            anywhere: false,
            licenses: Vec::new(),
            core_cnt: Vec::new(),
        }]);
    }
    let each = u32::from(CORES.saturating_sub(sc.spare)) / FILLERS;
    for n in 0..nodes {
        for f in 0..FILLERS {
            let cores: BitSet = (f * each..(f + 1) * each).map(|c| c as usize).collect();
            let alloc = Alloc {
                nodes: vec![NodeAlloc {
                    application: None,
                    node: NodeIdx(n),
                    cpus: each * 2,
                    cores,
                    mem_mb: 14_000,
                    tasks: 1,
                    devices: Vec::new(),
                    counts: Vec::new(),
                }],
                ..Alloc::default()
            };
            let until = Time(rng.range(1, 3600) * 1000);
            s.hold(JobId(1 + n * FILLERS + f), &alloc, Time(0), until, None);
        }
    }
    s
}

/// The `i`-th waiting job's request and limit.
fn request(i: u32, sc: Scenario, rng: &mut Rng) -> (Resources, Span) {
    let (cpus, mem, limit) = if sc.distinct {
        (
            1 + rng.below(16) as u32,
            1000 + rng.below(8000),
            600 + rng.range(0, 86_400),
        )
    } else {
        (1 << (i % 4), 1024 << (2 * (i / 4 % 2)), 3600)
    };
    let nodes = match sc.width {
        Width::One => 1,
        Width::Some | Width::Whole => (2 << rng.below(4)).min(sc.nodes),
    };
    let (tasks, cpus) = match sc.width {
        Width::One | Width::Some => (nodes, cpus),
        Width::Whole => (nodes * u32::from(CORES) * 2, 1),
    };
    let res = Resources {
        min_nodes: nodes,
        max_nodes: Some(nodes),
        ntasks: Some(tasks),
        cpus_per_task: Some(cpus),
        mem: Some(MemReq::PerNode(mem)),
        ..Resources::default()
    };
    (res, Span(limit * 1000))
}

fn enqueue(s: &mut Scheduler, id: u32, res: &Resources, limit: Span) {
    s.enqueue(
        JobId(id),
        1,
        &[PartIdx(0)],
        res,
        limit,
        false,
        None,
        Time(0),
        &gres,
        &node_name,
    );
}

fn pass(s: &mut Scheduler, now: i64) -> Duration {
    let (mut starts, mut waiting) = (Vec::new(), Vec::new());
    let begun = Instant::now();
    s.run(Time(now), usize::MAX, &mut starts, &mut waiting);
    begun.elapsed()
}

/// Resident memory of this process in MB.
fn rss_mb() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let line = status.lines().find_map(|l| l.strip_prefix("VmRSS:"));
    line.and_then(|l| l.split_whitespace().next()?.parse::<u64>().ok())
        .map_or(0, |kb| kb / 1024)
}

fn measure(sc: Scenario, cap: Duration) -> Timing {
    let rng = &mut Rng::new(u64::from(sc.nodes) << 32 | u64::from(sc.pending));
    let mut s = full_machine(sc, rng);
    let before = rss_mb();
    let begun = Instant::now();
    let mut queued = 0;
    while queued < sc.pending && (queued % 64 != 0 || begun.elapsed() < cap) {
        let (res, limit) = request(queued, sc, rng);
        enqueue(&mut s, FIRST_WAITING + queued, &res, limit);
        queued += 1;
    }
    let setup = begun.elapsed();
    let first_pass = pass(&mut s, 1);
    let rss_mb = rss_mb().saturating_sub(before);

    // A job ends: the whole queue is looked at again.
    let mut full: Vec<Duration> = (0..3)
        .map(|k| {
            s.free_node(JobId(1 + k), NodeIdx(k / FILLERS), Time(2));
            pass(&mut s, 2)
        })
        .collect();
    full.sort_unstable();

    // A job is submitted: the last pass continues.
    let (mut submit, mut continued) = (Duration::ZERO, Duration::ZERO);
    for i in 0..SUBMISSIONS {
        let (res, limit) = request(queued + i, sc, rng);
        let begun = Instant::now();
        enqueue(&mut s, FIRST_WAITING + queued + i, &res, limit);
        submit += begun.elapsed();
        continued += pass(&mut s, 2);
    }
    Timing {
        queued,
        setup,
        first_pass,
        full_pass: full[1],
        submit: submit / SUBMISSIONS,
        continued: continued / SUBMISSIONS,
        rss_mb,
    }
}

fn list(text: &str) -> Result<Vec<u32>, String> {
    text.split(',')
        .map(|n| n.parse().map_err(|e| format!("{n}: {e}")))
        .collect()
}

pub(crate) fn run(args: &[String]) -> Result<bool, String> {
    let mut nodes = vec![1, 100, 1000, 10_000];
    let mut pending = vec![100, 10_000, 100_000];
    let mut cap = Duration::from_secs(20);
    let (mut spare, mut away, mut maintenance) = (0, 0, None);
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut value = || args.next().cloned().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "--nodes" => nodes = list(&value()?)?,
            "--pending" => pending = list(&value()?)?,
            "--spare-cores" => {
                let cores = value()?;
                spare = cores.parse().map_err(|e| format!("--spare-cores: {e}"))?;
            }
            "--one-away-in" => {
                let nodes = value()?;
                away = nodes.parse().map_err(|e| format!("--one-away-in: {e}"))?;
            }
            "--maintenance-in" => {
                let minutes = value()?.parse();
                maintenance = Some(minutes.map_err(|e| format!("--maintenance-in: {e}"))?);
            }
            "--cap" => {
                let secs = value()?.parse().map_err(|e| format!("--cap: {e}"))?;
                cap = Duration::from_secs(secs);
            }
            other => return Err(format!("unknown option {other}")),
        }
    }
    println!(
        "{:>6}{:>8}{:>8}{:>6}{:>10}{:>11}{:>11}{:>11}{:>12}{:>9}",
        "nodes",
        "queued",
        "shapes",
        "width",
        "setup s",
        "submit us",
        "cont. us",
        "full ms",
        "first ms",
        "MB"
    );
    for &n in &nodes {
        for &p in &pending {
            for distinct in [false, true] {
                for width in [Width::One, Width::Some, Width::Whole] {
                    if width != Width::One && n < 2 {
                        continue;
                    }
                    let sc = Scenario {
                        nodes: n,
                        pending: p,
                        distinct,
                        width,
                        spare,
                        away,
                        maintenance,
                    };
                    let t = measure(sc, cap);
                    println!(
                        "{:>6}{:>8}{:>8}{:>6}{:>10.3}{:>11.1}{:>11.1}{:>11.3}{:>12.3}{:>9}",
                        n,
                        t.queued,
                        if distinct { "many" } else { "few" },
                        match width {
                            Width::One => "1",
                            Width::Some => "2-16",
                            Width::Whole => "full",
                        },
                        t.setup.as_secs_f64(),
                        t.submit.as_secs_f64() * 1e6,
                        t.continued.as_secs_f64() * 1e6,
                        t.full_pass.as_secs_f64() * 1e3,
                        t.first_pass.as_secs_f64() * 1e3,
                        t.rss_mb,
                    );
                }
            }
        }
    }
    Ok(true)
}
