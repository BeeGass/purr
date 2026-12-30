//! How a step ends: it is stopped and then killed, the task epilog runs, and its record goes
//! into the report.

use std::io;
use std::os::fd::AsFd;
use std::time::{Duration, Instant};

use purr_core::job::{JobState, NodeEnd, Step as Record, StepId};
use purr_core::spec::{JobKind, WarnSignal};
use purr_core::step::FromStep;
use purr_sys::spawn::{self, Command, Identity, Stream};

use super::{Step, c_string};
use crate::cgroup::Group;
use crate::shepherd::client::PATIENCE;
use crate::shepherd::{AGAIN, Kill, Shepherd, Source, log, now, shorten};

/// How long output is still collected once the processes of a step are gone.
const DRAIN: Duration = Duration::from_secs(1);
/// How long the task epilog may take: it is meant to be brief.
const EPILOG: Duration = Duration::from_secs(5);

impl Shepherd {
    /// Ends a step: SIGCONT and SIGTERM now, SIGKILL after the grace time.
    pub(in crate::shepherd) fn stop_step(&mut self, serial: u32, cause: JobState) {
        let kill = self.grace();
        self.stop_step_with(serial, cause, kill, None);
    }

    /// The same, with the signal of `--signal` if there is one, and SIGKILL when told.
    pub(in crate::shepherd) fn stop_step_with(
        &mut self,
        serial: u32,
        cause: JobState,
        kill: Kill,
        warn: Option<WarnSignal>,
    ) {
        let script_only =
            warn.is_some_and(|w| w.batch_only) && self.info.spec.kind == JobKind::Batch;
        let Some(step) = self.steps.get_mut(&serial) else {
            return;
        };
        if step.recorded || step.holder {
            return;
        }
        step.cause.get_or_insert(cause);
        step.kill.get_or_insert(kill);
        step.signal(libc::SIGCONT);
        let signal = warn.map_or(libc::SIGTERM, |w| w.signal);
        if !script_only {
            step.signal(signal);
        } else if step.plan.id == StepId::Batch {
            self.signal_script(signal);
        }
    }

    pub(in crate::shepherd) fn check_steps(&mut self, now: Instant) {
        let parents = self.fence_rank_shells();
        let serials: Vec<u32> = self.steps.keys().copied().collect();
        for serial in serials {
            self.check_step(serial, now, parents.contains(&serial));
        }
    }

    fn check_step(&mut self, serial: u32, now: Instant, has_shell: bool) {
        let frozen = self.frozen.is_some();
        // Retain the parent's cgroup until children have completed cleanup,
        // including their own epilogs. No descendant can hold a shell alive
        // after the target task has gone.
        let Some(step) = self.steps.get_mut(&serial) else {
            return;
        };
        if step.waiting || step.recorded || step.holder {
            return;
        }
        step.prune_x11_timeouts(&mut self.watcher, now);
        if step.pmi.is_some() && step.all_exited() {
            // The PMI server served the tasks, which are over.
            self.end_pmi(serial);
            return self.check_step(serial, now, has_shell);
        }
        if step.kill.is_none() && !frozen && step.deadline.is_some_and(|d| d <= now) {
            let id = step.plan.id;
            let text = self.notice(id, "DUE TO TIME LIMIT");
            self.tell(serial, &text);
            return self.stop_step(serial, JobState::Timeout);
        }
        let mut stuck = false;
        if let Some(kill) = &mut step.kill
            && now >= kill.again
        {
            kill.again = now + AGAIN;
            stuck = now >= kill.give_up;
            step.signal(libc::SIGKILL);
        }
        if step.all_exited() {
            if let Some(until) = step.epilog_until {
                return self.check_epilogs(serial, until, now);
            }
            if step.drain_until.is_none() {
                // What the tasks left behind goes now, unless the step is being ended anyway.
                if step.kill.is_none() {
                    step.signal(libc::SIGKILL);
                }
                step.drain_until = Some(now + DRAIN);
            }
            let late = step.drain_until.is_some_and(|d| d <= now);
            let alive = step.alive();
            if !alive && !has_shell && (!step.output_open() || late) {
                // That of `--task-epilog` runs first.
                let own = step.plan.extras.task_epilog.clone();
                let all = self.order.params.task_epilog.clone();
                step.own_epilog = own.is_some();
                step.next_epilog = all.clone().filter(|_| step.own_epilog);
                return match own.or(all) {
                    Some(epilog) => self.start_epilogs(serial, &epilog, now),
                    None => self.record(serial),
                };
            }
            if alive && late && step.kill.is_none() {
                step.signal(libc::SIGKILL);
            }
        }
        if stuck {
            self.give_up();
        }
    }

