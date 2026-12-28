//! What another configuration would have done with a job history. Each job is submitted to
//! the controller's state machine when it became eligible, runs as long as it really ran,
//! and the starts are compared. Unlike the replay, this is the whole controller: partitions,
//! priorities and limits act as they are configured.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};
use std::fmt::Write as _;
use std::path::Path;

use purr_core::cluster::{ClusterConfig, NodeConfig};
use purr_core::event::Event;
use purr_core::ids::{ConnId, JobId, NodeIdx, Run};
use purr_core::job::{Alloc, NodeEnd};
use purr_core::machine::{Caller, Core, Effect, Input};
use purr_core::msg::{
    CtlMsg, Hardware, JobSel, NodeHello, NodeMsg, Reply, Report, Request, SignalScope,
};
use purr_core::spec::{Cred, GresReq, JobKind, JobSpec, MemReq, Per, Resources};
use purr_core::state::State;
use purr_core::time::{Span, Time};

use crate::replay::sacct::{self, NO_LIMIT};
use crate::replay::{Job, Workload};

mod timeline;

/// How the history is played.
#[derive(Clone, Copy, Debug, Default)]
// EXHAUSTIVE-CLOSED-DOMAIN: workspace-internal config struct constructed via struct literals
pub struct Options {
    /// A job that was cancelled while waiting and that starts earlier runs until then,
    /// rather than ending at once.
    pub hold_cancelled: bool,
    /// How many of the biggest winners and losers to name.
    pub movers: usize,
}

/// Cores (as hardware threads), memory in MB and GPUs.
#[derive(Clone, Copy, Debug, Default)]
struct Amounts {
    cpus: f64,
    mem_mb: f64,
    gpus: f64,
}

/// What one configuration did with the history.
struct Played {
    name: String,
    /// When each job started, in seconds.
    starts: Vec<Option<i64>>,
    /// What each started job held, on all its nodes together.
    held: Vec<Amounts>,
    /// Jobs turned away at submission, by reason.
    refused: BTreeMap<String, u64>,
    refused_jobs: BTreeSet<usize>,
    total: Amounts,
}

fn totals(cfg: &ClusterConfig) -> Amounts {
    let mut total = Amounts::default();
    for n in &cfg.nodes {
        total.cpus += f64::from(n.cpus());
        total.mem_mb += n.mem_mb as f64;
        total.gpus += n.devices.iter().filter(|d| d.kind == "gpu").count() as f64;
    }
    total
}

/// What the job asked for, as far as the history says it, for the row of what happened.
fn asked(job: &Job, cfg: &ClusterConfig) -> Amounts {
    let threads = cfg
        .nodes
        .first()
        .map_or(1, |n| u32::from(n.threads_per_core.max(1)));
    let units = (cfg.nodes.iter().flat_map(|n| &n.devices))
        .find(|d| d.kind == "gpu")
        .map_or(1, |d| d.units.max(1));
    let nodes = f64::from(job.nodes);
    Amounts {
        cpus: nodes * f64::from(job.cpus.div_ceil(threads) * threads),
        mem_mb: nodes * job.mem_mb as f64,
        gpus: nodes * (f64::from(job.gpus) + f64::from(job.shards) / f64::from(units)),
    }
}

fn granted(alloc: &Alloc, cfg: &ClusterConfig) -> Amounts {
    let mut sum = Amounts::default();
    for n in &alloc.nodes {
        sum.cpus += f64::from(n.cpus);
        sum.mem_mb += n.mem_mb as f64;
        let devices = cfg.nodes.get(n.node.idx()).map(|c| &c.devices);
        for d in &n.devices {
            if let Some(device) = devices.and_then(|c| c.get(usize::from(d.device)))
                && device.kind == "gpu"
            {
                sum.gpus += f64::from(d.units) / f64::from(device.units.max(1));
            }
        }
    }
    sum
}

