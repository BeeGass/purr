//! Starting a step on this node: the batch script of a run, the environment its tasks see and
//! the CPUs each of them is bound to.

use std::collections::VecDeque;
use std::io::{self, Write};
use std::os::fd::AsFd;
use std::path::Path;
use std::time::Instant;

use purr_core::job::{JobState, NodeEnd, StepId};
use purr_core::jobenv::{job_env, run_length};
use purr_core::spec::{JobKind, TaskOptions};
use purr_core::step::StepNode;
use purr_net::paths;
use purr_sys::spawn::Identity;
use std::sync::Arc;

use super::stdio::open_terminal;
use super::{Failed, Feed, Plan, Step, Terminal, node_trouble};
use crate::env::Env;
use crate::gpu::Held;
use crate::shepherd::{Shepherd, Source, input, now, reason, span, temporary, throwaway};
use crate::spool;

impl Shepherd {
    pub(in crate::shepherd) fn start_batch(&mut self) {
        let spec = std::sync::Arc::clone(&self.info.spec);
        let path = self.dir.join(spool::SCRIPT);
        let written = if self.tenant.is_some() {
            Ok(std::iter::once("/run/batch".to_owned())
                .chain(spec.argv.clone())
                .collect())
        } else {
            self.write_script(&path)
                .and_then(|()| self.batch_argv(&path))
        };
        let argv = match written {
            Ok(argv) => argv,
            Err(e) => {
                // The script becomes its owner's, whose quota may not allow it.
                let end = match e.kind() {
                    io::ErrorKind::QuotaExceeded => NodeEnd::BadJob,
                    _ => NodeEnd::BadNode,
                };
                return self.fail(end, format!("cannot write the batch script: {e}"));
            }
        };
        let alloc = &self.info.alloc.nodes[self.rank];
        let plan = Plan {
            id: StepId::Batch,
            name: "batch".to_owned(),
            argv,
            cwd: spec.cwd.clone(),
            env: self.order.launch.env.clone(),
            umask: spec.umask,
            stdio: spec.stdio.clone(),
            tasks: TaskOptions::default(),
            layout: vec![StepNode {
                rank: self.rank as u32,
                first_task: 0,
                tasks: 1,
                cpus: alloc.usable_cpus(),
            }],
            cpus_per_task: spec.res.cpus_per_task,
            limit: None,
            overlap: false,
            extras: Arc::default(),
            programs: None,
        };
        let mut step = Step::new(plan, None, Vec::new());
        step.held = self.gpus.held().to_vec();
        self.serial += 1;
        if let Err((end, why)) = self.start_step(self.serial, step) {
            self.fail(end, why);
        }
    }

    /// Prepare an empty directory only. The unprivileged helper reads and
    /// materializes the user's paths after identity and limits are in force.
    fn batch_argv(&self, path: &Path) -> io::Result<Vec<String>> {
        use std::os::unix::fs::DirBuilderExt;
        let spec = &self.info.spec;
        let text = |p: &Path| {
            p.to_str()
                .map(str::to_owned)
                .ok_or_else(|| io::Error::other("a batch launch path is not valid UTF-8"))
        };
        let mut args = Vec::new();
        if let Some((_, pin)) = spec.labels.iter().find(|l| l.0 == purr_net::bundle::LABEL) {
            let dir = self.dir.join("inputs");
            std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
            let fd = std::fs::File::open(&dir)?;
            rustix::fs::fchmod(&fd, rustix::fs::Mode::RWXU)?;
            if self.root {
                let uid = rustix::process::Uid::from_raw(spec.cred.uid);
                let gid = rustix::process::Gid::from_raw(spec.cred.gid);
                rustix::fs::fchown(&fd, Some(uid), Some(gid))?;
            }
            args.extend([
                text(&std::env::current_exe()?)?,
                "bundle-exec".into(),
                pin.clone(),
                text(&dir)?,
            ]);
        }
        args.push(text(path)?);
        args.extend(spec.argv.clone());
        Ok(args)
    }