    /// Runs the task epilog, once for each task of the step, after they and what they left
    /// behind are gone.
    fn start_epilogs(&mut self, serial: u32, path: &str, now: Instant) {
        let Some(mut step) = self.steps.remove(&serial) else {
            return;
        };
        step.drain_until = None;
        step.epilog_until = Some(now + EPILOG);
        for index in 0..step.tasks.len() {
            let started = self.epilog(&step, path, index).and_then(|child| {
                let token = self.watcher.add(&child.pidfd, Source::Exit)?;
                Ok((child.pid, token, child.pidfd))
            });
            match started {
                Ok(epilog) => step.epilogs.push(epilog),
                Err(e) => log(format!("cannot run the task epilog {path}: {e}")),
            }
        }
        self.steps.insert(serial, step);
    }

    /// The task epilog of one task, run as the task was, with its environment.
    fn epilog(&self, step: &Step, path: &str, index: usize) -> io::Result<spawn::Child> {
        let none = || io::Error::other("no tasks here");
        let here = step.plan.here(self.rank).ok_or_else(none)?;
        let task = step.tasks.get(index).ok_or_else(none)?;
        let mut env = self.step_env(&step.plan, &step.held, here);
        self.apply_site_env(step, &mut env);
        if step.plan.id != StepId::Batch {
            env.set("SLURM_PROCID", task.rank.to_string());
            env.set("SLURM_LOCALID", index.to_string());
        }
        env.set("SLURM_TASK_PID", task.pid.to_string());
        let (strings, []) = env.strings([]);
        let program = c_string(path)?;
        let cred = &self.info.spec.cred;
        let group = step.group.as_ref().map(Group::dir).transpose()?;
        let quiet = || Stream::Write {
            path: c"/dev/null".to_owned(),
            truncate: false,
            dirs: Vec::new(),
            through: None,
        };
        spawn::spawn(&Command {
            program: vec![program.clone()],
            args: vec![program],
            env: strings,
            dir: c_string(step.plan.cwd.as_str())?,
            stdio: [Stream::Read(c"/dev/null".to_owned()), quiet(), quiet()],
            user: self.root.then(|| Identity {
                uid: cred.uid,
                gid: cred.gid,
                groups: self.groups.clone(),
            }),
            umask: step.plan.umask,
            limits: self.info.spec.rlimits.clone(),
            cpus: self.affinity.clone(),
            memory: None,
            niceness: self.niceness,
            cgroup: group.as_ref().map(AsFd::as_fd),
            terminal: false,
            pid_entry: None,
            tmp_entry: None,
            no_dir_message: Vec::new(),
            exec_message: Vec::new(),
            read_back: false,
            view: self.view.as_ref(),
            prolog: None,
            user_prolog: None,
            announce: None,
            keep: None,
        })
    }

    /// Waits for the task epilog, ends what takes too long or stays behind, and then the step
    /// is over.
    fn check_epilogs(&mut self, serial: u32, until: Instant, now: Instant) {
        let Some(step) = self.steps.get_mut(&serial) else {
            return;
        };
        if step.epilogs.is_empty() {
            step.signal(libc::SIGKILL);
            if !step.alive() {
                step.own_epilog = false;
                return match step.next_epilog.take() {
                    Some(epilog) => self.start_epilogs(serial, &epilog, now),
                    None => self.record(serial),
                };
            }
            step.epilog_until = Some(now + Duration::from_millis(5));
        } else if until <= now {
            for &(pid, ..) in &step.epilogs {
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort kill of epilog process group
                let _ = purr_sys::process::kill(-(pid as i32), libc::SIGKILL);
            }
            step.signal(libc::SIGKILL);
            step.epilog_until = Some(now + AGAIN);
        }
    }

