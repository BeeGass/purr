//! The steps that clients ask for: the `srun` of an interactive job, steps inside an allocation
//! and parts of steps on other nodes, and how the job's resources are shared out between them.
//! The first node of a job numbers the steps and accounts for them on all its nodes.

use std::collections::BTreeSet;
use std::os::fd::OwnedFd;
use std::sync::Arc;

use purr_core::job::{NodeAlloc, StepId};
use purr_core::multiprog::Programs;
use purr_core::spec::{GresReq, JobKind, MemReq, Per};
use purr_core::step::{Extras, FromStep, NodeChoice, StepNode, StepPart, StepRequest, StepSpec};

use super::Shepherd;
use super::client::Client;
use super::step::{Plan, Step};

/// Most tasks of one step on one node, as Slurm's `MaxTasksPerNode`.
const MAX_TASKS: u32 = 512;
/// Most steps of a job, as Slurm's `MaxStepCount` has it.
pub(super) const MAX_STEPS: usize = 40_000;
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
    /// Shared units. None inherits all, and zero turns them off.
    pub(super) shards: Option<u32>,
}

/// How many GPUs of the `whole` ones the job holds on a node a step wants there.
fn gpu_demand(gres: Option<&[GresReq]>, tasks: u32, nodes: u32, index: u32, whole: u32) -> u32 {
    let Some(list) = gres else {
        return whole;
    };
    requested(list, "gpu", tasks, nodes, index)
}

fn requested(list: &[GresReq], kind: &str, tasks: u32, nodes: u32, index: u32) -> u32 {
    list.iter()
        .filter(|g| g.kind == kind)
        .map(|g| match g.per {
            Per::Node => g.count,
            Per::Task => g.count.saturating_mul(tasks),
            Per::Job => g.count / nodes.max(1) + u32::from(index < g.count % nodes.max(1)),
        })
        .fold(0, u32::saturating_add)
}

const NO_NODES: &str = "Requested node configuration is not available";
const TOO_MANY: &str = "More processors requested than permitted";
const NO_GPUS: &str = "Requested GPU devices or shards are not available to this step";

/// Compute the grant identically on the first node and each joining node.
/// The step protocol already carries the specification and per-node layout.
struct Demand<'a> {
    spec: &'a StepSpec,
    count: u32,
    per_gpu: u32,
}

impl<'a> Demand<'a> {
    fn new(spec: &'a StepSpec, count: u32) -> Result<Self, &'static str> {
        // Older steps have no such variable. The grant already carries the exact CPU
        // count of each node, including when tasks cannot divide the CPUs equally.
        let per_gpu = spec
            .env
            .split(|&b| b == 0)
            .filter_map(|entry| entry.strip_prefix(b"SLURM_CPUS_PER_GPU="))
            .next_back()
            .map_or(Some(0), |v| {
                std::str::from_utf8(v)
                    .ok()?
                    .parse::<u32>()
                    .ok()
                    .filter(|&n| n > 0)
            })
            .ok_or(TOO_MANY)?;
        Ok(Self {
            spec,
            count,
            per_gpu,
        })
    }

    fn claim(
        &self,
        have: &NodeAlloc,
        rank: u32,
        index: u32,
        tasks: u32,
        whole: u32,
    ) -> Result<Claim, &'static str> {
        let (spec, count, per_gpu) = (self.spec, self.count, self.per_gpu);
        let per_task = spec.cpus_per_task.unwrap_or(1).max(1);
        let wanted = gpu_demand(spec.gres.as_deref(), tasks, count, index, whole);
        if wanted > whole || (per_gpu != 0 && wanted == 0) {
            return Err("Invalid generic resource (gres) specification");
        }
        let gpu_cpus = wanted.checked_mul(per_gpu).ok_or(TOO_MANY)?;
        let need = tasks.saturating_mul(per_task).max(gpu_cpus);
        let usable = have.usable_cpus();
        if gpu_cpus > usable
            || (need > usable && !spec.tasks.overcommit)
            || (spec.tasks.overcommit && have.application.is_some())
        {
            return Err(TOO_MANY);
        }
        if tasks > MAX_TASKS {
            return Err("Task count specification invalid");
        }
        // A step has all of the job unless it says how much of it it wants.
        let cpus = if spec.cpus_per_task.is_some() || per_gpu != 0 {
            need.min(usable)
        } else {
            usable
        };
        let mem_mb = match spec.mem {
            Some(MemReq::PerNode(m)) => m,
            Some(MemReq::PerCpu(m)) => m.saturating_mul(u64::from(cpus)),
            Some(MemReq::PerGpu(m)) => m.saturating_mul(u64::from(wanted)),
            _ => 0,
        };
        if mem_mb > have.mem_mb && have.mem_mb > 0 {
            return Err("Memory required by task is not available");
        }
        let shards = spec
            .gres
            .as_deref()
            .map(|list| requested(list, "shard", tasks, count, index));
        Ok(Claim {
            rank,
            cpus,
            mem_mb,
            gpus: wanted,
            shards,
        })
    }

