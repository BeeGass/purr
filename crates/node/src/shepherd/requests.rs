//! The steps that clients ask for: the `srun` of an interactive job, steps inside an allocation
//! and parts of steps on other nodes, and how the job's resources are shared out between them.
//! The first node of a job numbers the steps and accounts for them on all its nodes.

use std::collections::BTreeSet;
use std::os::fd::OwnedFd;

use purr_core::job::{NodeAlloc, StepId};
use purr_core::spec::{GresReq, JobKind, MemReq, Per};
use purr_core::step::{FromStep, StepNode, StepPart, StepRequest, StepSpec};

use super::Shepherd;
use super::client::Client;
use super::step::{Plan, Step};

/// Most tasks of one step on one node, as Slurm's `MaxTasksPerNode`.
const MAX_TASKS: u32 = 512;
/// Most steps of a job, as Slurm's `MaxStepCount` has it.
const MAX_STEPS: usize = 40_000;
/// Most steps that wait at a time, and most bytes their commands and environments may take.
const MAX_WAITING: usize = 4096;
const MAX_WAITING_BYTES: usize = 128 << 20;

/// What a step takes from the job on one node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Claim {
    pub(super) rank: u32,
    pub(super) cpus: u32,
    /// Zero for no limit of its own.
    pub(super) mem_mb: u64,
    pub(super) gpus: u32,
}

/// How many GPUs of the `whole` ones the job holds on a node a step wants there.
fn gpu_demand(gres: Option<&[GresReq]>, tasks: u32, nodes: u32, index: u32, whole: u32) -> u32 {
    let Some(list) = gres else {
        return whole;
    };
    list.iter()
        .filter(|g| g.kind == "gpu")
        .map(|g| match g.per {
            Per::Node => g.count,
            Per::Task => g.count.saturating_mul(tasks),
            Per::Job => g.count / nodes.max(1) + u32::from(index < g.count % nodes.max(1)),
        })
        .fold(0, u32::saturating_add)
}

/// Places the tasks of a step on the first nodes of the job, in blocks, and says what it takes
/// there. `gpus` lists the whole GPUs the job holds on each node.
fn place(
    spec: &StepSpec,
    nodes: &[NodeAlloc],
    gpus: &[u32],
) -> Result<(Vec<StepNode>, Vec<Claim>), &'static str> {
    const TOO_MANY: &str = "More processors requested than permitted";
    const NO_NODES: &str = "Requested node configuration is not available";
    let total = nodes.len() as u32;
    let per_node = spec.ntasks_per_node.filter(|&n| n > 0);
    let count = spec.nodes.unwrap_or_else(|| match (spec.ntasks, per_node) {
        (Some(n), Some(per)) => n.div_ceil(per),
        (Some(n), None) => n.min(total),
        (None, _) => total,
    });
    if count == 0 || count > total || spec.argv.is_empty() {
        return Err(NO_NODES);
    }
    let ntasks = spec
        .ntasks
        .unwrap_or_else(|| count.saturating_mul(per_node.unwrap_or(1)));
    if ntasks == 0 {
        return Err("Task count specification invalid");
    }
    let count = count.min(ntasks);
    let per_task = spec.cpus_per_task.unwrap_or(1).max(1);
    let (mut layout, mut claim) = (Vec::new(), Vec::new());
    let mut left = ntasks;
    for (index, have) in (0..count).zip(nodes) {
        let tasks = match per_node {
            Some(per) => left.min(per),
            None => left.div_ceil(count - index),
        };
        let need = tasks.saturating_mul(per_task);
        if need > have.cpus && !spec.tasks.overcommit {
            return Err(TOO_MANY);
        }
        if tasks > MAX_TASKS {
            return Err("Task count specification invalid");
        }
        // A step has all of the job unless it says how much of it it wants.
        let cpus = match spec.cpus_per_task {
            Some(_) => need.min(have.cpus),
            None => have.cpus,
        };
        let mem_mb = match spec.mem {
            Some(MemReq::PerNode(m)) => m,
            Some(MemReq::PerCpu(m)) => m.saturating_mul(u64::from(cpus)),
            _ => 0,
        };
        if mem_mb > have.mem_mb && have.mem_mb > 0 {
            return Err("Memory required by task is not available");
        }
        let whole = gpus.get(index as usize).copied().unwrap_or(0);
        let wanted = gpu_demand(spec.gres.as_deref(), tasks, count, index, whole);
        if wanted > whole {
            return Err("Invalid generic resource (gres) specification");
        }
        layout.push(StepNode {
            rank: index,
            first_task: ntasks - left,
            tasks,
            cpus,
        });
        claim.push(Claim {
            rank: index,
            cpus,
            mem_mb,
            gpus: wanted,
        });
        left -= tasks;
    }
    if left > 0 {
        return Err(TOO_MANY);
    }
    Ok((layout, claim))
}