    fn write_script(&self, path: &Path) -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let script = self.order.launch.script.as_deref().unwrap_or_default();
        let mut file = spool::create(path, 0o500)?;
        file.write_all(script)?;
        file.set_permissions(std::fs::Permissions::from_mode(0o500))?;
        if self.root {
            let cred = &self.info.spec.cred;
            let uid = rustix::process::Uid::from_raw(cred.uid);
            let gid = rustix::process::Gid::from_raw(cred.gid);
            rustix::fs::fchown(&file, Some(uid), Some(gid))?;
        }
        Ok(())
    }

    /// What all tasks of a step on this node see.
    pub(super) fn step_env(&self, plan: &Plan, held: &[Held], here: StepNode) -> Env {
        let info = &self.info;
        let batch = plan.id == StepId::Batch;
        let own_job = batch || (info.spec.kind == JobKind::Run && plan.id == StepId::Num(0));
        let mut env = Env::from_block(&plan.env);
        env.forget_step();
        // The libraries of a program that was sent here are beside it.
        let node = &self.info.peers[self.rank].name;
        if plan.extras.program.as_ref().is_some_and(|p| p.libraries)
            && let Some(program) = plan.sent_program(node)
        {
            let mut path = format!("{program}_libs").into_bytes();
            if let Some(old) = env.get("LD_LIBRARY_PATH").filter(|o| !o.is_empty()) {
                path.push(b':');
                path.extend_from_slice(old);
            }
            env.set("LD_LIBRARY_PATH", path);
        }
        if own_job {
            env.forget_job();
        }
        // Where the job was submitted from is known to sbatch alone; `-D` does not change it.
        let submitted = ["SLURM_SUBMIT_DIR", "SLURM_SUBMIT_HOST"]
            .map(|name| env.get(name).map(|value| (name, value.to_vec())));
        let per_gpu = env.get("SLURM_CPUS_PER_GPU").map(<[u8]>::to_vec);
        env.unset("SLURM_CORE_SPEC");
        env.unset("SLURM_THREAD_SPEC");
        env.extend(job_env(info, Some(self.rank)));
        if !own_job {
            if let Some(value) = per_gpu {
                env.set("SLURM_CPUS_PER_GPU", value);
                env.unset("SLURM_CPUS_PER_TASK");
            } else if plan.cpus_per_task.is_some() {
                env.unset("SLURM_CPUS_PER_GPU");
            }
        }
        for (name, value) in submitted.into_iter().flatten() {
            env.set(name, value);
        }
        env.set("SLURM_JOB_USER", &self.user);
        // Only the first node has the file that the report takes along.
        match &self.outcome_file {
            Some(path) => env.set("PURR_OUTCOME", path.as_os_str().as_encoded_bytes()),
            None => env.unset("PURR_OUTCOME"),
        }
        if self.order.run_dir != Path::new(paths::SYSTEM_RUN_DIR) {
            env.set(
                paths::RUN_DIR_VAR,
                self.order.run_dir.as_os_str().as_encoded_bytes(),
            );
        }
        env.set("SLURM_TASK_PID", "");
        let name = &info.peers[self.rank].name;
        if let StepId::Num(number) = plan.id {
            if let Some(group) = purr_sys::user::group_name(info.spec.cred.gid) {
                env.set("SLURM_JOB_GROUP", group);
            }
            let nodes: Vec<&str> = plan
                .layout
                .iter()
                .filter_map(|n| info.peers.get(n.rank as usize))
                .map(|p| p.name.as_str())
                .collect();
            let count = plan.layout.len().to_string();
            let tasks = plan.ntasks().to_string();
            let per_node = run_length(plan.layout.iter().map(|n| n.tasks));
            let index = plan.layout.iter().position(|n| n.rank == here.rank);
            let ids: Vec<String> = (here.first_task..here.first_task + here.tasks)
                .map(|i| i.to_string())
                .collect();
            for (key, value) in [
                ("SLURM_STEP_ID", number.to_string()),
                ("SLURM_STEPID", number.to_string()),
                ("SLURM_STEP_NODELIST", purr_core::hostlist::compress(&nodes)),
                ("SLURM_STEP_NUM_NODES", count.clone()),
                ("SLURM_STEP_NUM_TASKS", tasks.clone()),
                ("SLURM_STEP_TASKS_PER_NODE", per_node.clone()),
                ("SLURM_NNODES", count),
                ("SLURM_NTASKS", tasks.clone()),
                ("SLURM_NPROCS", tasks),
                ("SLURM_TASKS_PER_NODE", per_node),
                ("SLURM_NODEID", index.unwrap_or(0).to_string()),
                ("SLURM_GTIDS", ids.join(",")),
                ("SLURM_CPUS_ON_NODE", here.cpus.to_string()),
                ("SLURM_UMASK", format!("{:04o}", plan.umask)),
                ("SRUN_DEBUG", "3".to_owned()),
            ] {
                env.set(key, value);
            }
            if let Some(n) = plan.cpus_per_task {
                env.set("SLURM_CPUS_PER_TASK", n.to_string());
            }
            if plan.tasks.label {
                env.set("SLURM_LABELIO", "1");
            }
            if plan.tasks.overcommit {
                env.set("SLURM_OVERCOMMIT", "1");
            }
            if let Some((rows, columns)) = plan.tasks.pty {
                env.set("SLURM_PTY_WIN_ROW", rows.to_string());
                env.set("SLURM_PTY_WIN_COL", columns.to_string());
            }
            self.gpus.variables(&mut env, Some(held));
        } else {
            for (key, value) in [
                ("ENVIRONMENT", "BATCH"),
                ("HOSTNAME", name.as_str()),
                ("SLURM_NODEID", "0"),
                ("SLURM_PROCID", "0"),
                ("SLURM_LOCALID", "0"),
                ("SLURM_GTIDS", "0"),
                ("SLURM_OOM_KILL_STEP", "0"),
            ] {
                env.set(key, value);
            }
            if env.get("TMPDIR").is_none_or(<[u8]>::is_empty) {
                env.set("TMPDIR", "/tmp");
            }
            self.gpus.variables(&mut env, None);
        }
        if self.order.params.private_tmp.is_some() {
            for name in ["TMPDIR", "TMP", "TEMP"] {
                env.set(name, "/tmp");
            }
        }
        for key in [
            "PURR_HARDWARE_PROFILE",
            "PURR_HARDWARE_LAYOUT",
            "PURR_ATTACHED_MIB",
            "PURR_CPU_LIMIT_UW",
            "PURR_GPU_LIMIT_UW",
        ] {
            env.unset(key);
        }
        if let Some(claim) = &self.equipment {
            claim.environment(&mut env);
        }
        if let Some(tenant) = &self.tenant {
            tenant.environment(&mut env);
        }
        if self.order.params.trace_phases {
            env.set(
                "TRACEPARENT",
                purr_core::trace::traceparent(&info.cluster, info.run, info.started),
            );
        }
        env
    }

    /// Starts the tasks of a step on this node and keeps the step. An error says whether the
    /// job or the node is at fault; what a task cannot do for itself it reports later.
    pub(in crate::shepherd) fn start_step(
        &mut self,
        serial: u32,
        mut step: Step,
    ) -> Result<(), (NodeEnd, String)> {
        step.start = now();
        self.check_oci(&step.plan)
            .map_err(|why| (NodeEnd::BadJob, why.to_owned()))?;
        if self.info.spec.tenant.is_some() && self.tenant.is_none() {
            return Err((NodeEnd::BadNode, "missing tenant lease".into()));
        }
        if let Some(tenant) = &mut self.tenant {
            tenant
                .check(step.start)
                .map_err(|e| (NodeEnd::TimeLimit, e.to_string()))?;
            step.plan.cwd = "/work".into();
        }
        let here = step.plan.here(self.rank);
        step.holder = here.is_none();
        step.deadline = step
            .plan
            .limit
            .filter(|l| !l.is_unlimited() && !step.holder)
            .map(|l| Instant::now() + span(l));
        let mark = self.phases.mark();
        let started = match here {
            Some(here) => self.start_tasks(serial, &mut step, here),
            None => Ok(()),
        };
        if here.is_some() {
            self.phases
                .launched(serial, step.plan.id, mark, started.is_ok());
            if let Some(mark) = mark {
                let lag = purr_core::work::Symptom::Launch(step.plan.id, mark.elapsed_ms());
                if lag.exceeds(self.order.params.slow) {
                    self.tell_daemon(crate::proto::FromShepherd::Delayed(lag));
                }
            }
        }
        self.steps.insert(serial, step);
        if let Err(e) = started {
            // The tasks that did start are stopped again.
            self.stop_step(serial, JobState::Failed);
            let why = format!("cannot start the tasks: {}", reason(&e.error));
            return Err((e.end, why));
        }
        for (signal, scope) in std::mem::take(&mut self.owed) {
            self.signal(signal, scope);
        }
        Ok(())
    }

    fn start_tasks(&mut self, serial: u32, step: &mut Step, here: StepNode) -> Result<(), Failed> {
        let binding = if let Some(slot) = step.plan.extras.rank_slot {
            Some(self.prepare_rank_shell(slot, step, serial)?)
        } else {
            None
        };
        if let Some(job) = self.group.as_ref().filter(|_| binding.is_none()) {
            let name = match step.plan.id {
                StepId::Batch => "step_batch".to_owned(),
                StepId::Num(n) => format!("step_{n}"),
            };
            let group = job.child(&name).map_err(node_trouble)?;
            let memory = step.claim.iter().find(|c| c.rank == here.rank);
            if let Some(claim) = memory.filter(|c| c.mem_mb > 0)
                && self.order.params.constrain_ram
                && self.order.cgroups.as_ref().is_some_and(|t| t.memory)
            {
                let bytes = claim.mem_mb.saturating_mul(1 << 20);
                group
                    .set("memory.max", &bytes.to_string())
                    .map_err(node_trouble)?;
            }
            step.group = Some(group);
        }
        // Made for the first task of the job on this node; all of them see the same one.
        let private = self.order.params.private_tmp.as_ref();
        if self.info.spec.kind == JobKind::Run
            && self.info.spec.throwaway
            && (!self.root || self.group.is_none() || !private.is_some_and(|tmp| tmp.shm))
        {
            return Err(io::Error::other("a pool sandbox needs a privileged node, a job cgroup and private temporary storage").into());
        }
        if (self.info.spec.throwaway || private.is_some()) && self.view.is_none() {
            let spec = &self.info.spec;
            let owner = self.root.then(|| Identity {
                uid: spec.cred.uid,
                gid: spec.cred.gid,
                groups: self.groups.clone(),
            });
            let bytes = self.info.alloc.nodes[self.rank]
                .mem_mb
                .saturating_mul(1 << 20);
            let scratch = self.dir.join("view");
            let base = private
                .map(|policy| temporary::base(policy, &self.dir, &self.order.run_dir))
                .transpose()
                .map_err(|e| {
                    io::Error::other(format!("cannot provide private temporary storage: {e}"))
                })?;
            let tmp =
                private
                    .zip(base.as_deref())
                    .map(|(policy, base)| purr_sys::view::Temporary {
                        base,
                        shm: policy.shm,
                        var_tmp: policy.var_tmp,
                    });
            let overlay = spec.throwaway.then_some(spec.cwd.as_str());
            let mounted = self.phases.mark();
            let view = throwaway::make(overlay, &scratch, bytes, owner.as_ref(), tmp);
            self.phases.complete(
                mounted,
                purr_core::trace::Kind::Mount,
                Some(step.plan.id),
                view.is_ok(),
            );
            self.view = Some(view?);
        }
        if binding.is_none() {
            self.prepare_mpi(serial, step, here)?;
        }
        let terminal = match step.plan.tasks.pty {
            // Only the node of task zero has one.
            Some(size) if step.client.is_some() && here.first_task == 0 => {
                let owner = self.root.then_some(self.info.spec.cred.uid);
                Some(open_terminal(size, owner).map_err(node_trouble)?)
            }
            _ => None,
        };
        // A single task gets the client's descriptors and nothing is copied.
        let direct = step.passed.len() == 3
            && step.plan.ntasks() == 1
            && !step.plan.tasks.label
            && terminal.is_none();
        step.audience.direct = direct;
        let mut env = self.step_env(&step.plan, &step.held, here);
        if let Some(x11_spec) = step.plan.extras.x11 {
            let node_pos = step.plan.layout.iter().position(|n| n.rank == here.rank);
            let active = step.client.is_some()
                && node_pos
                    .is_some_and(|pos| x11_spec.target.matches_node(pos, step.plan.layout.len()));
            if active {
                let cred = &self.info.spec.cred;
                let owner_uid = if self.root {
                    cred.uid
                } else {
                    rustix::process::geteuid().as_raw()
                };
                let owner_gid = if self.root {
                    cred.gid
                } else {
                    rustix::process::getegid().as_raw()
                };
                let step_num = match step.plan.id {
                    StepId::Num(n) => n,
                    StepId::Batch => 0,
                };
                let hostname = self
                    .info
                    .peers
                    .get(self.rank)
                    .map_or("localhost", |p| p.name.as_str());
                let mux = crate::shepherd::x11_mux::StepX11Mux::start(
                    serial,
                    self.info.run.job.0,
                    step_num,
                    owner_uid,
                    owner_gid,
                    self.root,
                    hostname,
                    x11_spec,
                    &mut self.watcher,
                )
                .map_err(node_trouble)?;
                mux.apply_env(&mut env);
                step.x11 = Some(Box::new(mux));
            } else {
                crate::shepherd::x11_mux::clear_env(&mut env);
            }
        }
        if !self.order.params.plugins.is_empty() {
            step.plugin_env =
                self.site_hooks(purr_core::plugin::Hook::StepStart, Some(step), None)?;
            self.apply_site_env(step, &mut env);
        }
        let placed = if let Some(binding) = &binding {
            vec![binding.placement()]
        } else {
            self.place(step, here, &mut env)?
        };
        if let Some(lease) = self.gpu_lease.as_mut() {
            lease.check(true).map_err(node_trouble)?;
        }
        let mut shared = [None, None, None];
        let slave = terminal.as_ref().map(|(_, slave)| slave);
        for (index, placed) in (0..here.tasks).zip(placed) {
            let rank = here.first_task + index;
            let mut env = env.clone();
            if step.plan.id != StepId::Batch {
                env.set("SLURM_PROCID", rank.to_string());
                env.set("SLURM_LOCALID", index.to_string());
                if let Some(visible) = &placed.visible {
                    visible.apply(&mut env);
                }
            }
            // Plugins get no PMI sockets. Only the actual task may speak for this rank.
            if let Some(hca) = &placed.hca {
                hca.apply(&mut env);
            }
            if !self.order.params.plugins.is_empty() {
                self.task_hooks(step, rank, &placed.cpus, &mut env)?;
            }
            if let (Some(binding), Some(slot)) = (&binding, step.plan.extras.rank_slot) {
                binding.apply(&mut env, slot, step.plan.extras.debug_pin.is_some());
            }
            if let Some(consent) = self.info.spec.res.gpu_consent() {
                env.set("PURR_GPU_WORKLOAD", consent.class.name());
                if let Some(lease) = self.gpu_lease.as_mut() {
                    lease.check(false).map_err(node_trouble)?;
                    env.set("PURR_GPU_MODE", "mps");
                    lease.environment(&mut env, !step.held.is_empty());
                } else {
                    env.set("PURR_GPU_MODE", "mig");
                    for key in [
                        "CUDA_MPS_PIPE_DIRECTORY",
                        "CUDA_MPS_ACTIVE_THREAD_PERCENTAGE",
                        "CUDA_MPS_LOG_DIRECTORY",
                        "CUDA_MPS_PINNED_DEVICE_MEM_LIMIT",
                    ] {
                        env.unset(key);
                    }
                }
            }
            // Its own end of the socket to the PMI server is the task's alone.
            let socket = step.pmi.as_mut().and_then(|pmi| {
                let (socket, variables) = pmi.task(index);
                for (name, value) in variables {
                    env.set(name, value);
                }
                socket
            });
            let share = index == 0 && here.tasks > 1;
            self.start_task(
                serial,
                step,
                here,
                rank,
                &env,
                direct,
                slave,
                &mut shared,
                share,
                placed,
                socket.as_ref().map(AsFd::as_fd),
            )?;
        }
        if let Some((master, _)) = terminal {
            let token = self.watcher.add(&master, Source::Terminal(serial))?;
            step.terminal = Some(Terminal {
                token,
                master,
                queue: VecDeque::new(),
                watched: false,
            });
        }
        // Where the input is not simply theirs, we read what the client passed.
        let fed = step.terminal.is_some() || step.tasks.iter().any(|t| t.input.is_some());
        if !direct && fed && step.passed.len() == 3 {
            let pipe = input::copied(step.passed.swap_remove(0))?;
            let token = self.watcher.add(&pipe, Source::Feed(serial))?;
            step.feed = Some(Feed {
                pipe,
                token,
                watched: true,
            });
        }
        // The tasks have their own copies of the client's streams, which must reach their end
        // when the tasks do.
        step.passed.clear();
        Ok(())
    }
}
