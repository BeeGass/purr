//! The same commands to both: the code carries each one out, and the model has to answer with
//! what the code holds then.

use super::problems::{Job, Op, Problem};
use super::words::{
    list, node_words, part_words, request_words, show_check, show_start, show_waiting, words,
};
use super::*;

/// What the controller would remember about a running job.
#[derive(Clone)]
struct Running {
    alloc: Alloc,
    ends: Time,
    array: Option<u32>,
}

struct World<'a> {
    problem: &'a Problem,
    nodes: Vec<(Option<NodeConfig>, bool)>,
    parts: Vec<Option<(PartitionConfig, Vec<NodeIdx>)>>,
    sched: Scheduler,
    now: Time,
    next_job: u32,
    running: BTreeMap<JobId, Running>,
    pending: BTreeMap<JobId, Job>,
    /// Limits of the arrays that have one.
    arrays: BTreeMap<u32, u32>,
    /// The job holding each core. The model counts cores, so this is checked here.
    cores: BTreeMap<(NodeIdx, usize), JobId>,
}

fn gres_index(name: &str) -> Option<GresIdx> {
    let at = GRES.iter().position(|g| *g == name);
    at.map(|i| GresIdx(i as u8))
}

/// Array ids, away from job ids.
fn array_id(array: u32) -> JobId {
    JobId(1_000_000 + array)
}

impl<'a> World<'a> {
    fn new(problem: &'a Problem) -> Self {
        let parts = problem
            .parts
            .iter()
            .map(|p| {
                p.as_ref().map(|p| {
                    let nodes = (0..problem.nodes.len())
                        .filter(|i| p.mask & (1 << i) != 0)
                        .map(|i| NodeIdx(i as u32))
                        .collect();
                    (p.cfg.clone(), nodes)
                })
            })
            .collect();
        let now = Time(1000);
        let mut world = Self {
            problem,
            nodes: problem.nodes.clone(),
            parts,
            sched: Scheduler::default(),
            now,
            next_job: 1,
            running: BTreeMap::new(),
            pending: BTreeMap::new(),
            arrays: BTreeMap::new(),
            cores: BTreeMap::new(),
        };
        world.sched = world.scheduler();
        world
    }

    /// A scheduler with nothing in it, as after a restart.
    fn scheduler(&self) -> Scheduler {
        let inputs: Vec<NodeInput> = self
            .nodes
            .iter()
            .map(|(cfg, usable)| {
                let cores = cfg.as_ref().map_or(0, |c| c.cores() as usize);
                let caches = (0..cores)
                    .step_by(self.problem.cache)
                    .map(|first| (first..cores.min(first + self.problem.cache)).collect::<BitSet>())
                    .collect();
                NodeInput {
                    cfg: cfg.clone().map(Arc::new),
                    caches,
                    usable: *usable,
                }
            })
            .collect();
        let mut sched = Scheduler::new(
            &inputs,
            &self.parts,
            self.problem.select,
            self.problem.select_memory,
            self.problem.depth,
            &gres_index,
            self.now,
        );
        sched.set_grace(Span(self.problem.grace));
        sched.set_plain(self.problem.plain);
        sched
    }

    fn new_command(&self) -> String {
        let p = self.problem;
        format!(
            "new {} {} {} {} {} {} {} {} {}",
            u8::from(p.select == SelectBy::Core),
            u8::from(p.select_memory),
            p.depth,
            u8::from(p.plain),
            p.grace,
            words(&GRES, |g| (*g).to_owned()),
            words(&self.nodes, node_words),
            words(&self.parts, |p| part_words(p.as_ref())),
            self.now.0
        )
    }

    fn node_name(&self) -> impl Fn(&str) -> Option<NodeIdx> + use<> {
        let count = self.nodes.len();
        move |name| {
            let i: usize = name.strip_prefix('n')?.parse().ok()?;
            (i < count).then_some(NodeIdx(i as u32))
        }
    }

    /// What the scheduler holds, as the model writes it.
    fn summary(&self) -> String {
        let s = &self.sched;
        let nodes = || (0..self.nodes.len()).map(|i| NodeIdx(i as u32));
        let planned = list(s.planned(), |(job, at)| format!("({job} {})", at.0));
        let on = list(nodes().filter(|n| s.is_planned(*n)), |n| n.to_string());
        let free = list(nodes(), |n| {
            list(s.free_now(n).unwrap_or_default(), u32::to_string)
        });
        format!(
            "planned {planned} on {on} free {free} stale {} queued {} remembered {}",
            s.is_stale(),
            s.queued(),
            s.stats().remembered
        )
    }