/// The request as the history describes it.
fn spec(job: &Job, cfg: &ClusterConfig) -> JobSpec {
    // A partition the configuration does not have leaves the job to the default one.
    let known = cfg.partitions.iter().any(|p| p.name == job.partition);
    let gres = [("gpu", job.gpus), ("shard", job.shards)]
        .into_iter()
        .filter(|(_, count)| *count > 0)
        .map(|(kind, count)| GresReq {
            kind: kind.into(),
            model: None,
            count,
            per: Per::Node,
        })
        .collect();
    JobSpec {
        kind: JobKind::Batch,
        name: job.id.clone(),
        partitions: known.then(|| job.partition.clone()).into_iter().collect(),
        res: Resources {
            min_nodes: job.nodes,
            max_nodes: Some(job.nodes),
            ntasks: Some(job.nodes),
            cpus_per_task: Some(job.cpus),
            mem: Some(MemReq::PerNode(job.mem_mb)),
            gres,
            ..Resources::default()
        },
        limit: (job.limit < NO_LIMIT).then(|| Span(job.limit * 1000)),
        requeue: Some(false),
        ..JobSpec::default()
    }
}

/// What can happen next.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Next {
    /// A run is over on a node.
    Exit(NodeIdx, Run),
    /// A job becomes eligible.
    Submit(usize),
    /// A waiting job is cancelled.
    Cancel(usize),
}

struct World<'a> {
    cfg: &'a ClusterConfig,
    work: &'a Workload,
    options: Options,
    core: Core,
    /// Events by time in ms.
    agenda: BinaryHeap<Reverse<(i64, Next)>>,
    /// Runs going on, and how they will end.
    running: BTreeMap<(NodeIdx, Run), NodeEnd>,
    /// The history's job behind each controller job.
    index: BTreeMap<JobId, usize>,
    ids: Vec<Option<JobId>>,
    played: Played,
}

/// Connections of nodes come first, then one for each job.
fn node_conn(node: usize) -> ConnId {
    ConnId(1 + node as u64)
}