    fn joined(
        &self,
        have: &NodeAlloc,
        here: StepNode,
        index: u32,
        whole: u32,
    ) -> Result<Claim, &'static str> {
        let claim = self.claim(have, here.rank, index, here.tasks, whole)?;
        if claim.cpus != here.cpus {
            return Err("Step CPU count does not match its request");
        }
        Ok(claim)
    }
}

/// The positions in the job of the nodes that a step may use, those first that it has to use,
/// and how many those are. `names` are the job's nodes.
fn candidates(choice: &NodeChoice, names: &[&str]) -> Result<(Vec<u32>, usize), &'static str> {
    let without = |at: u32| {
        let name = names.get(at as usize).copied();
        choice.without.iter().any(|w| Some(w.as_str()) == name)
    };
    let mut order = Vec::new();
    for wanted in &choice.only {
        let at = names.iter().position(|n| n == wanted).ok_or(NO_NODES)? as u32;
        if without(at) {
            return Err(NO_NODES);
        }
        if !order.contains(&at) {
            order.push(at);
        }
    }
    order.sort_unstable();
    let required = order.len();
    for at in (0..names.len() as u32).skip(choice.relative as usize) {
        if !without(at) && !order.contains(&at) {
            order.push(at);
        }
    }
    Ok((order, required))
}

/// Places the tasks of a step, in blocks, on the first of the `order`ed nodes of the job, of
/// which it has to use the first `required`, and says what it takes there. `gpus` lists the
/// whole GPUs the job holds on each node.
fn place(
    spec: &StepSpec,
    nodes: &[NodeAlloc],
    gpus: &[u32],
    order: &[u32],
    required: usize,
    socket: bool,
) -> Result<(Vec<StepNode>, Vec<Claim>), &'static str> {
    let total = order.len() as u32;
    let most = if required > 0 { required as u32 } else { total };
    let per_node = spec.ntasks_per_node.filter(|&n| n > 0);
    let count = spec.nodes.unwrap_or_else(|| match (spec.ntasks, per_node) {
        (Some(n), Some(per)) => n.div_ceil(per),
        (Some(n), None) => n.min(most),
        (None, _) => most,
    });
    let too_few = spec.nodes.is_some_and(|n| (n as usize) < required);
    if count == 0 || count > total || too_few || spec.argv.is_empty() {
        return Err(NO_NODES);
    }
    let ntasks = spec
        .ntasks
        .unwrap_or_else(|| count.saturating_mul(per_node.unwrap_or(1)));
    if ntasks == 0 {
        return Err("Task count specification invalid");
    }
    let count = count.min(ntasks);
    let demand = Demand::new(spec, count)?;
    let (mut layout, mut claim) = (Vec::new(), Vec::new());
    let mut left = ntasks;
    let mut chosen: Vec<u32> = order.iter().copied().take(count as usize).collect();
    chosen.sort_unstable();
    // The controller may have found unequal package capacities on the
    // selected nodes. A full step must reproduce that feasible split.
    let inherited = socket
        && chosen.iter().try_fold(0u32, |total, &rank| {
            let tasks = nodes.get(rank as usize)?.tasks;
            (tasks > 0 && per_node.is_none_or(|cap| tasks <= cap)).then_some(())?;
            total.checked_add(tasks)
        }) == Some(ntasks);
    for (index, rank) in (0..count).zip(chosen) {
        let have = nodes.get(rank as usize).ok_or(NO_NODES)?;
        let tasks = match per_node {
            _ if inherited => have.tasks,
            Some(per) => left.min(per),
            None => left.div_ceil(count - index),
        };
        let whole = gpus.get(rank as usize).copied().unwrap_or(0);
        let here = demand.claim(have, rank, index, tasks, whole)?;
        layout.push(StepNode {
            rank,
            first_task: ntasks - left,
            tasks,
            cpus: here.cpus,
        });
        claim.push(here);
        left -= tasks;
    }
    if left > 0 {
        return Err(TOO_MANY);
    }
    Ok((layout, claim))
}

