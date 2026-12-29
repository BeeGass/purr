//! A model of Slurm's scheduling with its default settings, written from the behaviour
//! specification (scheduling.md, sections 1 to 4):
//!
//! - a job starts inside its submit call if no pending job is ahead of it and it fits;
//! - the main pass walks the queue in order and closes the partition at the first job
//!   that does not fit. It runs at once when a job ends, and for new jobs once 3 s have
//!   passed since the last one, over the first 100 jobs; every 60 s it walks the whole
//!   queue;
//! - every 30 s, if anything changed, backfill walks up to 500 jobs and finds each its
//!   earliest start. Running jobs hold their resources until their limit; a start later
//!   than now, within 24 h, claims whole nodes from then for the job's limit, on whole
//!   minutes (rounded up, which lets it backfill a little more than rounding down).
//!
//! Without timers, the same two passes run at every event.

use std::collections::{BTreeMap, BTreeSet};

use purr_core::sched::Skyline;
use purr_core::time::{Span, Time};

use super::{Cluster, Group, Job, Place, Policy, Workload};

const MAIN_DEPTH: usize = 100;
const BACKFILL_DEPTH: usize = 500;
const BACKFILL_WINDOW: i64 = 24 * 3600;
const RESOLUTION: i64 = 60;
const MAIN_DELAY: i64 = 3;
const PERIODIC: i64 = 60;
const BACKFILL_EVERY: i64 = 30;

struct Node<'a> {
    group: &'a Group,
    /// Free cores, memory and GPU units over time; running jobs hold them until their limit.
    sky: Skyline,
    /// Whole-node claims of waiting jobs, from the latest backfill cycle.
    claims: Vec<(i64, i64)>,
}

impl Node<'_> {
    /// What a job takes on this node if `low` is free.
    fn demand(&self, job: &Job, low: &[u32]) -> Option<Vec<u32>> {
        let cores = job.cpus.div_ceil(self.group.threads);
        let mem = u32::try_from(job.mem_mb).ok()?;
        if low[0] < cores || low[1] < mem {
            return None;
        }
        let mut amount = vec![0; low.len()];
        amount[0] = cores;
        amount[1] = mem;
        let units = self.group.units;
        if job.gpus > 0 {
            let mut wanted = job.gpus;
            for d in 2..low.len() {
                if wanted > 0 && low[d] == units {
                    amount[d] = units;
                    wanted -= 1;
                }
            }
            if wanted > 0 {
                return None;
            }
        } else if job.shards > 0 {
            let d = (2..low.len()).find(|d| low[*d] >= job.shards)?;
            amount[d] = job.shards;
        }
        Some(amount)
    }

    fn free_during(&self, from: i64, until: i64) -> Vec<u32> {
        let mut low = vec![0; self.sky.current().len()];
        self.sky.window_min(Time(from), Time(until), &mut low);
        low
    }

    fn claimed(&self, from: i64, until: i64) -> Option<i64> {
        self.claims
            .iter()
            .find(|c| c.0 < until && from < c.1)
            .map(|c| c.1)
    }

    /// The earliest start from `from` of a job on this node alone.
    fn earliest(&self, job: &Job, from: i64) -> Option<i64> {
        let mut at = from;
        let mut low = vec![0; self.sky.current().len()];
        loop {
            let fits = |m: &[u32]| self.demand(job, m).is_some();
            at = self
                .sky
                .earliest(Time(at), Span(job.limit), &mut low, fits)?
                .0;
            match self.claimed(at, at + job.limit) {
                Some(end) => at = end,
                None => return Some(at),
            }
        }
    }
}

struct Running {
    places: Vec<(usize, Vec<u32>)>,
    until: i64,
}

// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal flags (timers, blocked, ended, changed)
pub(super) struct Slurm<'a> {
    cluster: &'a Cluster,
    work: &'a Workload,
    timers: bool,
    /// How long after its limit a job can still hold its resources.
    linger: i64,
    nodes: Vec<Node<'a>>,
    /// Waiting jobs; their order is the queue's.
    queue: BTreeSet<usize>,
    running: BTreeMap<usize, Running>,
    blocked: bool,
    /// Started in a submit call, to be reported.
    started: Vec<(usize, Vec<Place>)>,
    ended: bool,
    changed: bool,
    last_main: i64,
    main_due: Option<i64>,
    periodic_due: Option<i64>,
    backfill_due: Option<i64>,
}

fn next_multiple(now: i64, step: i64) -> i64 {
    (now.div_euclid(step) + 1) * step
}