impl World<'_> {
    fn job_conn(&self, job: usize) -> ConnId {
        ConnId(1 + (self.cfg.nodes.len() + job) as u64)
    }

    fn join(&mut self, at: Time) {
        for (i, node) in self.cfg.nodes.iter().enumerate() {
            let hello = NodeHello {
                name: node.name.clone(),
                version: String::new(),
                epoch: [0; 16],
                hardware: hardware(node, at),
                running: Vec::new(),
                finished: Vec::new(),
            };
            let conn = node_conn(i);
            self.core.handle(
                at,
                Input::Hello {
                    conn,
                    hello: Box::new(hello),
                },
            );
        }
    }

    /// Hands one event to the controller.
    fn happen(&mut self, at: i64, next: Next) {
        let caller = Caller::from(Cred::default());
        match next {
            Next::Submit(j) => {
                let request = Request::Submit(Box::new(spec(&self.work.jobs[j], self.cfg)));
                let conn = self.job_conn(j);
                self.core.handle(
                    Time(at),
                    Input::Request {
                        conn,
                        caller,
                        request,
                    },
                );
            }
            Next::Cancel(j) => {
                let Some(id) = self.ids[j].filter(|_| self.played.starts[j].is_none()) else {
                    return;
                };
                let request = Request::Cancel {
                    jobs: vec![JobSel::job(id)],
                    signal: None,
                    scope: SignalScope::Full,
                };
                let conn = self.job_conn(j);
                self.core.handle(
                    Time(at),
                    Input::Request {
                        conn,
                        caller,
                        request,
                    },
                );
            }
            Next::Exit(node, run) => {
                // An exit that was ordered earlier has already been reported.
                let Some(end) = self.running.remove(&(node, run)) else {
                    return;
                };
                let report = Report {
                    run,
                    end,
                    ..Report::default()
                };
                let msg = NodeMsg::Report(Box::new(report));
                let conn = node_conn(node.idx());
                self.core.handle(Time(at), Input::Node { conn, node, msg });
            }
        }
    }

    /// Takes over what the controller decided.
    fn absorb(&mut self, at: i64) -> Result<(), String> {
        let out = self.core.take();
        if let Some(e) = out.fatal {
            return Err(format!("the controller contradicted itself: {e}"));
        }
        for event in out.events {
            if let Event::Started { run, alloc, .. } = event
                && let Some(&j) = self.index.get(&run.job)
            {
                self.played.starts[j] = Some(at.div_euclid(1000));
                self.played.held[j] = granted(&alloc, self.cfg);
            }
        }
        for effect in out.effects {
            match effect {
                Effect::Reply(conn, reply) => {
                    let first_job = 1 + self.cfg.nodes.len() as u64;
                    let Some(j) = conn.0.checked_sub(first_job).map(|j| j as usize) else {
                        continue;
                    };
                    match reply {
                        Reply::Submitted { job, .. } => {
                            self.index.insert(job, j);
                            self.ids[j] = Some(job);
                        }
                        Reply::Refused(e) if self.ids[j].is_none() => {
                            let why = e.detail.unwrap_or_else(|| format!("{:?}", e.code));
                            *self.played.refused.entry(why).or_insert(0) += 1;
                            self.played.refused_jobs.insert(j);
                        }
                        Reply::Refused(_)
                        | Reply::Estimate { .. }
                        | Reply::Reserved(_)
                        | Reply::Failed(_)
                        | Reply::Event(_)
                        | Reply::Accounted(_)
                        | Reply::Undone { .. }
                        | Reply::Service(_)
                        | Reply::Sweep(_)
                        | Reply::Dispatch(_)
                        | Reply::Federation(_)
                        | Reply::Artifact(_, _)
                        | Reply::TriggerSet(_) => {}
                    }
                }
                Effect::Launch { node, info, .. } => self.launch(at, node, info.run),
                Effect::ToNode(node, CtlMsg::End { run, .. }) => {
                    self.agenda.push(Reverse((at, Next::Exit(node, run))));
                }
                Effect::Accept(_, _)
                | Effect::Refuse(_, _)
                | Effect::ToNode(_, _)
                | Effect::History(_)
                | Effect::Prolog(_)
                | Effect::Epilog(_)
                | Effect::Log(_)
                | Effect::Trigger(_)
                | Effect::NodeHistory(_) => {}
            }
        }
        Ok(())
    }

    fn launch(&mut self, at: i64, node: NodeIdx, run: Run) {
        let Some(&j) = self.index.get(&run.job) else {
            return;
        };
        let job = &self.work.jobs[j];
        let runtime = match job.withdrawn {
            Some(until) if self.options.hold_cancelled => {
                (until - at.div_euclid(1000)).clamp(0, job.limit)
            }
            Some(_) => 0,
            None => job.runtime,
        };
        let end = if job.capped {
            NodeEnd::TimeLimit
        } else {
            NodeEnd::Ended
        };
        self.running.insert((node, run), end);
        self.agenda
            .push(Reverse((at + runtime * 1000, Next::Exit(node, run))));
    }

    fn run(&mut self) -> Result<(), String> {
        let mut now = i64::MIN;
        loop {
            // Timers of the controller fire between events, but do not keep it going.
            let Some(&Reverse((at, _))) = self.agenda.peek() else {
                return Ok(());
            };
            let timer = self.core.next_deadline().map(|t| t.0.max(now + 1));
            now = at.max(now).min(timer.unwrap_or(i64::MAX));
            while let Some(&Reverse((at, next))) = self.agenda.peek()
                && at <= now
            {
                self.agenda.pop();
                self.happen(now, next);
                // Each is absorbed before the next, so that a reply is known when needed.
                self.absorb(now)?;
            }
            self.core.settle(Time(now));
            self.absorb(now)?;
        }
    }
}

