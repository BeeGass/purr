//! Rank-scoped shell admission and cleanup. The shepherd only resolves its
//! own task records. It never accepts a process path, cgroup, namespace or
//! resource mask from the caller.

use std::collections::BTreeSet;
use std::io;
use std::os::fd::AsFd;
use std::sync::Arc;
use std::time::{Duration, Instant};

use purr_core::job::{JobState, StepId};
use purr_core::step::{Extras, RankSlot, StepPart, StepSpec};
use purr_sys::spawn::{Identity, MemoryPolicy, debug::Runtime};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use sha2::{Digest, Sha256};

use super::{Placed, Shepherd, Step, Task};
use crate::cgroup::Group;
use crate::env::Env;
use crate::gpu::VARIABLES;

// Secondary driver and container controls which could otherwise arrive
// from the debugging client and reinterpret the selected device ordinals.
const DRIVER_MASKS: [&str; 6] = [
    "HIP_VISIBLE_DEVICES",
    "NVIDIA_VISIBLE_DEVICES",
    "GPU_DEVICE_ORDINAL",
    "CUDA_DEVICE_ORDER",
    "ZE_AFFINITY_MASK",
    "ONEAPI_DEVICE_SELECTOR",
];

/// Only the original Purr-selected affinity, NUMA policy and device masks.
/// Deliberately exclude task output, PMI descriptors and user environment.
#[derive(Clone, Default)]
pub(super) struct Binding {
    cpus: Vec<usize>,
    memory: Option<MemoryPolicy>,
    masks: Vec<(&'static str, Arc<[u8]>)>,
}

impl Binding {
    pub(super) fn new(
        cpus: Vec<usize>,
        memory: Option<MemoryPolicy>,
        env: &Env,
        previous: Option<&Self>,
    ) -> Self {
        // Most ranks have the same (potentially long) GPU list. Keep one
        // copy of each repeated value even for a step with hundreds of ranks.
        let masks = VARIABLES
            .into_iter()
            .chain(super::hca::VARIABLES)
            .chain(DRIVER_MASKS)
            .filter_map(|name| {
                let value = env.get(name)?;
                let shared = previous.and_then(|p| {
                    p.masks
                        .iter()
                        .find(|(n, v)| *n == name && v.as_ref() == value)
                });
                Some((
                    name,
                    shared.map_or_else(|| Arc::from(value), |(_, v)| Arc::clone(v)),
                ))
            })
            .collect();
        Self {
            cpus,
            memory,
            masks,
        }
    }

    pub(super) fn placement(&self) -> Placed {
        Placed {
            cpus: self.cpus.clone(),
            memory: self.memory.clone(),
            visible: None,
            hca: None,
            announce: None,
        }
    }

    pub(super) fn apply(&self, env: &mut Env, slot: RankSlot, exact: bool) {
        for key in VARIABLES.into_iter().chain(super::hca::VARIABLES) {
            env.unset(key);
        }
        if exact {
            for key in
                DRIVER_MASKS
                    .into_iter()
                    .chain(["PWD", "OLDPWD", "SLURM_JWT", "SSH_AUTH_SOCK"])
            {
                env.unset(key);
            }
        }
        for (name, value) in &self.masks {
            if exact || !DRIVER_MASKS.contains(name) {
                env.set(name, value);
            }
        }
        for name in [
            "PMI_FD",
            "PMI_RANK",
            "PMI_SIZE",
            "PMI_JOBID",
            "PMIX_RANK",
            "PMIX_NAMESPACE",
            "PMIX_SERVER_URI2",
            "SLURM_MPI_TYPE",
        ] {
            env.unset(name);
        }
        let step = match slot.step {
            StepId::Batch => "batch".to_owned(),
            StepId::Num(n) => n.to_string(),
        };
        env.set("PURR_TARGET_STEP", step);
        env.set("PURR_TARGET_RANK", slot.rank.to_string());
        env.set("PURR_TARGET_PID", slot.pid.to_string());
        env.set("PURR_TARGET_ATTEMPT", slot.run.attempt.to_string());
    }
}

impl Task {
    fn live(&self) -> bool {
        if self.exit.is_some() || self.status.is_some() {
            return false;
        }
        // An exited but not yet reaped task already has a readable pidfd.
        let Some((_, fd)) = &self.pidfd else {
            return false;
        };
        let mut fds = [PollFd::new(fd, PollFlags::IN)];
        loop {
            match poll(&mut fds, Some(&Timespec::default())) {
                Err(rustix::io::Errno::INTR) => {}
                other => return matches!(other, Ok(0)),
            }
        }
    }
}

impl Shepherd {
    fn debug_policy(&self, owner: bool) -> Result<(), &'static str> {
        let params = &self.order.params;
        let hooks = params.task_prolog.is_some()
            || params.task_epilog.is_some()
            || params
                .plugins
                .iter()
                .any(|p| p.hooks.contains(&purr_core::plugin::Hook::TaskStart));
        let spec = &self.info.spec;
        purr_core::step::debug_policy(
            owner.then_some(spec.cred.uid),
            self.root,
            spec.tenant.is_some() || spec.scope.is_some(),
            hooks,
        )
    }