impl<'a> Slurm<'a> {
    pub(super) fn new(cluster: &'a Cluster, work: &'a Workload, timers: bool, linger: i64) -> Self {
        let nodes = (cluster.nodes().into_iter())
            .map(|group| {
                let mut free = vec![group.cores, u32::try_from(group.mem_mb).unwrap_or(u32::MAX)];
                free.extend(std::iter::repeat_n(group.units, group.gpus as usize));
                Node {
                    group,
                    sky: Skyline::new(Time(0), &free),
                    claims: Vec::new(),
                }
            })
            .collect();
        Self {
            cluster,
            work,
            timers,
            linger,
            nodes,
            queue: BTreeSet::new(),
            running: BTreeMap::new(),
            blocked: false,
            started: Vec::new(),
            ended: false,
            changed: false,
            last_main: i64::MIN / 2,
            main_due: None,
            periodic_due: None,
            backfill_due: None,
        }
    }

    /// Nodes a job may use.
    fn allowed(&self, job: usize) -> impl Iterator<Item = usize> + '_ {
        let only = self.cluster.restriction(&self.work.jobs[job]);
        (0..self.nodes.len()).filter(move |n| only.is_none_or(|o| self.nodes[*n].group.name == o))
    }

    /// Nodes on which a job can run from now until its limit, the fullest first.
    fn place_now(
        &self,
        job: usize,
        now: i64,
        closed: &[bool],
        claims: bool,
    ) -> Option<Vec<(usize, Vec<u32>)>> {
        let j = &self.work.jobs[job];
        let until = now + j.limit;
        let mut room = Vec::new();
        for n in self.allowed(job) {
            if closed.get(n).copied().unwrap_or(false) {
                continue;
            }
            let node = &self.nodes[n];
            if claims && node.claimed(now, until).is_some() {
                continue;
            }
            let low = node.free_during(now, until);
            if let Some(amount) = node.demand(j, &low) {
                room.push((low[0], n, amount));
            }
        }
        let wanted = j.nodes as usize;
        (room.len() >= wanted).then(|| {
            room.sort_unstable_by_key(|r| (r.0, r.1));
            room.truncate(wanted);
            room.into_iter().map(|r| (r.1, r.2)).collect()
        })
    }

    /// The earliest time at which enough nodes are free together, and which.
    fn plan(&self, job: usize, now: i64) -> Option<(i64, Vec<usize>)> {
        let j = &self.work.jobs[job];
        let wanted = j.nodes as usize;
        let allowed: Vec<usize> = self.allowed(job).collect();
        let mut at = now;
        loop {
            let mut opens: Vec<(i64, usize)> = (allowed.iter())
                .filter_map(|&n| Some((self.nodes[n].earliest(j, at)?, n)))
                .collect();
            if opens.len() < wanted {
                return None;
            }
            opens.sort_unstable();
            at = opens[wanted - 1].0;
            let fits = |n: &usize| {
                let node = &self.nodes[*n];
                node.claimed(at, at + j.limit).is_none()
                    && node
                        .demand(j, &node.free_during(at, at + j.limit))
                        .is_some()
            };
            let fitting: Vec<usize> = allowed.iter().copied().filter(|n| fits(n)).collect();
            if fitting.len() >= wanted {
                return Some((at, fitting.into_iter().take(wanted).collect()));
            }
            // Another node has to become free.
            at = (allowed.iter())
                .filter(|n| !fits(n))
                .filter_map(|&n| self.nodes[n].earliest(j, at + 1))
                .min()?;
        }
    }

    fn start(&mut self, job: usize, now: i64, places: Vec<(usize, Vec<u32>)>) -> Vec<Place> {
        let until = now + self.work.jobs[job].limit + self.linger;
        let out = (places.iter())
            .map(|(n, amount)| {
                let node = &mut self.nodes[*n];
                node.sky.advance(Time(now));
                node.sky.take(Time(now), Time(until), amount);
                Place {
                    node: *n,
                    cores: amount[0],
                    mem_mb: u64::from(amount[1]),
                    devices: (amount[2..].iter().enumerate())
                        .filter(|d| *d.1 > 0)
                        .map(|(d, u)| (d, *u))
                        .collect(),
                }
            })
            .collect();
        self.queue.remove(&job);
        self.running.insert(job, Running { places, until });
        self.changed = true;
        out
    }

    fn main_pass(&mut self, now: i64, depth: usize, out: &mut Vec<(usize, Vec<Place>)>) {
        self.last_main = now;
        if self.blocked {
            return;
        }
        let mut closed = vec![false; self.nodes.len()];
        let order: Vec<usize> = self.queue.iter().copied().take(depth).collect();
        for job in order {
            if let Some(places) = self.place_now(job, now, &closed, false) {
                let places = self.start(job, now, places);
                out.push((job, places));
            } else {
                let nodes: Vec<usize> = self.allowed(job).collect();
                for n in nodes {
                    closed[n] = true;
                }
                if closed.iter().all(|c| *c) {
                    break;
                }
            }
        }
    }

    fn backfill(&mut self, now: i64, out: &mut Vec<(usize, Vec<Place>)>) {
        for node in &mut self.nodes {
            node.claims.clear();
            node.sky.advance(Time(now));
        }
        let open = vec![false; self.nodes.len()];
        let order: Vec<usize> = self.queue.iter().copied().take(BACKFILL_DEPTH).collect();
        for job in order {
            if !self.blocked
                && let Some(places) = self.place_now(job, now, &open, true)
            {
                let places = self.start(job, now, places);
                out.push((job, places));
                continue;
            }
            let Some((at, nodes)) = self.plan(job, now) else {
                continue;
            };
            if at > now && at <= now + BACKFILL_WINDOW {
                let limit = self.work.jobs[job].limit;
                let from = next_multiple(at - 1, RESOLUTION);
                let until = next_multiple(at + limit - 1, RESOLUTION);
                for n in nodes {
                    self.nodes[n].claims.push((from, until));
                }
            }
        }
    }

    /// Something happened that may let a job start.
    fn touch(&mut self, now: i64) {
        self.changed = true;
        if self.timers {
            self.periodic_due
                .get_or_insert(next_multiple(now, PERIODIC));
            self.backfill_due
                .get_or_insert(next_multiple(now, BACKFILL_EVERY));
        }
    }

    fn defer_main(&mut self, now: i64) {
        self.main_due
            .get_or_insert(now.max(self.last_main + MAIN_DELAY));
    }
}