/// What a waiting step makes us hold.
fn weight(argv: &[String], env: &[u8]) -> usize {
    env.len() + argv.iter().map(String::len).sum::<usize>()
}

/// Refuses what a job may not make us hold: every process of it can ask for steps.
fn admit(numbered: usize, waiting: &[usize], wanted: usize) -> Result<(), &'static str> {
    if numbered + waiting.len() >= MAX_STEPS {
        return Err("Step limit reached for this job");
    }
    if waiting.len() >= MAX_WAITING || waiting.iter().sum::<usize>() + wanted > MAX_WAITING_BYTES {
        return Err("Too many job steps are waiting");
    }
    Ok(())
}

/// The part of a step that is for node `rank`, if the layout makes any sense.
fn part_here(layout: &[StepNode], nodes: usize, rank: usize) -> Option<StepNode> {
    let most = u32::try_from(nodes).ok()?.saturating_mul(MAX_TASKS);
    let sensible = |n: &StepNode| (n.rank as usize) < nodes && n.tasks <= MAX_TASKS;
    let valid = layout.len() <= nodes && layout.iter().all(|n| sensible(n) && n.first_task < most);
    layout
        .iter()
        .find(|n| valid && n.rank as usize == rank)
        .copied()
}

fn plan_of(spec: &StepSpec, id: StepId, layout: Vec<StepNode>) -> Plan {
    let command = spec.argv.first().map(String::as_str).unwrap_or_default();
    let name = if spec.name.is_empty() {
        command.rsplit('/').next().unwrap_or(command).to_owned()
    } else {
        spec.name.clone()
    };
    Plan {
        id,
        name,
        argv: spec.argv.clone(),
        cwd: spec.cwd.clone(),
        env: spec.env.clone(),
        umask: spec.umask,
        stdio: spec.stdio.clone(),
        tasks: spec.tasks.clone(),
        layout,
        cpus_per_task: spec.cpus_per_task,
        limit: spec.limit,
        overlap: spec.overlap,
    }
}

impl Shepherd {
    /// Starts the tasks of this node for the `srun` of an interactive job.
    pub(super) fn attach(&mut self, serial: u32, client: Client, passed: Vec<OwnedFd>) {
        if self.info.spec.kind != JobKind::Run {
            return self.turn_away(client, "the job was not submitted by srun");
        }
        if self.attached || self.ending.is_some() {
            return self.turn_away(client, "Job/step already completing or completed");
        }
        self.attached = true;
        self.attach_by = None;
        let mut first = 0;
        let layout = self
            .info
            .alloc
            .nodes
            .iter()
            .zip(0..)
            .map(|(node, rank)| {
                let here = StepNode {
                    rank,
                    first_task: first,
                    tasks: node.tasks,
                    cpus: node.cpus,
                };
                first += node.tasks;
                here
            })
            .collect();
        let spec = &self.info.spec;
        let plan = Plan {
            id: StepId::Num(0),
            name: spec.name.clone(),
            argv: spec.argv.clone(),
            cwd: spec.cwd.clone(),
            env: self.order.launch.env.clone(),
            umask: spec.umask,
            stdio: spec.stdio.clone(),
            tasks: spec.tasks.clone(),
            layout,
            cpus_per_task: spec.res.cpus_per_task,
            limit: None,
            overlap: false,
        };
        let mut step = Step::new(plan, Some(client), passed);
        step.held = self.gpus.held().to_vec();
        match self.start_step(serial, step) {
            Ok(()) => self.started_step(serial),
            Err((end, why)) => self.fail(end, why),
        }
    }

