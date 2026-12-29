//! Replaying a workload under different scheduling policies: each job is queued when it
//! became eligible, with the resources and limit it asked for, and runs for as long as it
//! really ran. The policies are purr's own scheduler and a model of Slurm's.

mod ours;
pub mod sacct;
mod slurm;
pub mod synth;

use std::cmp::Reverse;
use std::collections::BinaryHeap;

/// One job of a workload. Amounts are for each node.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Job {
    /// What the history calls it.
    pub id: String,
    /// When it was submitted, which orders the queue.
    pub submitted: i64,
    /// When it could first have started.
    pub eligible: i64,
    /// Number of nodes.
    pub nodes: u32,
    /// Hardware threads on each node.
    pub cpus: u32,
    /// Memory on each node in MB.
    pub mem_mb: u64,
    /// Whole GPUs on each node.
    pub gpus: u32,
    /// GPU shards on each node, all from one GPU.
    pub shards: u32,
    /// Time limit in seconds.
    pub limit: i64,
    /// How long it ran, at most its limit.
    pub runtime: i64,
    /// It ran past its limit, which the replay does not let it.
    pub capped: bool,
    /// Its partition; restricts it to the node group of that name if there is one.
    pub partition: String,
    /// When it really started.
    pub real_start: Option<i64>,
    /// For a job that never started: when it was cancelled.
    pub withdrawn: Option<i64>,
}

/// Jobs in queue order.
#[derive(Clone, Debug, Default)]
pub struct Workload {
    /// By submission time.
    pub jobs: Vec<Job>,
    /// Rows of a history that were left out, with their number.
    pub skipped: Vec<(String, u64)>,
}

impl Workload {
    /// Puts the jobs in the order the queue has them.
    pub fn order(&mut self) {
        self.jobs.sort_by_key(|j| j.submitted);
    }

    /// Intervals of at least `least` seconds in which no job ran although one that did
    /// run later was waiting: the machine was drained, switched off or broken.
    #[must_use]
    pub fn outages(&self, least: i64) -> Vec<(i64, i64)> {
        let mut marks: Vec<(i64, i32, i32)> = Vec::new();
        for j in self.jobs.iter().filter(|j| j.real_start.is_some()) {
            let start = j.real_start.unwrap_or_default();
            marks.push((j.eligible, 0, 1));
            marks.push((start, 1, -1));
            marks.push((start + j.runtime.max(1), -1, 0));
        }
        marks.sort_unstable();
        let (mut running, mut waiting, mut idle_since) = (0, 0, None);
        let mut out = Vec::new();
        for (at, ran, waited) in marks {
            let idle = idle_since.take();
            running += ran;
            waiting += waited;
            if running == 0 && waiting > 0 {
                idle_since = Some(idle.unwrap_or(at));
            } else if let Some(since) = idle
                && at - since >= least
            {
                out.push((since, at));
            }
        }
        out
    }
}

/// Nodes of one kind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Group {
    /// Jobs of a partition with this name run only on these nodes.
    pub name: String,
    /// Number of nodes.
    pub count: u32,
    /// Cores of each node.
    pub cores: u32,
    /// Hardware threads in each core.
    pub threads: u32,
    /// Memory of each node in MB.
    pub mem_mb: u64,
    /// GPUs of each node.
    pub gpus: u32,
    /// Shards of each GPU; one if GPUs are only given whole.
    pub units: u32,
}

/// The machines a workload runs on.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Cluster {
    /// Nodes in groups of equal nodes.
    pub groups: Vec<Group>,
}

impl Cluster {
    // GUARDRAIL-ALLOW(DESIGN-STRINGLY-ERR): owner=API-DESIGN reason=preserves simulator CLI Result<_, String> contract
    /// Reads `[name:]COUNTxCORESxTHREADS,mem=SIZE[,gpus=N][,shards=N]`, where the size is in
    /// MB unless it ends in G and `shards` counts them on the whole node.
    ///
    /// # Errors
    /// Returns an error if `spec` is malformed, uses an unknown key, or gives a zero count,
    /// core count, thread count, or memory size.
    pub fn add(&mut self, spec: &str) -> Result<(), String> {
        let bad = || format!("a node group looks like 4x16x2,mem=64G,gpus=1,shards=96: {spec}");
        let (name, rest) = spec.split_once(':').unwrap_or(("", spec));
        let mut parts = rest.split(',');
        let mut shape = parts
            .next()
            .ok_or_else(bad)?
            .split('x')
            .map(str::parse::<u32>);
        let mut number = || shape.next().and_then(Result::ok).ok_or_else(bad);
        let mut group = Group {
            name: name.to_owned(),
            count: number()?,
            cores: number()?,
            threads: number()?,
            mem_mb: 0,
            gpus: 0,
            units: 1,
        };
        let mut shards = 0;
        for part in parts {
            let (key, value) = part.split_once('=').ok_or_else(bad)?;
            let count = || value.parse::<u32>().map_err(|_| bad());
            match key {
                "mem" => {
                    let (number, factor) =
                        value.strip_suffix('G').map_or((value, 1), |v| (v, 1024));
                    group.mem_mb = number.parse::<u64>().map_err(|_| bad())? * factor;
                }
                "gpus" => group.gpus = count()?,
                "shards" => shards = count()?,
                _ => return Err(bad()),
            }
        }
        if group.gpus > 0 && shards > 0 {
            group.units = (shards / group.gpus).max(1);
        }
        if group.count == 0 || group.cores == 0 || group.threads == 0 || group.mem_mb == 0 {
            return Err(bad());
        }
        self.groups.push(group);
        Ok(())
    }