    fn inspect_rank(&self, slot: RankSlot, owner: bool) -> io::Result<Runtime> {
        self.debug_policy(owner).map_err(io::Error::other)?;
        let ended = || io::Error::other("the selected rank has ended");
        if !self.live_slot(slot, owner) || self.frozen.is_some() {
            return Err(ended());
        }
        let step = self.steps.get(&slot.serial).ok_or_else(ended)?;
        if step.plan.extras.task_prolog.is_some() {
            return Err(io::Error::other(
                "cannot pin device masks changed by a task prolog",
            ));
        }
        let task = step
            .tasks
            .iter()
            .find(|t| t.rank == slot.rank)
            .ok_or_else(ended)?;
        let fd = &task.pidfd.as_ref().ok_or_else(ended)?.1;
        let group = step
            .group
            .as_ref()
            .ok_or_else(|| io::Error::other("exact debugging requires a managed step cgroup"))?
            .dir()?;
        let user = Identity {
            uid: self.info.spec.cred.uid,
            gid: self.info.spec.cred.gid,
            groups: self.groups.clone(),
        };
        let runtime = if step.plan.oci(&self.info.spec).is_some() {
            Runtime::capture_oci(
                task.pid,
                fd.as_fd(),
                user,
                self.view.as_ref(),
                group.as_fd(),
            )?
        } else {
            Runtime::capture(
                task.pid,
                fd.as_fd(),
                user,
                self.view.as_ref(),
                group.as_fd(),
            )?
        };
        let expected: BTreeSet<_> = task.binding.cpus.iter().copied().collect();
        let actual = runtime.cpus();
        if actual.is_empty()
            || (!expected.is_empty() && actual.iter().any(|c| !expected.contains(c)))
        {
            return Err(io::Error::other("rank affinity escaped its launch mask"));
        }
        Ok(runtime)
    }

    pub(in crate::shepherd) fn pin_rank(
        &self,
        slot: RankSlot,
        owner: bool,
    ) -> io::Result<[u8; 32]> {
        let runtime = self.inspect_rank(slot, owner)?;
        Ok(Sha256::digest(runtime.observation()).into())
    }

    pub(super) fn debug_runtime(&self, slot: RankSlot, pin: [u8; 32]) -> io::Result<Runtime> {
        let runtime = self.inspect_rank(slot, true)?;
        let fresh: [u8; 32] = Sha256::digest(runtime.observation()).into();
        if pin != fresh {
            return Err(io::Error::other("the selected rank's live runtime changed"));
        }
        Ok(runtime)
    }

    fn current_slot(&self, serial: u32, step: &Step, task: &Task) -> RankSlot {
        RankSlot {
            run: self.info.run,
            node: self.rank as u32,
            step: step.plan.id,
            serial,
            started: step.start,
            rank: task.rank,
            pid: task.pid,
        }
    }

    fn is_oci_slot(&self, slot: RankSlot) -> bool {
        self.steps
            .get(&slot.serial)
            .is_some_and(|s| s.plan.oci(&self.info.spec).is_some())
    }

