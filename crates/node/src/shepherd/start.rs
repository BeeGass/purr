//! How a run starts on this node: its cgroup, then the prolog, then what the job asked for.

use std::io;
use std::os::fd::AsFd;
use std::time::{Duration, Instant};

use purr_core::job::{Exit, NodeEnd};
use purr_core::spec::JobKind;

use super::{Shepherd, log, most_tasks, shorten};
use crate::gpu::Gpus;

/// How long an `srun` job waits for its `srun`.
const ATTACH: Duration = Duration::from_secs(60);

impl Shepherd {
    pub(super) fn begin(&mut self) {
        // The kernel reads -1 as "stay as you are", which for us would be root.
        let cred = &self.info.spec.cred;
        if cred.uid == u32::MAX || cred.gid == u32::MAX {
            let why = "there is no such user or group".to_owned();
            return self.fail(NodeEnd::BadJob, why);
        }
        match crate::equipment::Claim::prepare(&self.dir, &mut self.order, super::now()) {
            Ok(claim) => self.equipment = claim,
            Err(e) => {
                return self.fail(
                    NodeEnd::BadNode,
                    format!("hardware preparation failed: {e}"),
                );
            }
        }
        let setup = self.phases.mark();
        let group = self.make_group();
        self.phases
            .complete(setup, purr_core::trace::Kind::Setup, None, group.is_ok());
        if let Err(e) = group {
            return self.fail(NodeEnd::BadNode, format!("cannot set up the cgroup: {e}"));
        }
        if let Some(claim) = &mut self.equipment
            && let Err(e) = claim.live(self.group.as_ref().map(|g| g.0.clone()))
        {
            return self.fail(
                NodeEnd::BadNode,
                format!("cannot record hardware ownership: {e}"),
            );
        }
        if let Some(tag) = self.info.spec.tenant.as_deref() {
            let Some(group) = &self.group else {
                return self.fail(
                    NodeEnd::BadNode,
                    "tenant isolation requires a job cgroup".into(),
                );
            };
            let policy = purr_core::tenant::selected(
                &self.order.params.tenants,
                &self.info.partition,
                Some(tag),
            );
            let Ok(Some(policy)) = policy else {
                return self.fail(NodeEnd::BadNode, "unavailable tenant policy".into());
            };
            match crate::tenant::Lease::begin(
                &self.dir,
                &self.order,
                policy,
                &group.0,
                super::now(),
            ) {
                Ok((lease, view)) => {
                    self.tenant = Some(lease);
                    self.view = Some(view);
                }
                Err(e) => return self.fail(NodeEnd::BadNode, format!("tenant setup failed: {e}")),
            }
        }
        let group = self.group.as_ref().map(|g| g.0.as_path());
        match crate::gpu_scrub::Claim::acquire(&self.dir, &self.order, group) {
            Ok(claim) => self.scrub = claim,
            Err(e) => {
                let why = format!("GPU admission failed: {e}");
                self.quarantine_gpu(&why);
                return self.fail(NodeEnd::BadNode, why);
            }
        }
        match crate::gpu_mode::begin(&self.order, group, self.root) {
            Ok(lease) => self.gpu_lease = lease,
            Err(e) => {
                return self.fail(
                    NodeEnd::BadNode,
                    format!("managed GPU admission failed: {e}"),
                );
            }
        }
        self.rapl_start = crate::energy::RaplSnapshot::capture();
        if self.order.params.prolog.is_empty() {
            self.start_job();
        } else {
            self.start_prolog(0);
        }
    }