fn hardware(node: &NodeConfig, booted: Time) -> Hardware {
    Hardware {
        sockets: node.sockets,
        cores_per_socket: node.cores_per_socket,
        threads_per_core: node.threads_per_core,
        mem_mb: node.mem_mb,
        tmp_mb: node.tmp_mb,
        booted,
        ..Hardware::default()
    }
}

fn play(
    name: &str,
    cfg: &ClusterConfig,
    work: &Workload,
    options: Options,
) -> Result<Played, String> {
    let jobs = &work.jobs;
    let first = jobs.iter().map(|j| j.eligible).min().unwrap_or(0) * 1000;
    let mut agenda = BinaryHeap::new();
    for (j, job) in jobs.iter().enumerate() {
        agenda.push(Reverse((job.eligible * 1000, Next::Submit(j))));
        if let Some(at) = job.withdrawn {
            // Not before it was submitted.
            agenda.push(Reverse((at.max(job.eligible) * 1000 + 1, Next::Cancel(j))));
        }
    }
    let mut world = World {
        cfg,
        work,
        options,
        core: Core::new(cfg.clone(), State::default(), Time(first)),
        agenda,
        running: BTreeMap::new(),
        index: BTreeMap::new(),
        ids: vec![None; jobs.len()],
        played: Played {
            name: name.to_owned(),
            starts: vec![None; jobs.len()],
            held: vec![Amounts::default(); jobs.len()],
            refused: BTreeMap::new(),
            refused_jobs: BTreeSet::new(),
            total: totals(cfg),
        },
    };
    world.join(Time(first));
    world.core.settle(Time(first));
    world.absorb(first)?;
    world.run()?;
    Ok(world.played)
}

/// The value at the given share of a sorted list; zero for an empty one.
#[must_use]
pub fn quantile(sorted: &[i64], q: f64) -> i64 {
    let rank = (q * sorted.len() as f64).ceil() as usize;
    sorted
        .get(rank.clamp(1, sorted.len().max(1)) - 1)
        .copied()
        .unwrap_or(0)
}

/// One line of the table, the name padded to `width`.
fn summary(out: &mut String, work: &Workload, played: &Played, width: usize) {
    let (mut waits, mut at_once, mut never) = (Vec::new(), 0, 0);
    let (mut used, mut first, mut last) = (Amounts::default(), i64::MAX, i64::MIN);
    for (i, job) in work.jobs.iter().enumerate() {
        first = first.min(job.eligible);
        let Some(start) = played.starts[i] else {
            never += u64::from(job.withdrawn.is_none() && !played.refused_jobs.contains(&i));
            continue;
        };
        if job.withdrawn.is_some() {
            continue;
        }
        let wait = (start - job.eligible).max(0);
        at_once += u64::from(wait < 1);
        waits.push(wait);
        let seconds = job.runtime as f64;
        used.cpus += played.held[i].cpus * seconds;
        used.mem_mb += played.held[i].mem_mb * seconds;
        used.gpus += played.held[i].gpus * seconds;
        last = last.max(start + job.runtime);
    }
    waits.sort_unstable();
    // Nothing may have run at all.
    let span = last.saturating_sub(first).max(1) as f64;
    let share = |used: f64, total: f64| {
        if total > 0.0 {
            100.0 * used / total / span
        } else {
            0.0
        }
    };
    let _ = writeln!(
        out,
        "{:<width$}{:>8}{:>8}{:>7}{:>8}{:>10}{:>10}{:>10}{:>7.1}{:>7.1}{:>7.1}",
        played.name,
        waits.len(),
        played.refused_jobs.len(),
        never,
        at_once,
        quantile(&waits, 0.5),
        quantile(&waits, 0.95),
        waits.last().copied().unwrap_or(0),
        share(used.cpus, played.total.cpus),
        share(used.mem_mb, played.total.mem_mb),
        share(used.gpus, played.total.gpus),
    );
}