/// What a waiting step makes us hold.
fn weight(argv: &[String], env: &[u8], extras: &Extras) -> usize {
    let file = extras.multi_prog.as_ref().map_or(0, String::len);
    let bundle = extras
        .oci
        .as_ref()
        .map_or(0, |b| b.path.len() + b.id.as_ref().map_or(0, String::len));
    env.len() + argv.iter().map(String::len).sum::<usize>() + file + bundle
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
        extras: Arc::default(),
        programs: None,
    }
}

/// Puts what else was asked for into a plan, and reads the file of `--multi-prog` for its
/// tasks.
fn prepare(plan: &mut Plan, extras: Extras) -> Result<(), &'static str> {
    let hooks = [&extras.task_prolog, &extras.task_epilog];
    if hooks.into_iter().flatten().any(|h| !h.starts_with('/')) {
        return Err("a task prolog or epilog must be a fully qualified pathname");
    }
    if let Some(text) = &extras.multi_prog {
        let read = Programs::parse(text, Some(plan.ntasks()));
        plan.programs = Some(Arc::new(
            read.map_err(|_| "the multi_prog file is not valid")?,
        ));
    }
    if extras
        .program
        .as_ref()
        .is_some_and(|p| !p.path.starts_with('/'))
    {
        return Err("the program that was sent needs a fully qualified path");
    }
    plan.extras = Arc::new(extras);
    Ok(())
}