    /// Takes the record of a step that is over and tells its client.
    fn record(&mut self, serial: u32) {
        let Some(mut step) = self.steps.remove(&serial) else {
            return;
        };
        for task in 0..step.tasks.len() {
            if step.plan.oci(&self.info.spec).is_some() {
                // Only these fixed names under the protected run directory.
                // Never follow user-controlled entries out of the work area.
                let rank = step.tasks[task].rank;
                let work = self.dir.join(format!("oci-{serial}-{rank}"));
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort OCI work-dir cleanup
                let _ = std::fs::remove_file(work.join("config.json"));
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort OCI work-dir cleanup
                let _ = std::fs::remove_dir(work.join("state"));
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort OCI work-dir cleanup
                let _ = std::fs::remove_dir(work);
            }
            for stream in 0..2 {
                while step.read_output(&mut self.watcher, task, stream) {}
                step.close_output(&mut self.watcher, task, stream);
            }
            if let Some(input) = step.tasks[task].input.take() {
                self.watcher.remove(input.token, &input.pipe);
            }
        }
        let rank = step.first_rank(self.rank);
        while step.read_terminal(&mut self.watcher, rank) {}
        if let Some(terminal) = step.terminal.take() {
            self.watcher.remove(terminal.token, &terminal.master);
        }
        step.close_feed(&mut self.watcher);
        step.close_x11(&mut self.watcher);

        let mut usage = step.used;
        usage.measurements.get_or_insert_default();
        if let Some(measured) = &step.measured {
            measured.save(&mut usage);
        }
        usage.max_rss_kb = usage.max_rss_kb.max(step.sampled_kb);
        let oom = step
            .group
            .as_ref()
            .map_or(0, |group| group.finish_usage(&mut usage));
        let job = self.info.run.job;
        let id = step.plan.id;
        if oom > 0 {
            let events = if oom > 1 { "events" } else { "event" };
            let name = match id {
                StepId::Batch => "batch".to_owned(),
                StepId::Num(n) => n.to_string(),
            };
            let text = format!(
                "slurmstepd: error: Detected {oom} oom_kill {events} in StepId={job}.{name}. \
                 Some of the step tasks have been OOM Killed.\n"
            );
            step.tell(&mut self.watcher, self.rank, &text);
        }
        if !self.order.params.plugins.is_empty()
            && let Err(why) = self.site_hooks(
                purr_core::plugin::Hook::StepEnd,
                Some(&step),
                Some(step.exit),
            )
        {
            log(&why);
            self.note.get_or_insert_with(|| shorten(why.to_string()));
            if step.exit.success() {
                step.exit.code = 1;
            }
        }
        let state = if oom > 0 {
            JobState::OutOfMemory
        } else if let Some(cause) = step.cause {
            cause
        } else if step.exit.success() {
            JobState::Completed
        } else {
            JobState::Failed
        };
        let here = step.plan.here(self.rank);
        self.phases.finished(serial, state == JobState::Completed);
        self.records.push(Record {
            id,
            // Slurm limits neither, but the report has to fit in a message.
            name: shorten(step.plan.name.clone()),
            start: step.start,
            end: now(),
            exit: step.exit,
            state,
            tasks: here.map_or(0, |n| n.tasks),
            cpus: here.map_or(0, |n| n.cpus),
            nodes: 1,
            usage,
        });
        // The batch script speaks for a batch job, all tasks for an `srun` job.
        let is_job = match self.info.spec.kind {
            JobKind::Batch => id == StepId::Batch,
            JobKind::Run => id == StepId::Num(0),
            JobKind::Alloc => false,
        };
        if is_job {
            self.exit = self.exit.worst(step.exit);
            if oom > 0 && self.end == NodeEnd::Ended {
                self.end = NodeEnd::OutOfMemory;
            }
            let by_itself = self.end == NodeEnd::Ended && self.ending.is_none();
            if by_itself && self.ended_with_all(step.exit) {
                self.end = NodeEnd::Lost;
            }
        }
        let end = match state {
            JobState::Timeout => NodeEnd::TimeLimit,
            JobState::OutOfMemory => NodeEnd::OutOfMemory,
            JobState::Pending
            | JobState::Running
            | JobState::Suspended
            | JobState::Completed
            | JobState::Cancelled
            | JobState::Failed
            | JobState::NodeFail
            | JobState::Preempted
            | JobState::BootFail
            | JobState::Deadline => self.end,
        };
        let ended = FromStep::Ended {
            exit: step.exit,
            end,
            note: self.note.clone(),
        };
        step.send(&mut self.watcher, &ended);
        for (serial, client) in step.audience.leave() {
            self.dismiss(serial, client, PATIENCE);
        }
        if let Some(group) = step.group.take()
            && let Err(e) = group.remove()
        {
            log(format!("cannot remove {}: {e}", group.0.display()));
        }
        step.recorded = true;
        step.drain_until = None;
        // A step on several nodes holds its share until its client has heard from all.
        if step.plan.layout.len() == 1 {
            step.claim.clear();
        }
        if step.client.is_some() {
            self.steps.insert(serial, step);
        }
        if is_job {
            self.end_job(None);
        }
        self.serve_queue();
    }
}