    /// The group of every node, by node index.
    pub(crate) fn nodes(&self) -> Vec<&Group> {
        self.groups
            .iter()
            .flat_map(|g| std::iter::repeat_n(g, g.count as usize))
            .collect()
    }

    /// The group a job is restricted to.
    pub(crate) fn restriction(&self, job: &Job) -> Option<&str> {
        self.groups
            .iter()
            .find(|g| !g.name.is_empty() && g.name == job.partition)
            .map(|g| g.name.as_str())
    }

    /// Whether a job could ever run.
    #[must_use]
    pub fn fits(&self, job: &Job) -> bool {
        let only = self.restriction(job);
        let room: u32 = self
            .groups
            .iter()
            .filter(|g| only.is_none_or(|n| g.name == n))
            .filter(|g| {
                job.cpus.div_ceil(g.threads) <= g.cores
                    && job.mem_mb <= g.mem_mb
                    && job.gpus <= g.gpus
                    && (job.shards == 0 || (g.gpus > 0 && job.shards <= g.units && g.units > 1))
            })
            .map(|g| g.count)
            .sum();
        room >= job.nodes
    }

    /// Total cores.
    #[must_use]
    pub fn cores(&self) -> u64 {
        self.groups
            .iter()
            .map(|g| u64::from(g.count * g.cores))
            .sum()
    }
}

/// What a job holds on one node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Place {
    pub(crate) node: usize,
    pub(crate) cores: u32,
    pub(crate) mem_mb: u64,
    /// GPU and the units of it that are held.
    pub(crate) devices: Vec<(usize, u32)>,
}

/// A way of scheduling.
pub(crate) trait Policy {
    /// A job can start from now on.
    fn submit(&mut self, job: usize, now: i64);
    /// A running job ended.
    fn finish(&mut self, job: usize, now: i64);
    /// A waiting job was cancelled.
    fn withdraw(&mut self, job: usize, now: i64);
    /// Nothing may start (true), or things may again.
    fn block(&mut self, blocked: bool, now: i64);
    /// The jobs that start now, and where.
    fn run(&mut self, now: i64) -> Vec<(usize, Vec<Place>)>;
    /// When [`Self::run`] must be called even if nothing happens.
    fn next_timer(&self, now: i64) -> Option<i64>;
}

/// Which policy to replay with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// purr's scheduler with this many planned jobs.
    Ours {
        /// `reserve_depth`.
        depth: u32,
    },
    /// The model of Slurm, with its timers or reacting to every event at once.
    Slurm {
        /// Keep `bf_interval`, `sched_interval` and `batch_sched_delay`.
        timers: bool,
    },
}

impl std::fmt::Display for Kind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ours { depth } => write!(f, "purr, depth {depth}"),
            Self::Slurm { timers: true } => f.write_str("Slurm model"),
            Self::Slurm { timers: false } => f.write_str("Slurm, no timers"),
        }
    }
}

/// How a replay treats what the replayed policy cannot decide.
#[derive(Clone, Debug, Default)]
// EXHAUSTIVE-CLOSED-DOMAIN: workspace-internal config struct constructed via struct literals
pub struct Options {
    /// Intervals in which nothing may start.
    pub outages: Vec<(i64, i64)>,
    /// A job that was cancelled while waiting and that a policy starts earlier runs until
    /// then, rather than ending at once.
    pub hold_cancelled: bool,
    /// Seconds a job keeps its resources after it ended, as an epilog makes it.
    pub linger: i64,
}

/// Keeps count of every node, independently of the policies.
struct Books<'a> {
    groups: Vec<&'a Group>,
    cores: Vec<u32>,
    mem: Vec<u64>,
    units: Vec<Vec<u32>>,
}

impl<'a> Books<'a> {
    fn new(cluster: &'a Cluster) -> Self {
        let groups = cluster.nodes();
        Self {
            cores: groups.iter().map(|_| 0).collect(),
            mem: groups.iter().map(|_| 0).collect(),
            units: groups.iter().map(|g| vec![0; g.gpus as usize]).collect(),
            groups,
        }
    }