impl Shepherd {
    /// Starts the tasks of this node for the `srun` of an interactive job.
    pub(super) fn attach(
        &mut self,
        serial: u32,
        client: Client,
        passed: Vec<OwnedFd>,
        extras: Extras,
    ) {
        if self.info.spec.kind != JobKind::Run {
            return self.turn_away(client, "the job was not submitted by srun");
        }
        if self.attached || self.ending.is_some() {
            return self.turn_away(client, "Job/step already completing or completed");
        }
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
                    cpus: node.usable_cpus(),
                };
                first += node.tasks;
                here
            })
            .collect();
        let spec = &self.info.spec;
        let mut plan = Plan {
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
            extras: Arc::default(),
            programs: None,
        };
        if let Err(why) = prepare(&mut plan, extras).and_then(|()| self.check_oci(&plan)) {
            return self.turn_away(client, why);
        }
        self.attached = true;
        self.attach_by = None;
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
        extras: Extras,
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
            .map(|s| weight(&s.plan.argv, &s.plan.env, &s.plan.extras))
            .collect();
        let wanted = weight(&request.spec.argv, &request.spec.env, &extras);
        if let Err(why) = admit(self.next_step as usize, &waiting, wanted) {
            return self.turn_away(client, why);
        }
        let gpus: Vec<u32> = (0..self.info.alloc.nodes.len())
            .map(|rank| self.whole_gpus(rank))
            .collect();
        let names: Vec<&str> = self.info.peers.iter().map(|p| p.name.as_str()).collect();
        let placed = candidates(&extras.nodes, &names).and_then(|(order, required)| {
            let nodes = &self.info.alloc.nodes;
            place(
                &request.spec,
                nodes,
                &gpus,
                &order,
                required,
                self.info.spec.res.socket_placement().is_some(),
            )
        });
        let (layout, claim) = match placed {
            Ok(placed) => placed,
            Err(why) => return self.turn_away(client, why),
        };
        let mut plan = plan_of(&request.spec, StepId::Num(0), layout);
        if let Err(why) = prepare(&mut plan, extras).and_then(|()| self.check_oci(&plan)) {
            return self.turn_away(client, why);
        }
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
                    // Shards are shared across steps of the same allocation.
                    shards: None,
                });
            sum.cpus <= node.usable_cpus()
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
        if let Some(claim) = step.claim.iter().find(|c| c.rank == 0) {
            let Some(held) = self.gpus.pick(claim.gpus as usize, claim.shards, &used) else {
                if let Some(client) = step.client.take() {
                    self.turn_away(client, NO_GPUS);
                }
                return;
            };
            step.held = held;
        }
        if let Some(why) = self.refused_mpi(serial, &mut step) {
            if let Some(client) = step.client.take() {
                self.turn_away(client, &why);
            }
            return;
        }
        let granted = FromStep::Granted {
            info: std::sync::Arc::clone(&self.info),
            step: number,
            layout: step.plan.layout.clone(),
        };
        step.send(&mut self.watcher, &granted);
        if step.plan.extras.held {
            // Until the client says so, it only takes what it asked for.
            step.holder = true;
            self.steps.insert(serial, step);
            return;
        }
        self.start_granted(serial, step);
    }

    fn start_granted(&mut self, serial: u32, step: Step) {
        match self.start_step(serial, step) {
            Ok(()) => self.started_step(serial),
            Err((_, why)) => self.refuse_step(serial, &why),
        }
    }

    /// Starts the tasks of a step that waits with them, once what they need is there.
    pub(super) fn start_held(&mut self, serial: u32) {
        if self.steps.get(&serial).is_some_and(Step::unstarted)
            && self.ending.is_none()
            && let Some(step) = self.steps.remove(&serial)
        {
            self.start_granted(serial, step);
        }
    }

    /// Starts this node's part of a step that the first node granted.
    pub(super) fn join(
        &mut self,
        serial: u32,
        client: Client,
        passed: Vec<OwnedFd>,
        part: StepPart,
        extras: Extras,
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
        let index = part
            .layout
            .iter()
            .position(|n| n.rank == here.rank)
            .unwrap_or(0) as u32;
        let whole = self.whole_gpus(self.rank);
        let Some(have) = self.info.alloc.nodes.get(self.rank) else {
            return self.turn_away(client, NO_NODES);
        };
        let requested =
            Demand::new(&part.spec, count).and_then(|d| d.joined(have, here, index, whole));
        let claim = match requested {
            Ok(claim) => claim,
            Err(why) => return self.turn_away(client, why),
        };
        if !part.spec.overlap && !self.fits(&[claim]) {
            return self.turn_away(client, "Requested nodes are busy");
        }
        let mut plan = plan_of(&part.spec, StepId::Num(part.step), part.layout.clone());
        if let Err(why) = prepare(&mut plan, extras).and_then(|()| self.check_oci(&plan)) {
            return self.turn_away(client, why);
        }
        let used = if plan.overlap {
            BTreeSet::new()
        } else {
            self.gpus_in_use()
        };
        let Some(held) = self.gpus.pick(claim.gpus as usize, claim.shards, &used) else {
            return self.turn_away(client, NO_GPUS);
        };
        let mut step = Step::new(plan, Some(client), passed);
        step.claim = vec![claim];
        step.held = held;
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
        if step.waiting || step.holder {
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