    fn parts_of(&self, job: &Job) -> Vec<PartIdx> {
        let count = self.parts.len();
        job.parts
            .iter()
            .map(|i| PartIdx(i.index(count) as u16))
            .collect()
    }

    fn submit(&mut self, model: &mut Model, id: JobId, job: &Job) -> Result<(), TestCaseError> {
        let parts = self.parts_of(job);
        let throttle = job.throttle.map(|(array, max)| {
            self.arrays.insert(array, max);
            (array_id(array), max)
        });
        let node_name = self.node_name();
        self.sched.enqueue(
            id,
            job.priority,
            &parts,
            &job.res,
            Span(job.limit),
            job.one_client,
            throttle,
            Time(0),
            &gres_index,
            &node_name,
        );
        self.pending.insert(id, job.clone());
        let line = format!(
            "submit {id} {} {} {} {} {} {}",
            job.priority,
            words(&parts, |p| p.0.to_string()),
            job.limit,
            u8::from(job.one_client),
            throttle.map_or_else(|| "-".to_owned(), |(a, m)| format!("{a} {m}")),
            request_words(&job.res)
        );
        model.agree(&line, &self.summary())
    }

    fn pass(&mut self, model: &mut Model, max_starts: usize) -> Result<(), TestCaseError> {
        let (mut starts, mut waiting) = (Vec::new(), Vec::new());
        self.sched
            .run(self.now, max_starts, &mut starts, &mut waiting);
        let expected = format!(
            "starts {} waiting {} {}",
            list(&starts, show_start),
            list(&waiting, |w| show_waiting(*w)),
            self.summary()
        );
        model.agree(&format!("run {} {max_starts}", self.now.0), &expected)?;
        for start in starts {
            let Some(job) = self.pending.remove(&start.job) else {
                return Err(TestCaseError::fail(format!(
                    "job {} started twice",
                    start.job
                )));
            };
            for a in &start.alloc.nodes {
                for core in a.cores.iter() {
                    let other = self.cores.insert((a.node, core), start.job);
                    prop_assert!(
                        other.is_none(),
                        "core {core} of node {} given to {} and {other:?}",
                        a.node,
                        start.job
                    );
                }
            }
            let ends = self.now + (Span(job.limit.max(1)) + Span(self.problem.grace));
            self.running.insert(
                start.job,
                Running {
                    alloc: start.alloc,
                    ends,
                    array: job.throttle.map(|t| t.0),
                },
            );
        }
        Ok(())
    }

    fn free(&mut self, model: &mut Model, job: JobId, node: NodeIdx) -> Result<(), TestCaseError> {
        self.sched.free_node(job, node, self.now);
        if let Some(run) = self.running.get_mut(&job) {
            run.alloc.nodes.retain(|a| a.node != node);
            self.cores.retain(|(n, _), j| (*n, *j) != (node, job));
            if run.alloc.nodes.is_empty() {
                self.running.remove(&job);
            }
        }
        let line = format!("free {job} {node} {}", self.now.0);
        model.agree(&line, &self.summary())
    }

    fn running_job(&self, pick: Index) -> Option<JobId> {
        let count = self.running.len();
        (count > 0)
            .then(|| self.running.keys().nth(pick.index(count)).copied())
            .flatten()
    }

    fn rebuild(
        &mut self,
        model: &mut Model,
        change: Option<(Index, bool)>,
    ) -> Result<(), TestCaseError> {
        if let Some((node, usable)) = change {
            let count = self.nodes.len();
            self.nodes[node.index(count)].1 = usable;
        }
        self.sched = self.scheduler();
        let mut jobs = Vec::new();
        for (job, run) in &self.running {
            let throttle = run
                .array
                .map(|a| (array_id(a), self.arrays.get(&a).copied().unwrap_or(0)));
            self.sched
                .hold(*job, &run.alloc, self.now, run.ends, throttle);
            let throttle = throttle.map_or_else(|| "-".to_owned(), |(a, m)| format!("{a} {m}"));
            let nodes = words(&run.alloc.nodes, |a| {
                format!(
                    "{} {} {} {} {} {}",
                    a.node,
                    a.cores.len(),
                    a.mem_mb,
                    a.tasks,
                    words(&a.devices, |d| format!(
                        "{} {} {}",
                        d.kind, d.device, d.units
                    )),
                    words(&a.counts, |c| format!("{} {} {}", c.kind, c.item, c.units)),
                )
            });
            jobs.push(format!("{job} {} {throttle} {nodes}", run.ends.0));
        }
        let usable = words(&self.nodes, |n| u8::from(n.1).to_string());
        let line = format!(
            "rebuild {} {usable} {}",
            self.now.0,
            words(&jobs, Clone::clone)
        );
        model.agree(&line, &self.summary())?;
        // The controller queues its waiting jobs again.
        for (id, job) in std::mem::take(&mut self.pending) {
            let throttle = job
                .throttle
                .map(|(a, _)| (a, self.arrays.get(&a).copied().unwrap_or(0)));
            self.submit(model, id, &Job { throttle, ..job })?;
        }
        Ok(())
    }