    fn make_group(&mut self) -> io::Result<()> {
        let alloc = self.info.alloc.nodes[self.rank].clone();
        let params = self.order.params.clone();
        self.gpus = Gpus::new(
            &self.info.peers[self.rank].devices,
            &self.order.gpus,
            &self.order.slices,
            &alloc.devices,
            &self.info.gres_names,
            params.constrain_devices && self.root && self.order.cgroups.is_some(),
        );
        // A guest runs where nobody else wants to.
        self.niceness = self.info.alloc.guest.then_some(19);
        let specialized = self.specialized();
        let cpus = self.order.topology.application_cpus(
            &alloc,
            self.info.select,
            self.info.spec.res.specialization(),
            params.specialization.as_ref(),
        )?;
        if specialized {
            if !params.constrain_cores
                || !self.order.cgroups.as_ref().is_some_and(|tree| tree.cpuset)
                || alloc.application.is_some()
                    && (!self.info.spec.res.exclusive
                        || self.info.alloc.guest
                        || self.info.spec.tasks.overcommit
                        || self.info.spec.res.gpu_consent().is_some())
            {
                return Err(io::Error::other(
                    "specialization requires an exclusive override and enforced cpuset",
                ));
            }
            self.affinity.clone_from(&cpus);
        }
        if let Some(policy) = self.info.spec.res.socket_placement() {
            let topology = &self.order.topology;
            let selected = cpus.clone();
            if policy.gpu_sockets != 0 {
                let mut identities = std::collections::BTreeSet::new();
                for f in &self.order.gpus {
                    if !crate::gpu::numbers(f).is_some_and(|dev| identities.insert(dev)) {
                        return Err(io::Error::other("missing or duplicate physical GPU device"));
                    }
                }
            }
            if !topology.verified_packages
                || selected.len() != alloc.usable_cpus() as usize
                || self.info.alloc.guest
                || self.info.spec.tasks.overcommit
                || self.info.spec.res.gpu_consent().is_some()
            {
                return Err(io::Error::other(
                    "missing or incompatible CPU package evidence",
                ));
            }
            let free = topology
                .cores
                .iter()
                .map(|list| {
                    list.iter()
                        .copied()
                        .filter(|c| selected.contains(c))
                        .collect::<Vec<_>>()
                })
                .filter(|c| !c.is_empty())
                .collect::<Vec<_>>();
            let room = super::bind::Room {
                tasks: alloc.tasks,
                per_task: self.info.spec.res.cpus_per_task.unwrap_or(1),
                cpus: alloc.usable_cpus(),
                topology,
                free: &free,
            };
            super::bind::socket_masks(
                &super::bind::Kind::Sockets,
                &room,
                policy.tasks,
                self.info.spec.res.one_thread_per_core,
            )
            .map_err(io::Error::other)?;
            self.gpus
                .socket_groups(
                    topology,
                    &self.info.peers[self.rank].devices,
                    &self.info.spec.res,
                    &selected,
                )
                .map_err(io::Error::other)?;
            self.affinity = selected;
        }
        let Some(tree) = self.order.cgroups.clone() else {
            if params.constrain_cores {
                self.affinity = cpus;
            }
            return Ok(());
        };
        let group = tree.job(self.info.run.job.0, self.info.run.attempt)?;
        // Kept at once, so that it is removed whatever happens next.
        self.group = Some(group.clone());
        self.note_watching();
        group.share(&tree);
        // A fork bomb in one job, or in every one, leaves the node its processes.
        let threads = std::fs::read_to_string("/proc/sys/kernel/threads-max");
        if tree.pids
            && let Some(threads) = threads.ok().and_then(|t| t.trim().parse().ok())
        {
            let cpus = self.order.topology.cores.iter().map(Vec::len).sum();
            group.set(
                "pids.max",
                &most_tasks(alloc.usable_cpus(), cpus, threads).to_string(),
            )?;
        }
        // The kernel runs an idle group only when nothing else wants a core, which is better
        // than any niceness.
        if self.info.alloc.guest && tree.cpu && group.set("cpu.idle", "1").is_ok() {
            self.niceness = None;
        }
        if params.constrain_ram && tree.memory && alloc.mem_mb > 0 {
            let share = |percent: f32| {
                let mb = alloc.mem_mb as f64 * f64::from(percent) / 100.0;
                ((mb * f64::from(1_u32 << 20)) as u64).to_string()
            };
            group.set("memory.max", &share(params.allowed_ram_percent))?;
            let swap = if params.constrain_swap {
                params.allowed_swap_percent
            } else {
                0.0
            };
            // A kernel without swap has no such file, and needs no limit.
            if let Err(e) = group.set("memory.swap.max", &share(swap))
                && e.kind() != io::ErrorKind::NotFound
            {
                return Err(e);
            }
        }
        if params.constrain_cores {
            let list: Vec<String> = cpus.iter().map(ToString::to_string).collect();
            if tree.cpuset && !list.is_empty() {
                group.set("cpuset.cpus", &list.join(","))?;
                if specialized {
                    let mask = std::fs::read_to_string(group.0.join("cpuset.cpus.effective"))?;
                    if crate::hardware::cpu_list(mask.trim()) != cpus {
                        return Err(io::Error::other(
                            "kernel did not grant the exact specialized CPU set",
                        ));
                    }
                }
            } else {
                if tree.cpu && alloc.cpus > 0 {
                    let quota = u64::from(alloc.cpus) * 100_000;
                    group.set("cpu.max", &format!("{quota} 100000"))?;
                }
                self.affinity = cpus;
            }
        }
        if params.constrain_devices && self.root {
            if self
                .equipment
                .as_ref()
                .is_some_and(crate::equipment::Claim::maps_slices)
            {
                crate::equipment::mig::fence(group.dir()?.as_fd(), &self.order.slices)?;
            }
            let denied = self.gpus.denied();
            if !denied.is_empty() {
                purr_sys::bpf::deny_devices(group.dir()?.as_fd(), &denied)
                    .map_err(|e| io::Error::new(e.kind(), format!("cannot fence off GPUs: {e}")))?;
            }
        }
        Ok(())
    }

    pub(super) fn specialized(&self) -> bool {
        self.info.spec.res.specialization().is_some()
            || self.info.alloc.nodes[self.rank].application.is_some()
            || self
                .order
                .params
                .specialization
                .as_ref()
                .is_some_and(|p| !p.site.is_empty())
    }

    pub(super) fn start_job(&mut self) {
        if !self.order.params.plugins.is_empty() {
            match self.site_hooks(purr_core::plugin::Hook::JobStart, None, None) {
                Ok(changes) => self.plugin_env = changes,
                Err(why) => return self.fail(NodeEnd::BadJob, why.to_string()),
            }
        }
        if let Err(why) = self.spank_start_job() {
            return self.fail(NodeEnd::BadJob, why.to_string());
        }
        self.ready = true;
        self.sample_at = self.next_sample();
        if self.rank == 0 && self.tenant.is_none() {
            self.make_outcome_file();
        }
        match self.info.spec.kind {
            JobKind::Batch if self.rank == 0 => self.start_batch(),
            // `srun` may tell the others only once the first node has started. If it never
            // comes, the first node or the controller ends the job.
            JobKind::Run if self.rank == 0 => self.attach_by = Some(Instant::now() + ATTACH),
            JobKind::Run | JobKind::Batch | JobKind::Alloc => {}
        }
        for (message, fds) in std::mem::take(&mut self.early) {
            self.client_arrived(message, fds);
        }
    }

    /// Gives up on the job before or while it starts.
    pub(super) fn fail(&mut self, end: NodeEnd, why: String) {
        let why = shorten(why);
        log(&why);
        self.end = end;
        self.note.get_or_insert(why);
        if self.exit.success() {
            self.exit = Exit { code: 1, signal: 0 };
        }
        self.end_job(None);
    }
}
