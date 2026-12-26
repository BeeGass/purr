//! Starting a step on this node: the batch script of a run, the environment its tasks see and
//! the CPUs each of them is bound to.

use std::collections::{BTreeSet, VecDeque};
use std::io::{self, Write};
use std::path::Path;
use std::time::Instant;

use purr_core::job::{JobState, NodeEnd, StepId};
use purr_core::jobenv::{job_env, run_length};
use purr_core::spec::{JobKind, TaskOptions};
use purr_core::step::StepNode;
use purr_net::paths;
use purr_sys::spawn::Identity;

use super::stdio::open_terminal;
use super::{Failed, Feed, Placed, Plan, Step, Terminal, node_trouble};
use crate::env::Env;
use crate::gpu::Held;
use crate::shepherd::{Shepherd, Source, bind, input, now, reason, span, throwaway};
use crate::spool;

impl Shepherd {
    pub(in crate::shepherd) fn start_batch(&mut self) {
        let spec = std::sync::Arc::clone(&self.info.spec);
        let path = self.dir.join(spool::SCRIPT);
        let written = self.write_script(&path).and_then(|()| {
            let text = path.to_str().map(str::to_owned);
            text.ok_or_else(|| io::Error::other("the spool directory is not valid UTF-8"))
        });
        let script = match written {
            Ok(script) => script,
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
            argv: std::iter::once(script).chain(spec.argv.clone()).collect(),
            cwd: spec.cwd.clone(),
            env: self.order.launch.env.clone(),
            umask: spec.umask,
            stdio: spec.stdio.clone(),
            tasks: TaskOptions::default(),
            layout: vec![StepNode {
                rank: self.rank as u32,
                first_task: 0,
                tasks: 1,
                cpus: alloc.cpus,
            }],
            cpus_per_task: spec.res.cpus_per_task,
            limit: None,
            overlap: false,
        };
        let mut step = Step::new(plan, None, Vec::new());
        step.held = self.gpus.held().to_vec();
        self.serial += 1;
        if let Err((end, why)) = self.start_step(self.serial, step) {
            self.fail(end, why);
        }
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
        if own_job {
            env.forget_job();
        }
        // Where the job was submitted from is known to sbatch alone; `-D` does not change it.
        let submitted = ["SLURM_SUBMIT_DIR", "SLURM_SUBMIT_HOST"]
            .map(|name| env.get(name).map(|value| (name, value.to_vec())));
        env.extend(job_env(info, Some(self.rank)));
        for (name, value) in submitted.into_iter().flatten() {
            env.set(name, value);
        }
        env.set("SLURM_JOB_USER", &self.user);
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
        step.deadline = step
            .plan
            .limit
            .filter(|l| !l.is_unlimited())
            .map(|l| Instant::now() + span(l));
        let started = match step.plan.here(self.rank) {
            Some(here) => self.start_tasks(serial, &mut step, here),
            None => Ok(()),
        };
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
        if let Some(job) = &self.group {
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
        if self.info.spec.throwaway && self.view.is_none() {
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
            self.view = Some(throwaway::make(&spec.cwd, &scratch, bytes, owner.as_ref())?);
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
        let env = self.step_env(&step.plan, &step.held, here);
        let placed = self.place(step, here);
        let mut shared = [None, None, None];
        let slave = terminal.as_ref().map(|(_, slave)| slave);
        for (index, placed) in (0..here.tasks).zip(placed) {
            let rank = here.first_task + index;
            let mut env = env.clone();
            if step.plan.id != StepId::Batch {
                env.set("SLURM_PROCID", rank.to_string());
                env.set("SLURM_LOCALID", index.to_string());
            }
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

    /// Where each task of a step runs on this node, as `--cpu-bind` says. The batch script has
    /// the job's CPUs.
    fn place(&mut self, step: &mut Step, here: StepNode) -> Vec<Placed> {
        let unbound = || Placed {
            cpus: self.affinity.clone(),
            announce: None,
        };
        let tasks = 0..here.tasks;
        if step.plan.id == StepId::Batch {
            return tasks.map(|_| unbound()).collect();
        }
        let env = Env::from_block(&step.plan.env);
        let value = env.get("SLURM_CPU_BIND").unwrap_or_default();
        let binding = bind::parse(&String::from_utf8_lossy(value));
        let alloc = &self.info.alloc.nodes[self.rank];
        let topology = &self.order.topology;
        let job = topology.cpus_of(&alloc.cores, alloc.cpus, self.info.select);
        // Steps that hold their share keep others off their CPUs.
        let taken: BTreeSet<usize> = self
            .steps
            .values()
            .filter(|s| !s.recorded && !s.plan.overlap && !step.plan.overlap)
            .flat_map(|s| s.bound.iter().copied())
            .collect();
        let free: Vec<Vec<usize>> = topology
            .cores
            .iter()
            .map(|core| {
                let usable = |c: &usize| job.contains(c) && !taken.contains(c);
                core.iter().copied().filter(usable).collect::<Vec<_>>()
            })
            .filter(|core| !core.is_empty())
            .collect();
        let room = bind::Room {
            tasks: here.tasks,
            per_task: step.plan.cpus_per_task.unwrap_or(1),
            cpus: here.cpus,
            threads: u32::from(topology.threads),
            free: &free,
            job: &job,
        };
        // Unlike Slurm we run what cannot be bound unbound and say so: the variable may come
        // from around the job, and nothing is lost on the job's CPUs.
        let sets = bind::assign(&binding.kind, &room).unwrap_or_else(|why| {
            let line = format!("slurmstepd: warning: {why}: the tasks are not bound\n");
            step.tell(&mut self.watcher, self.rank, &line);
            None
        });
        step.bound = sets.iter().flatten().flatten().copied().collect();
        let node = &self.info.peers[self.rank].name;
        let placed = tasks.map(|index| {
            let bound = sets.as_ref().and_then(|s| s.get(index as usize));
            let cpus = bound.map_or_else(|| self.affinity.clone(), Vec::clone);
            let announce = binding.verbose.then(|| {
                let rank = here.first_task + index;
                let shown = if cpus.is_empty() { &job } else { &cpus };
                [
                    format!("cpu-bind=MASK - {node}, task {rank:2} {index:2} [").into_bytes(),
                    format!("]: mask {} set\n", bind::mask(shown)).into_bytes(),
                ]
            });
            Placed { cpus, announce }
        });
        placed.collect()
    }
}