    fn apply(&mut self, model: &mut Model, op: &Op) -> Result<(), TestCaseError> {
        match op {
            Op::Submit(job) => {
                let id = JobId(self.next_job);
                self.next_job += 1;
                self.submit(model, id, job)
            }
            Op::Run(max_starts) => self.pass(model, *max_starts),
            Op::Finish(pick) => {
                let Some(job) = self.running_job(*pick) else {
                    return Ok(());
                };
                let nodes: Vec<NodeIdx> = self.running[&job]
                    .alloc
                    .nodes
                    .iter()
                    .map(|a| a.node)
                    .collect();
                for node in nodes {
                    self.free(model, job, node)?;
                }
                Ok(())
            }
            Op::FreeNode(pick, node) => {
                let Some(job) = self.running_job(*pick) else {
                    return Ok(());
                };
                let held = &self.running[&job].alloc.nodes;
                let node = held[node.index(held.len())].node;
                self.free(model, job, node)
            }
            Op::SetEnd(pick, delta) => {
                let Some(job) = self.running_job(*pick) else {
                    return Ok(());
                };
                let ends = Time((self.now.0 + delta).max(0));
                self.sched.set_end(job, self.now, ends);
                if let Some(run) = self.running.get_mut(&job) {
                    run.ends = ends;
                }
                let line = format!("setend {job} {} {}", self.now.0, ends.0);
                model.agree(&line, &self.summary())
            }
            Op::Dequeue(pick) => {
                let count = self.pending.len();
                if count == 0 {
                    return Ok(());
                }
                let Some(job) = self.pending.keys().nth(pick.index(count)).copied() else {
                    return Ok(());
                };
                let found = self.sched.dequeue(job);
                self.pending.remove(&job);
                let expected = format!("{found} {}", self.summary());
                model.agree(&format!("dequeue {job}"), &expected)
            }
            Op::Usable(node, usable) => {
                let node = node.index(self.nodes.len());
                // A node without configuration never enters service.
                let usable = *usable && self.nodes[node].0.is_some();
                self.nodes[node].1 = usable;
                self.sched.set_usable(NodeIdx(node as u32), usable);
                let line = format!("usable {node} {}", u8::from(usable));
                model.agree(&line, &self.summary())
            }
            Op::Throttle(array, max) => {
                self.sched.set_throttle(array_id(*array), *max);
                if self.arrays.contains_key(array) {
                    self.arrays.insert(*array, *max);
                }
                let line = format!("throttle {} {max}", array_id(*array));
                model.agree(&line, &self.summary())
            }
            Op::Rebuild(change) => self.rebuild(model, *change),
            Op::Estimate(job) => {
                let part = self.parts_of(job)[0];
                let node_name = self.node_name();
                let answer = self.sched.estimate(
                    (part, 0),
                    &job.res,
                    Span(job.limit),
                    job.one_client,
                    &gres_index,
                    &node_name,
                    self.now,
                );
                let expected = answer.map_or_else(
                    || "-".to_owned(),
                    |(at, nodes, cpus)| {
                        format!("{} {} {cpus}", at.0, list(nodes, |n| n.to_string()))
                    },
                );
                let line = format!(
                    "estimate {part} {} {} {} {}",
                    job.limit,
                    u8::from(job.one_client),
                    self.now.0,
                    request_words(&job.res)
                );
                model.agree(&line, &format!("estimate {expected}"))
            }
            Op::Check(job) => {
                let part = self.parts_of(job)[0];
                let node_name = self.node_name();
                let result = self.sched.check(
                    part,
                    &job.res,
                    Span(job.limit),
                    job.one_client,
                    &gres_index,
                    &node_name,
                );
                let line = format!(
                    "check {part} {} {} {}",
                    job.limit,
                    u8::from(job.one_client),
                    request_words(&job.res)
                );
                model.agree(&line, &show_check(&result))
            }
        }
    }
}

pub(super) fn compare(model: &mut Model, problem: &Problem) -> Result<(), TestCaseError> {
    let mut world = World::new(problem);
    let line = world.new_command();
    model.agree(&line, &world.summary())?;
    for (wait, op) in &problem.ops {
        world.now = world.now + Span(*wait);
        world.apply(model, op)?;
    }
    // One last pass over whatever is left.
    world.pass(model, usize::MAX >> 1)
}