    fn started_step(&mut self, serial: u32) {
        if let Some(step) = self.steps.get_mut(&serial) {
            step.send(&mut self.watcher, &FromStep::Started);
        }
    }

    fn whole_gpus(&self, rank: usize) -> u32 {
        let devices = self.info.alloc.nodes.get(rank).map(|n| n.devices.iter());
        let whole = devices.into_iter().flatten().filter(|d| {
            self.info
                .gres_names
                .get(d.kind.idx())
                .is_some_and(|n| n == "gpu")
        });
        whole.count() as u32
    }

    pub(super) fn request(
        &mut self,
        serial: u32,
        client: Client,
        passed: Vec<OwnedFd>,
        request: StepRequest,
    ) {
        if self.rank != 0 {
            return self.turn_away(client, "job steps are created on the first node of the job");
        }
        if self.ending.is_some() {
            return self.turn_away(client, "Job/step already completing or completed");
        }
        let waiting: Vec<usize> = self
            .queue
            .iter()
            .filter_map(|s| self.steps.get(s))
            .map(|s| weight(&s.plan.argv, &s.plan.env))
            .collect();
        let wanted = weight(&request.spec.argv, &request.spec.env);
        if let Err(why) = admit(self.next_step as usize, &waiting, wanted) {
            return self.turn_away(client, why);
        }
        let gpus: Vec<u32> = (0..self.info.alloc.nodes.len())
            .map(|rank| self.whole_gpus(rank))
            .collect();
        let (layout, claim) = match place(&request.spec, &self.info.alloc.nodes, &gpus) {
            Ok(placed) => placed,
            Err(why) => return self.turn_away(client, why),
        };
        let plan = plan_of(&request.spec, StepId::Num(0), layout);
        let mut step = Step::new(plan, Some(client), passed);
        step.claim = claim;
        let wait = !step.plan.overlap && (!self.queue.is_empty() || !self.fits(&step.claim));
        if !wait {
            return self.grant(serial, step);
        }
        if request.immediate {
            if let Some(client) = step.client.take() {
                self.turn_away(client, "Requested nodes are busy");
            }
            return;
        }
        step.waiting = true;
        step.send(&mut self.watcher, &FromStep::Waiting);
        self.steps.insert(serial, step);
        self.queue.push_back(serial);
    }

    /// True if the job has this much to spare on every node.
    fn fits(&self, claim: &[Claim]) -> bool {
        claim.iter().all(|wanted| {
            let Some(node) = self.info.alloc.nodes.get(wanted.rank as usize) else {
                return false;
            };
            let holding = self
                .steps
                .values()
                .filter(|s| !s.waiting && !s.plan.overlap);
            let sum = holding
                .flat_map(|s| s.claim.iter().filter(|c| c.rank == wanted.rank))
                .fold(*wanted, |a, b| Claim {
                    rank: a.rank,
                    cpus: a.cpus.saturating_add(b.cpus),
                    mem_mb: a.mem_mb.saturating_add(b.mem_mb),
                    gpus: a.gpus.saturating_add(b.gpus),
                });
            sum.cpus <= node.cpus
                && (node.mem_mb == 0 || sum.mem_mb <= node.mem_mb)
                && sum.gpus <= self.whole_gpus(wanted.rank as usize)
        })
    }

