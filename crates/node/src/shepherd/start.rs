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
        if let Err(e) = self.make_group() {
            return self.fail(NodeEnd::BadNode, format!("cannot set up the cgroup: {e}"));
        }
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
        let cpus = || {
            self.order
                .topology
                .cpus_of(&alloc.cores, alloc.cpus, self.info.select)
        };
        let Some(tree) = self.order.cgroups.clone() else {
            if params.constrain_cores {
                self.affinity = cpus();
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
                &most_tasks(alloc.cpus, cpus, threads).to_string(),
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
            let cpus = cpus();
            let list: Vec<String> = cpus.iter().map(ToString::to_string).collect();
            if tree.cpuset && !list.is_empty() {
                group.set("cpuset.cpus", &list.join(","))?;
            } else {
                if tree.cpu && alloc.cpus > 0 {
                    let quota = u64::from(alloc.cpus) * 100_000;
                    group.set("cpu.max", &format!("{quota} 100000"))?;
                }
                self.affinity = cpus;
            }
        }
        if params.constrain_devices && self.root {
            let denied = self.gpus.denied();
            if !denied.is_empty() {
                purr_sys::bpf::deny_devices(group.dir()?.as_fd(), &denied)
                    .map_err(|e| io::Error::new(e.kind(), format!("cannot fence off GPUs: {e}")))?;
            }
        }
        Ok(())
    }

    pub(super) fn start_job(&mut self) {
        self.ready = true;
        self.sample_at = self.next_sample();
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