impl Policy for Slurm<'_> {
    fn submit(&mut self, job: usize, now: i64) {
        if self.queue.is_empty()
            && !self.blocked
            && let Some(places) = self.place_now(job, now, &[], false)
        {
            let places = self.start(job, now, places);
            self.started.push((job, places));
            return;
        }
        self.queue.insert(job);
        self.defer_main(now);
        self.touch(now);
    }

    fn finish(&mut self, job: usize, now: i64) {
        if let Some(r) = self.running.remove(&job) {
            for (n, amount) in r.places {
                let sky = &mut self.nodes[n].sky;
                sky.advance(Time(now));
                if r.until > now {
                    sky.give(Time(now), Time(r.until), &amount);
                }
            }
        }
        self.ended = true;
        self.touch(now);
    }

    fn withdraw(&mut self, job: usize, now: i64) {
        self.queue.remove(&job);
        self.defer_main(now);
        self.touch(now);
    }

    fn block(&mut self, blocked: bool, now: i64) {
        self.blocked = blocked;
        self.defer_main(now);
        self.touch(now);
    }

    fn run(&mut self, now: i64) -> Vec<(usize, Vec<Place>)> {
        let mut out = std::mem::take(&mut self.started);
        if !self.timers {
            while std::mem::take(&mut self.changed) && !self.queue.is_empty() {
                let before = out.len();
                self.main_pass(now, usize::MAX, &mut out);
                self.backfill(now, &mut out);
                self.changed = out.len() > before;
            }
            self.ended = false;
            self.main_due = None;
            return out;
        }
        if std::mem::take(&mut self.ended) || self.main_due.is_some_and(|t| t <= now) {
            self.main_due = None;
            self.main_pass(now, MAIN_DEPTH, &mut out);
        }
        if self.periodic_due.is_some_and(|t| t <= now) {
            self.periodic_due = None;
            self.main_pass(now, usize::MAX, &mut out);
        }
        if self.backfill_due.is_some_and(|t| t <= now) {
            self.backfill_due = None;
            if std::mem::take(&mut self.changed) {
                let before = out.len();
                self.backfill(now, &mut out);
                if out.len() > before {
                    self.touch(now);
                }
            }
        }
        if self.queue.is_empty() {
            self.periodic_due = None;
            self.backfill_due = None;
            self.main_due = None;
        }
        out
    }

    fn next_timer(&self, now: i64) -> Option<i64> {
        [self.main_due, self.periodic_due, self.backfill_due]
            .into_iter()
            .flatten()
            .min()
            .map(|t| t.max(now + 1))
    }
}