    fn take(&mut self, job: &Job, places: &[Place], only: Option<&str>) -> Result<(), String> {
        if places.len() != job.nodes as usize {
            return Err(format!("{} places for {} nodes", places.len(), job.nodes));
        }
        for (i, p) in places.iter().enumerate() {
            if places[..i].iter().any(|q| q.node == p.node) {
                return Err("a node twice".into());
            }
            let group = self.groups.get(p.node).ok_or("no such node")?;
            if only.is_some_and(|n| group.name != n) {
                return Err("a node outside its partition".into());
            }
            let whole = p.devices.iter().filter(|d| d.1 == group.units).count() as u32;
            let devices = match (job.gpus, job.shards) {
                (0, 0) => p.devices.is_empty(),
                (0, shards) => matches!(p.devices[..], [(_, units)] if units == shards),
                (gpus, _) => whole == gpus && p.devices.len() == gpus as usize,
            };
            let enough =
                devices && p.cores >= job.cpus.div_ceil(group.threads) && p.mem_mb >= job.mem_mb;
            if !enough {
                return Err(format!("less than asked: {p:?} for {job:?}"));
            }
            self.cores[p.node] += p.cores;
            self.mem[p.node] += p.mem_mb;
            let mut over = self.cores[p.node] > group.cores || self.mem[p.node] > group.mem_mb;
            for &(d, u) in &p.devices {
                let held = self.units[p.node].get_mut(d).ok_or("no such GPU")?;
                *held += u;
                over |= *held > group.units;
            }
            if over {
                return Err(format!("node {} is oversubscribed", p.node));
            }
        }
        Ok(())
    }

    fn give(&mut self, places: &[Place]) {
        for p in places {
            self.cores[p.node] -= p.cores;
            self.mem[p.node] -= p.mem_mb;
            for &(d, u) in &p.devices {
                self.units[p.node][d] -= u;
            }
        }
    }
}

// GUARDRAIL-ALLOW(DESIGN-STRINGLY-ERR): owner=API-DESIGN reason=preserves simulator CLI Result<_, String> contract
/// When each job started; `None` for jobs that never did.
///
/// # Errors
/// Returns an error if a policy starts the same job twice or proposes an invalid or
/// oversubscribed placement.
pub fn play(
    cluster: &Cluster,
    work: &Workload,
    kind: Kind,
    options: &Options,
) -> Result<Vec<Option<i64>>, String> {
    let jobs = &work.jobs;
    let mut policy: Box<dyn Policy + '_> = match kind {
        Kind::Ours { depth } => Box::new(ours::Ours::new(cluster, work, depth)),
        Kind::Slurm { timers } => {
            Box::new(slurm::Slurm::new(cluster, work, timers, options.linger))
        }
    };
    let mut books = Books::new(cluster);
    let runnable = |j: &usize| cluster.fits(&jobs[*j]);
    let mut arrivals: Vec<(i64, usize)> = (0..jobs.len())
        .filter(runnable)
        .map(|j| (jobs[j].eligible, j))
        .collect();
    arrivals.sort_unstable();
    let mut cancels: Vec<(i64, usize)> = (0..jobs.len())
        .filter(runnable)
        .filter_map(|j| jobs[j].withdrawn.map(|at| (at, j)))
        .collect();
    cancels.sort_unstable();
    let mut outages: Vec<(i64, bool)> = (options.outages.iter())
        .flat_map(|&(from, to)| [(from, true), (to, false)])
        .collect();
    outages.sort_unstable();

    let mut ends: BinaryHeap<Reverse<(i64, usize)>> = BinaryHeap::new();
    let mut held: Vec<Vec<Place>> = vec![Vec::new(); jobs.len()];
    let mut starts = vec![None; jobs.len()];
    let mut gone = vec![false; jobs.len()];
    let (mut a, mut c, mut o) = (0, 0, 0);
    let mut now = i64::MIN;
    loop {
        let next = [
            arrivals.get(a).map(|x| x.0),
            cancels.get(c).map(|x| x.0),
            outages.get(o).map(|x| x.0),
            ends.peek().map(|x| x.0.0),
            policy.next_timer(now),
        ];
        let Some(at) = next.into_iter().flatten().min() else {
            break;
        };
        now = now.max(at);
        while let Some(&Reverse((at, j))) = ends.peek()
            && at <= now
        {
            ends.pop();
            books.give(&held[j]);
            policy.finish(j, now);
        }
        while let Some(&(at, blocked)) = outages.get(o)
            && at <= now
        {
            o += 1;
            policy.block(blocked, now);
        }
        while let Some(&(at, j)) = arrivals.get(a)
            && at <= now
        {
            a += 1;
            if !gone[j] {
                policy.submit(j, now);
            }
        }
        while let Some(&(at, j)) = cancels.get(c)
            && at <= now
        {
            c += 1;
            if starts[j].is_none() {
                gone[j] = true;
                policy.withdraw(j, now);
            }
        }
        for (j, places) in policy.run(now) {
            let job = &jobs[j];
            if starts[j].is_some() {
                return Err(format!("{kind}: job {j} started twice"));
            }
            books
                .take(job, &places, cluster.restriction(job))
                .map_err(|e| format!("{kind} at {now}: job {j}: {e}"))?;
            held[j] = places;
            starts[j] = Some(now);
            let end = match job.withdrawn {
                // At most until its limit, after which every policy takes it to be gone.
                Some(until) if options.hold_cancelled => until.clamp(now, now + job.limit.max(0)),
                Some(_) => now,
                None => now + job.runtime,
            };
            ends.push(Reverse((end + options.linger, j)));
        }
    }
    Ok(starts)
}

#[cfg(test)]
mod tests;
