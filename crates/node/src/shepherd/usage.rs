//! What the steps of the run use now, for `sstat` and `sacct`: the processes of each task as
//! `/proc` shows them. Nothing is measured until somebody asks.

use std::collections::HashMap;

use purr_core::job::StepId;
use purr_core::spec::JobKind;
use purr_core::step::{NodeUsage, StepUsage, TaskUsage};

use super::Shepherd;
use super::step::Step;
use crate::procfs::{self, Process};

/// The task that a process belongs to, by its position: the one whose session it is in, or
/// which is above it. None for one that has left both.
fn owner(pid: u32, all: &HashMap<u32, Process>, tasks: &HashMap<u32, usize>) -> Option<usize> {
    let mut at = pid;
    // A chain of parents is not longer than there are processes.
    for _ in 0..=all.len() {
        let process = all.get(&at)?;
        if let Some(&task) = tasks.get(&at).or_else(|| tasks.get(&process.session)) {
            return Some(task);
        }
        at = process.parent;
    }
    None
}

/// Adds what the processes of each of the tasks use. `tasks` says where the pid of each is.
fn add_up(out: &mut [TaskUsage], tasks: &HashMap<u32, usize>, all: &HashMap<u32, Process>) {
    let ticks = rustix::param::clock_ticks_per_second().max(1);
    let mut members: Vec<u32> = all.keys().copied().collect();
    members.sort_unstable();
    // The memory of the processes together now, against the most of any one of them.
    let mut now = vec![(0, 0); out.len()];
    for pid in members {
        let Some(at) = owner(pid, all, tasks) else {
            continue;
        };
        let (Some(task), Some(sum), Some(process)) =
            (out.get_mut(at), now.get_mut(at), all.get(&pid))
        else {
            continue;
        };
        task.cpu_us += process.ticks.saturating_mul(1_000_000) / ticks;
        task.pages += process.major_faults;
        task.rss_kb = task.rss_kb.max(process.peak_resident_kb);
        task.vsize_kb = task.vsize_kb.max(process.peak_virtual_kb);
        sum.0 += process.resident_kb;
        sum.1 += process.virtual_kb;
        let (read, written) = procfs::io_bytes(pid);
        task.read_bytes += read;
        task.write_bytes += written;
        if tasks.get(&pid) == Some(&at) {
            task.pids.insert(0, pid);
        } else {
            task.pids.push(pid);
        }
    }
    for (task, (resident, size)) in out.iter_mut().zip(now) {
        task.rss_kb = task.rss_kb.max(resident);
        task.vsize_kb = task.vsize_kb.max(size);
    }
}

impl Shepherd {
    /// What is known about the steps here, and if `over` is true the records of those that
    /// are done.
    pub(super) fn usage(&self, over: bool) -> NodeUsage {
        // Without cgroups, whatever any step started is below us.
        let ours = || procfs::descendants(std::process::id());
        let below = self.group.is_none().then(ours);
        let steps = self.steps.values().filter(|s| !s.waiting && !s.recorded);
        let steps = steps.map(|step| self.step_usage(step, below.as_deref()));
        let mut steps: Vec<StepUsage> = steps.collect();
        steps.sort_by_key(|s| s.id);
        let over = if over {
            self.records.clone()
        } else {
            Vec::new()
        };
        NodeUsage { steps, over }
    }

    /// `below` is every process below the shepherd, for where there is no cgroup.
    fn step_usage(&self, step: &Step, below: Option<&[u32]>) -> StepUsage {
        let pids = match &step.group {
            Some(group) => group.pids(),
            None => below.unwrap_or_default().to_vec(),
        };
        let all: HashMap<u32, Process> = pids
            .into_iter()
            .filter_map(|p| Some((p, procfs::process(p)?)))
            .collect();
        let mut tasks: Vec<TaskUsage> = step
            .tasks
            .iter()
            .map(|t| {
                t.used.clone().unwrap_or(TaskUsage {
                    task: t.rank,
                    ..TaskUsage::default()
                })
            })
            .collect();
        let running = step.tasks.iter().enumerate();
        let running = running.filter(|(_, t)| t.used.is_none());
        let running: HashMap<u32, usize> = running.map(|(i, t)| (t.pid, i)).collect();
        add_up(&mut tasks, &running, &all);
        let here = step.plan.here(self.rank);
        let counts_gpus = match self.info.spec.kind {
            JobKind::Batch => step.plan.id == StepId::Batch,
            JobKind::Run | JobKind::Alloc => step.plan.id == StepId::Num(0),
        };
        let gpu = (counts_gpus && !self.gpus.held().is_empty())
            .then_some((self.measured.peak_mb, self.measured.gpu_us));
        StepUsage {
            id: step.plan.id,
            name: super::shorten(step.plan.name.clone()),
            start: step.start,
            stopped: self.frozen.is_some(),
            ntasks: step.plan.ntasks(),
            cpus: here.map_or(0, |n| n.cpus),
            tasks,
            gpu,
        }
    }
}

#[cfg(test)]
mod tests;