/// The jobs whose start moved most from `base` to `other`.
fn movers(out: &mut String, work: &Workload, base: &Played, other: &Played, count: usize) {
    let mut moved: Vec<(i64, usize)> = (0..work.jobs.len())
        .filter(|i| work.jobs[*i].withdrawn.is_none())
        .filter_map(|i| Some((other.starts[i]? - base.starts[i]?, i)))
        .filter(|m| m.0 != 0)
        .collect();
    moved.sort_unstable();
    let winners = moved.iter().take(count).take_while(|m| m.0 < 0);
    let losers = moved.iter().rev().take(count).take_while(|m| m.0 > 0);
    let _ = writeln!(
        out,
        "\nbiggest changes from \"{}\" to \"{}\" ({} jobs start earlier, {} later)",
        base.name,
        other.name,
        moved.iter().filter(|m| m.0 < 0).count(),
        moved.iter().filter(|m| m.0 > 0).count(),
    );
    let _ = writeln!(
        out,
        "{:<14}{:>10}{:>10}{:>7}{:>6}{:>9}{:>6}{:>10}{:>10}",
        "job", "waits s", "change s", "nodes", "cpus", "mem MB", "gpus", "limit s", "ran s"
    );
    for &(change, i) in winners.chain(losers) {
        let job = &work.jobs[i];
        let waits = other.starts[i].map_or(0, |s| s - job.eligible);
        let _ = writeln!(
            out,
            "{:<14}{waits:>10}{change:>+10}{:>7}{:>6}{:>9}{:>6}{:>10}{:>10}",
            job.id, job.nodes, job.cpus, job.mem_mb, job.gpus, job.limit, job.runtime
        );
    }
}

/// What `purr replay` and `purr-sim whatif` take.
const ARGUMENTS: &str = "[options] HISTORY CONFIG [CONFIG]";

/// The ends of the paths, as many names as it takes to tell them apart.
fn short(paths: &[String]) -> Vec<String> {
    let end = |path: &String, names: usize| {
        let mut parts: Vec<&str> = path.rsplit('/').take(names).collect();
        parts.reverse();
        parts.join("/")
    };
    let most = paths
        .iter()
        .map(|p| p.split('/').count())
        .max()
        .unwrap_or(1);
    let ends = |names| paths.iter().map(|p| end(p, names)).collect::<Vec<_>>();
    let apart = |names: &usize| {
        let ends = ends(*names);
        ends.iter().collect::<BTreeSet<_>>().len() == ends.len()
    };
    ends((1..=most).find(apart).unwrap_or(most))
}

/// What `--help` prints after the first line.
const HELP: &str = "
  --events DIR CONFIG [CONFIG]   compare dispatches from archived controller events
  --events DIR --continuous CONFIG [CONFIG]
                      replay admitted jobs through the retained interval with fixed runtimes

What another configuration would have done with the jobs of the past: each is submitted when it
became eligible and runs as long as it really did. HISTORY is what sacct prints, or - for
standard input. It may come from Slurm:

  SLURM_TIME_FORMAT=%s sacct -a -X -P -S 2026-11-01 -E 2026-12-01 \\
    -o JobIDRaw,Partition,Submit,Eligible,Start,End,ElapsedRaw,TimelimitRaw,ReqTRES,State > jobs
  purr replay jobs /etc/slurm/slurm.conf new/slurm.conf

  --columns 'A|B|C'   names of the columns, if HISTORY has no line with them
  --list N            name so many of the jobs that gain and lose most (10)
  --hold-cancelled    a job that was cancelled while it waited, and that would have started
                      before, runs until then; otherwise it takes no time

Dependencies, constraints and the limits of users are not in the history, so the answer is
without them.
";