    /// Gives a step its number and its share, and starts what runs here.
    fn grant(&mut self, serial: u32, mut step: Step) {
        step.waiting = false;
        let number = self.next_step;
        self.next_step += 1;
        step.plan.id = StepId::Num(number);
        let used = if step.plan.overlap {
            BTreeSet::new()
        } else {
            self.gpus_in_use()
        };
        let wanted = step
            .claim
            .iter()
            .find(|c| c.rank == 0)
            .map_or(0, |c| c.gpus);
        step.held = self.gpus.pick(wanted as usize, &used);
        let granted = FromStep::Granted {
            info: std::sync::Arc::clone(&self.info),
            step: number,
            layout: step.plan.layout.clone(),
        };
        step.send(&mut self.watcher, &granted);
        match self.start_step(serial, step) {
            Ok(()) => self.started_step(serial),
            Err((_, why)) => self.refuse_step(serial, &why),
        }
    }

    /// Starts this node's part of a step that the first node granted.
    pub(super) fn join(
        &mut self,
        serial: u32,
        client: Client,
        passed: Vec<OwnedFd>,
        part: StepPart,
    ) {
        let why = if self.rank == 0 {
            Some("the first node starts its part of a step itself")
        } else if self.ending.is_some() {
            Some("Job/step already completing or completed")
        } else if self
            .steps
            .values()
            .any(|s| s.plan.id == StepId::Num(part.step))
        {
            Some("the step runs here already")
        } else {
            None
        };
        if let Some(why) = why {
            return self.turn_away(client, why);
        }
        if self.records.len() + self.steps.len() >= MAX_STEPS {
            return self.turn_away(client, "Step limit reached for this job");
        }
        let here = part_here(&part.layout, self.info.peers.len(), self.rank);
        let Some(here) = here.filter(|_| !part.spec.argv.is_empty()) else {
            return self.turn_away(client, "this node has no such part of the step");
        };
        let count = part.layout.len() as u32;
        let index = part.layout.iter().position(|n| n.rank == here.rank);
        let whole = self.whole_gpus(self.rank);
        let wanted = gpu_demand(
            part.spec.gres.as_deref(),
            here.tasks,
            count,
            index.unwrap_or(0) as u32,
            whole,
        );
        let plan = plan_of(&part.spec, StepId::Num(part.step), part.layout.clone());
        let mut step = Step::new(plan, Some(client), passed);
        step.claim = vec![Claim {
            rank: here.rank,
            cpus: here.cpus,
            mem_mb: 0,
            gpus: wanted.min(whole),
        }];
        let used = if step.plan.overlap {
            BTreeSet::new()
        } else {
            self.gpus_in_use()
        };
        step.held = self.gpus.pick(wanted as usize, &used);
        self.next_step = self.next_step.max(part.step.saturating_add(1));
        match self.start_step(serial, step) {
            Ok(()) => self.started_step(serial),
            Err((_, why)) => self.refuse_step(serial, &why),
        }
    }

    /// Starts waiting steps that fit now, in the order they asked.
    pub(super) fn serve_queue(&mut self) {
        while let Some(&serial) = self.queue.front() {
            if let Some(step) = self.steps.get(&serial)
                && !self.fits(&step.claim)
            {
                return;
            }
            self.queue.pop_front();
            if let Some(step) = self.steps.remove(&serial) {
                self.grant(serial, step);
            }
        }
    }

    /// Tells a client that its step will not run, and lets it go.
    pub(super) fn refuse_step(&mut self, serial: u32, why: &str) {
        let Some(step) = self.steps.get_mut(&serial) else {
            return;
        };
        step.send(&mut self.watcher, &FromStep::Refused(why.to_owned()));
        let client = step.client.take();
        if step.waiting {
            self.steps.remove(&serial);
        }
        if let Some(client) = client {
            self.watcher.remove(client.token, &client.end);
        }
    }

    /// The GPUs that steps of this node hold and do not share.
    fn gpus_in_use(&self) -> BTreeSet<u16> {
        self.steps
            .values()
            .filter(|s| !s.waiting && !s.plan.overlap && !s.claim.is_empty())
            .flat_map(|s| s.held.iter().filter(|h| !h.shard).map(|h| h.position))
            .collect()
    }
}

#[cfg(test)]
mod tests;