    pub(in crate::shepherd) fn rank_slots(&self, rank: u32) -> Vec<RankSlot> {
        self.running_steps()
            .filter(|(_, s)| s.plan.extras.rank_slot.is_none() && s.kill.is_none())
            .filter_map(|(&serial, step)| {
                let task = step.tasks.iter().find(|t| t.rank == rank && t.live())?;
                Some(self.current_slot(serial, step, task))
            })
            .collect()
    }

    /// Check the entire observation, not just the PID. A shell never targets
    /// another shell or replaces a dead task with one from a later attempt.
    pub(super) fn live_slot(&self, slot: RankSlot, owner: bool) -> bool {
        let Some(step) = self.steps.get(&slot.serial) else {
            return false;
        };
        let Some(task) = step.tasks.iter().find(|t| t.rank == slot.rank) else {
            return false;
        };
        let live = self.ending.is_none()
            && !step.recorded
            && !step.holder
            && !step.waiting
            && step.plan.extras.rank_slot.is_none()
            && step.kill.is_none()
            && task.live();
        slot.accepts(self.current_slot(slot.serial, step, task), owner, live)
    }

    /// Both the allocating shepherd and the node that runs the shell enforce
    /// this restricted shape. The latter also validates the live target.
    pub(in crate::shepherd) fn check_rank_shell(
        &self,
        slot: RankSlot,
        owner: bool,
        spec: &StepSpec,
        extras: &Extras,
        join: Option<&StepPart>,
    ) -> Result<(), &'static str> {
        if !owner {
            return Err("only the job owner may select a rank");
        }
        if extras.oci.is_some() {
            return Err("rank shells and exact debugging cannot supply an OCI bundle");
        }
        if extras.debug_pin.is_none()
            && (self.info.spec.oci.is_some()
                || (self.rank == slot.node as usize && self.is_oci_slot(slot)))
        {
            return Err("OCI tasks require exact debugging (--exact)");
        }
        if extras.debug_pin.is_some() {
            self.debug_policy(owner)?;
            if spec.stdio.stdin.is_some()
                || spec.stdio.stdout.is_some()
                || spec.stdio.stderr.is_some()
            {
                return Err("exact debugging requires relayed streams or a terminal");
            }
            if self
                .running_steps()
                .filter(|(_, s)| s.debug.is_some())
                .count()
                >= 8
            {
                return Err("too many concurrent exact debug sessions on this node");
            }
        }
        if self.info.run != slot.run || self.ending.is_some() || self.frozen.is_some() {
            return Err("the selected attempt is not running");
        }
        let node = self
            .info
            .peers
            .get(slot.node as usize)
            .ok_or("no such allocation node")?;
        if extras.nodes.only.as_slice() != std::slice::from_ref(&node.name)
            || extras.nodes.relative != 0
            || !extras.nodes.without.is_empty()
            || extras.held
            || extras.program.is_some()
            || extras.multi_prog.is_some()
            || extras.task_prolog.is_some()
            || extras.task_epilog.is_some()
            || !spec.overlap
            || spec.nodes != Some(1)
            || spec.ntasks != Some(1)
            || spec.cpus_per_task != Some(1)
            || spec.mem.is_some()
            || spec.gres.as_ref().is_some_and(|g| !g.is_empty())
            || spec.argv.is_empty()
        {
            return Err("a rank shell needs a single overlapping task");
        }
        if let Some(part) = join
            && (part.run != slot.run
                || (part.step == 0 && self.info.spec.kind == purr_core::spec::JobKind::Run)
                || part.step as usize >= super::super::requests::MAX_STEPS
                || self.rank != slot.node as usize
                || !matches!(part.layout.as_slice(), [n] if n.rank == slot.node && n.tasks == 1 && n.first_task == 0 && n.cpus == 1))
        {
            return Err("rank shell grant does not match this node");
        }
        if self.rank == slot.node as usize {
            if !self.live_slot(slot, owner) {
                return Err("the selected rank has ended");
            }
            if self
                .steps
                .get(&slot.serial)
                .is_none_or(|s| s.group.is_none())
            {
                return Err("rank shells require a managed step cgroup");
            }
        }
        Ok(())
    }

    /// Legacy shells get a child leaf. Exact sessions keep `group` empty
    /// so no cleanup path can accidentally signal or remove the shared
    /// step cgroup. The dedicated monitor places the command there.
    pub(super) fn prepare_rank_shell(
        &self,
        slot: RankSlot,
        shell: &mut Step,
        serial: u32,
    ) -> io::Result<Binding> {
        let ended = || io::Error::other("the selected rank has ended");
        if !self.live_slot(slot, true) {
            return Err(ended());
        }
        let step = self.steps.get(&slot.serial).ok_or_else(ended)?;
        if step.plan.oci(&self.info.spec).is_some() && shell.plan.extras.debug_pin.is_none() {
            return Err(io::Error::other(
                "OCI tasks require exact debugging (--exact)",
            ));
        }
        let task = step
            .tasks
            .iter()
            .find(|t| t.rank == slot.rank)
            .ok_or_else(ended)?;
        let parent = step.group.as_ref().ok_or_else(ended)?;
        let procs = std::fs::read_to_string(parent.0.join("cgroup.procs"))?;
        if !procs
            .lines()
            .any(|line| line.parse::<u32>() == Ok(task.pid))
        {
            return Err(io::Error::other("rank is outside its managed step cgroup"));
        }
        if shell.plan.extras.debug_pin.is_none() {
            let leaf = parent.0.join(format!("shell_{serial}"));
            std::fs::create_dir(&leaf)?;
            shell.group = Some(Group(leaf));
        }
        shell.plan.cwd.clone_from(&step.plan.cwd);
        shell.held.clone_from(&step.held);
        shell.bound.clone_from(&task.binding.cpus);
        Ok(task.binding.clone())
    }

    /// Stop just the dependent leaf when that rank goes away, including
    /// when a sibling task in the original step remains alive.
    pub(super) fn fence_rank_shells(&mut self) -> BTreeSet<u32> {
        let mut parents = BTreeSet::new();
        let mut stale = Vec::new();
        let mut checked = Vec::new();
        let now = Instant::now();
        for (&serial, step) in self.running_steps() {
            if let Some(slot) = step.plan.extras.rank_slot {
                parents.insert(slot.serial);
                if !step.all_exited()
                    && (!self.live_slot(slot, true)
                        || (step.plan.extras.debug_pin.is_none() && self.is_oci_slot(slot)))
                {
                    stale.push(serial);
                } else if let Some(pin) = step.plan.extras.debug_pin
                    && step.debug_check.is_some_and(|at| at <= now)
                {
                    checked.push(serial);
                    if self.debug_runtime(slot, pin).is_err() {
                        stale.push(serial);
                    }
                }
            }
        }
        for serial in checked {
            if let Some(s) = self.steps.get_mut(&serial) {
                s.debug_check = Some(now + Duration::from_millis(250));
            }
        }
        for serial in stale {
            self.stop_step(serial, JobState::Cancelled);
            if let Some(s) = self.steps.get(&serial) {
                if let Some(group) = s.group.as_ref() {
                    group.kill();
                } else if let Some(debug) = &s.debug {
                    debug.signal(libc::SIGKILL);
                }
            }
        }
        parents
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn siblings_share_only_matching_device_lists() {
        let mut env = Env::default();
        env.set("SLURM_STEP_GPUS", "0,1");
        env.set("CUDA_VISIBLE_DEVICES", "0");
        let one = Binding::new(vec![0], None, &env, None);
        env.set("CUDA_VISIBLE_DEVICES", "1");
        let two = Binding::new(vec![1], None, &env, Some(&one));
        let mask = |binding: &Binding, name: &str| {
            Arc::clone(&binding.masks.iter().find(|(k, _)| *k == name).unwrap().1)
        };
        assert!(Arc::ptr_eq(
            &mask(&one, "SLURM_STEP_GPUS"),
            &mask(&two, "SLURM_STEP_GPUS")
        ));
        assert_ne!(
            mask(&one, "CUDA_VISIBLE_DEVICES"),
            mask(&two, "CUDA_VISIBLE_DEVICES")
        );
    }
}