// GUARDRAIL-ALLOW(DESIGN-STRINGLY-ERR): owner=API-DESIGN reason=preserves simulator CLI Result<_, String> contract
/// Reads a job history and one or two configuration files, and compares. `program` is the
/// command as it was called, for the usage message. What a configuration asks for that is
/// not honoured is reported on standard error.
///
/// # Errors
/// If the arguments or a file cannot be read, or the controller contradicts itself.
pub fn command(program: &str, args: &[String]) -> Result<String, String> {
    if let Some((first, args)) = args.split_first()
        && first == "--events"
    {
        return timeline::command(args);
    }
    let (mut files, mut columns) = (Vec::new(), None);
    let mut options = Options {
        movers: 10,
        ..Options::default()
    };
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut value = || args.next().cloned().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "--help" | "-h" => return Ok(format!("Usage: {program} {ARGUMENTS}\n{HELP}")),
            "--columns" => columns = Some(value()?),
            "--list" => options.movers = value()?.parse().map_err(|e| format!("--list: {e}"))?,
            "--hold-cancelled" => options.hold_cancelled = true,
            other if !other.starts_with("--") => files.push(other.to_owned()),
            other => return Err(format!("unknown option {other}")),
        }
    }
    let (Some((history, configs)), 2 | 3) = (files.split_first(), files.len()) else {
        return Err(format!("usage: {program} {ARGUMENTS}, see --help"));
    };
    let text = match history.as_str() {
        "-" => std::io::read_to_string(std::io::stdin()),
        file => std::fs::read_to_string(file),
    };
    let text = text.map_err(|e| format!("{history}: {e}"))?;
    let work = sacct::parse(&text, columns.as_deref())?;
    let configs = short(configs)
        .into_iter()
        .zip(configs)
        .map(|(name, path)| {
            let loaded = purr_conf::load(Path::new(path)).map_err(|e| e.to_string())?;
            // What is not honoured may change the answer.
            for notice in &loaded.notices {
                eprintln!("{notice}");
            }
            Ok((name, loaded.cluster))
        })
        .collect::<Result<Vec<_>, String>>()?;
    compare(&work, &configs, options)
}

// GUARDRAIL-ALLOW(DESIGN-STRINGLY-ERR): owner=API-DESIGN reason=preserves simulator CLI Result<_, String> contract
/// Plays the history under each configuration and describes the outcomes: a table with one
/// line for what really happened and one for each configuration, the reasons for
/// refusals, and the jobs that gain and lose most from the first configuration to the
/// last, or from what happened if there is only one.
///
/// # Errors
/// If there is nothing to compare or the controller contradicts itself.
pub fn compare(
    work: &Workload,
    configs: &[(String, ClusterConfig)],
    options: Options,
) -> Result<String, String> {
    let Some((_, first)) = configs.first() else {
        return Err("no configuration to play the history under".into());
    };
    let real = Played {
        name: "what happened".into(),
        starts: work.jobs.iter().map(|j| j.real_start).collect(),
        held: work.jobs.iter().map(|j| asked(j, first)).collect(),
        refused: BTreeMap::new(),
        refused_jobs: BTreeSet::new(),
        total: totals(first),
    };
    let mut rows = vec![real];
    for (name, cfg) in configs {
        rows.push(play(name, cfg, work, options)?);
    }

    let width = rows.iter().map(|r| r.name.len()).max().unwrap_or(0).max(13) + 2;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{:<width$}{:>8}{:>8}{:>7}{:>8}{:>10}{:>10}{:>10}{:>7}{:>7}{:>7}",
        "configuration",
        "ran",
        "refused",
        "stuck",
        "at once",
        "median s",
        "95% s",
        "max s",
        "cpu%",
        "mem%",
        "gpu%"
    );
    for row in &rows {
        summary(&mut out, work, row, width);
    }
    for row in &rows {
        for (why, n) in &row.refused {
            let _ = writeln!(out, "{}: {n} jobs refused: {why}", row.name);
        }
    }
    if options.movers > 0 {
        let base = usize::from(rows.len() > 2);
        movers(
            &mut out,
            work,
            &rows[base],
            &rows[rows.len() - 1],
            options.movers,
        );
    }
    Ok(out)
}

#[cfg(test)]
mod tests;
