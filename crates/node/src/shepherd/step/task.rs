//! One task of a step: starting its process, what it says before its program takes over, and
//! how it ends.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use purr_core::job::{Exit, JobState, NodeEnd, StepId};
use purr_core::spec::JobKind;
use purr_core::step::{FromStep, StepNode, TaskUsage};
use purr_sys::process::Exited;
use purr_sys::spawn::{self, Command, Identity, Note, Stage, Stream};
use rustix::fs::FileType;

use super::stdio::{Target, Wire, candidates, parents, pattern_of, pipe, target};
use super::{Failed, Input, Output, Placed, Sink, Step, Task, c_string, node_trouble};
use crate::cgroup::Group;
use crate::env::Env;
use crate::pattern::{self, Names};
use crate::shepherd::{Shepherd, Source, log, reason, shorten};

/// The resource number of the limit on open files.
const OPEN_FILES: u32 = 7;

impl Shepherd {
    /// Keep the shepherd's higher descriptor limit out of tasks and their plugins.
    pub(in crate::shepherd) fn task_limits(&self) -> Vec<(u32, u64)> {
        let mut limits = self.info.spec.rlimits.clone();
        if let Some(files) = self.open_files
            && !limits.iter().any(|l| l.0 == OPEN_FILES)
        {
            limits.push((OPEN_FILES, files));
        }
        limits
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "one call, from the loop over the tasks"
    )]
    pub(super) fn start_task(
        &mut self,
        serial: u32,
        step: &mut Step,
        here: StepNode,
        rank: u32,
        env: &Env,
        direct: bool,
        terminal: Option<&OwnedFd>,
        shared: &mut [Option<OwnedFd>; 3],
        share: bool,
        placed: Placed,
        keep: Option<BorrowedFd<'_>>,
    ) -> Result<(), Failed> {
        let plan = &step.plan;
        let number = match plan.id {
            StepId::Batch => None,
            StepId::Num(n) => Some(n),
        };
        let names = Names {
            job: self.info.run.job.0,
            step: number,
            array: self.info.array.map(|a| (a.base.0, a.task)),
            node: &self.info.peers[self.rank].name,
            node_index: here.rank,
            task: rank,
            user: &self.user,
            name: &self.info.spec.name,
            restart: self.info.run.attempt,
        };
        let mut wires = Vec::with_capacity(3);
        let mut ours: [Option<OwnedFd>; 3] = [None, None, None];
        let mut shares = [false; 3];
        // Files that we write to, to put labels before the lines.
        let labels = plan.tasks.label && number.is_some();
        let mut files: [Option<Option<File>>; 3] = [None, None, None];
        // A file that other nodes write to as well is emptied here.
        let mut emptied = false;
        for stream in 0..3 {
            let wire = match terminal {
                // Only the first task has the terminal; the others are heard by no one.
                Some(_) if rank == 0 => Wire::Terminal,
                _ => {
                    // exhaustive-ok: Option<&OwnedFd> with rank == 0 guard
                    let found = match plan.tasks.pty {
                        Some(_) => Target::Nowhere,
                        None => target(plan, stream, &names),
                    };
                    match found {
                        Target::Client if direct => Wire::Passed(stream),
                        Target::Client if step.client.is_some() => {
                            let (mine, theirs) = pipe(usize::from(stream == 0))?;
                            ours[stream] = Some(mine);
                            Wire::Fd(theirs)
                        }
                        Target::Client | Target::Nowhere if stream == 0 => {
                            Wire::Read(c"/dev/null".to_owned())
                        }
                        Target::Client | Target::Nowhere => Wire::Write {
                            path: c"/dev/null".to_owned(),
                            truncate: false,
                            dirs: Vec::new(),
                            through: None,
                        },
                        Target::Stdout => Wire::Stdout,
                        Target::File(_) if stream > 0 && shared[stream].is_some() => {
                            let regular = |fd: &&OwnedFd| {
                                let kind = rustix::fs::fstat(fd).map(|s| s.st_mode);
                                kind.is_ok_and(|m| FileType::from_raw_mode(m).is_file())
                            };
                            let file = shared[stream].as_ref().filter(|_| labels);
                            let file = file.filter(regular);
                            if let Some(file) = file.map(OwnedFd::try_clone).transpose()? {
                                let (mine, theirs) = pipe(0)?;
                                ours[stream] = Some(mine);
                                files[stream] = Some(Some(File::from(file)));
                                Wire::Fd(theirs)
                            } else {
                                Wire::Shared(stream)
                            }
                        }
                        Target::File(path) if stream == 0 => Wire::Read(c_string(path)?),
                        Target::File(path) => {
                            let pattern = pattern_of(&plan.stdio, stream).unwrap_or_default();
                            shares[stream] = share && !pattern::varies_by_task(pattern);
                            // Where nodes share a file, only the first empties it.
                            let first = self.rank == 0 || pattern::varies_by_node(pattern);
                            let truncate = !plan.stdio.append.unwrap_or(false) && first;
                            emptied |= truncate
                                && plan.layout.len() > 1
                                && !pattern::varies_by_node(pattern);
                            let mut through = None;
                            if labels && path != "/dev/null" {
                                let (mine, theirs) = pipe(0)?;
                                ours[stream] = Some(mine);
                                files[stream] = Some(None);
                                through = Some(theirs);
                            }
                            Wire::Write {
                                truncate,
                                dirs: parents(&path),
                                path: c_string(path)?,
                                through,
                            }
                        }
                    }
                }
            };
            wires.push(wire);
        }
        let (strings, [pid_entry, tmp_entry]) = env.strings(["SLURM_TASK_PID", "TMPDIR"]);
        // With `--multi-prog` each task has its own, and the arguments of the step after it.
        let argv = match &plan.programs {
            Some(programs) => {
                let mine = programs.argv(rank);
                let mut argv = mine.ok_or_else(|| io::Error::other("no program for this task"))?;
                argv.extend(plan.argv.iter().skip(1).cloned());
                Cow::Owned(argv)
            }
            None => match plan.sent_program(&self.info.peers[self.rank].name) {
                Some(program) => {
                    let mut argv = plan.argv.clone();
                    if let Some(first) = argv.first_mut() {
                        *first = program;
                    }
                    Cow::Owned(argv)
                }
                None => Cow::Borrowed(&plan.argv[..]),
            },
        };
        let Some(command) = argv.first() else {
            return Err(io::Error::other("no command").into());
        };
        let mut program = candidates(command, env.get("PATH"))?;
        // As `srun` does for its command: in the working directory if `PATH` has none.
        if plan.programs.is_some() && !command.contains('/') {
            program.push(c_string(format!("./{command}"))?);
        }
        let args = argv
            .iter()
            .map(|a| c_string(a.as_str()))
            .collect::<io::Result<_>>()?;
        let cred = &self.info.spec.cred;
        let limits = self.task_limits();
        let group = step.group.as_ref().map(Group::dir).transpose();
        let group = group.map_err(node_trouble)?;
        let prolog = self.order.params.task_prolog.as_deref().map(c_string);
        let prolog = prolog.transpose()?;
        let user_prolog = plan.extras.task_prolog.as_deref().map(c_string);
        let user_prolog = user_prolog.transpose()?;
        let mut stdio = Vec::with_capacity(3);
        for wire in &wires {
            stdio.push(match wire {
                Wire::Passed(i) => Stream::Fd(step.passed[*i].as_fd()),
                Wire::Fd(fd) => Stream::Fd(fd.as_fd()),
                Wire::Shared(i) => match &shared[*i] {
                    Some(fd) => Stream::Fd(fd.as_fd()),
                    None => Stream::Stdout,
                },
                Wire::Terminal => match terminal {
                    Some(fd) => Stream::Fd(fd.as_fd()),
                    None => Stream::Stdout,
                },
                Wire::Read(path) => Stream::Read(path.clone()),
                Wire::Write {
                    path,
                    truncate,
                    dirs,
                    through,
                } => Stream::Write {
                    path: path.clone(),
                    truncate: *truncate,
                    dirs: dirs.clone(),
                    through: through.as_ref().map(AsFd::as_fd),
                },
                Wire::Stdout => Stream::Stdout,
            });
        }
        let Ok(stdio) = <[Stream<'_>; 3]>::try_from(stdio) else {
            return Err(io::Error::other("three streams").into());
        };
        let mut request = Command {
            program,
            args,
            env: strings,
            dir: c_string(plan.cwd.as_str())?,
            stdio,
            user: self.root.then(|| Identity {
                uid: cred.uid,
                gid: cred.gid,
                groups: self.groups.clone(),
            }),
            umask: plan.umask,
            limits,
            cpus: placed.cpus,
            memory: placed.memory,
            niceness: self.niceness,
            cgroup: group.as_ref().map(AsFd::as_fd),
            terminal: matches!(wires[0], Wire::Terminal),
            pid_entry,
            tmp_entry: tmp_entry.filter(|_| plan.id == StepId::Batch),
            // Slurm says it once on each node.
            no_dir_message: if rank == here.first_task {
                format!("slurmstepd: error: couldn't chdir to `{}': ", plan.cwd).into_bytes()
            } else {
                Vec::new()
            },
            exec_message: format!("slurmstepd: error: execve(): {command}: ").into_bytes(),
            read_back: plan.id == StepId::Batch && self.info.spec.tail > 0,
            view: self.view.as_ref(),
            prolog: prolog.as_deref(),
            user_prolog: user_prolog.as_deref(),
            announce: placed.announce,
            keep,
        };
        // Revalidate after any site hooks, immediately before the only
        // operation that can create a process for this shell.
        if let Some(slot) = step.plan.extras.rank_slot
            && !self.live_slot(slot, true)
        {
            return Err(io::Error::other("the selected rank has ended").into());
        }
        let packet;
        if let Some(bundle) = plan.oci(&self.info.spec) {
            self.check_oci(plan).map_err(io::Error::other)?;
            let runtime = self
                .order
                .params
                .oci_runtime
                .as_deref()
                .ok_or_else(|| io::Error::other("OCI runtime missing"))?;
            let group = step
                .group
                .as_ref()
                .ok_or_else(|| io::Error::other("OCI step cgroup missing"))?;
            let work = self.dir.join(format!("oci-{serial}-{rank}"));
            packet = crate::oci::stage(
                &mut request,
                bundle,
                runtime,
                group,
                &work,
                plan.id == StepId::Batch,
            )?;
            request.keep = Some(packet.as_fd());
        }
        let child = if let Some(pin) = plan.extras.debug_pin {
            let slot = plan
                .extras
                .rank_slot
                .ok_or_else(|| io::Error::other("missing debug rank"))?;
            let runtime = self.debug_runtime(slot, pin)?;
            request.cpus = runtime.cpus();
            let (child, debug) = runtime.spawn(&request)?;
            step.debug = Some(debug);
            step.debug_check = Some(std::time::Instant::now());
            child
        } else {
            spawn::spawn(&request).map_err(node_trouble)?
        };
        let binding = if step.group.is_some() && step.plan.extras.rank_slot.is_none() {
            let previous = step.tasks.last().map(|t| &t.binding);
            super::rank::Binding::new(request.cpus, request.memory, env, previous)
        } else {
            super::rank::Binding::default()
        };
        drop(wires);
        // Tasks that write to one file get the descriptor the first one opened. Other nodes
        // are only told to write to it once this one says that it has started.
        let mut notes = Vec::new();
        if shares.contains(&true) || emptied {
            // Until the files are open, or nothing more comes for a while.
            let mut before = usize::MAX;
            while notes.len() != before && !notes.iter().any(|n| matches!(n, Note::Opened)) {
                before = notes.len();
                if !spawn::notes(&child.status, true, &mut notes)? {
                    break;
                }
            }
        }
        let mut told = Vec::new();
        for note in notes {
            match note {
                Note::Stdout(fd) if shares[1] => {
                    let ours = files[1].is_some().then(|| fd.try_clone()).transpose()?;
                    told.extend(ours.map(Note::Stdout));
                    shared[1] = Some(fd);
                }
                Note::Stderr(fd) if shares[2] => {
                    let ours = files[2].is_some().then(|| fd.try_clone()).transpose()?;
                    told.extend(ours.map(Note::Stderr));
                    shared[2] = Some(fd);
                }
                other => told.push(other),
            }
        }
        let task = step.tasks.len();
        let pidfd = (self.watcher.add(&child.pidfd, Source::Exit)?, child.pidfd);
        let status = (
            self.watcher
                .add(&child.status, Source::Status(serial, task))?,
            child.status,
        );
        let [input, out, err] = ours;
        let mut output = [None, None];
        for (slot, (stream, pipe)) in output.iter_mut().zip([out, err].into_iter().enumerate()) {
            if let Some(pipe) = pipe {
                let token = self
                    .watcher
                    .add(&pipe, Source::Output(serial, task, stream))?;
                *slot = Some(Output {
                    token,
                    pipe,
                    sink: files[stream + 1].take().map_or(Sink::Client, Sink::File),
                    partial: Vec::new(),
                    mid_line: false,
                });
            }
        }
        let input = input.map(|pipe| Input {
            token: self.watcher.reserve(Source::Input(serial, task)),
            pipe,
            queue: VecDeque::new(),
            closing: false,
            watched: false,
        });
        step.tasks.push(Task {
            rank,
            pid: child.pid,
            binding,
            pidfd: Some(pidfd),
            status: Some(status),
            exit: None,
            used: None,
            output,
            input,
        });
        for note in told {
            self.heard_from_task(step, task, note);
        }
        Ok(())
    }

    /// Passes on what a task says before its program takes over.
    fn heard_from_task(&mut self, step: &mut Step, task: usize, note: Note) {
        let note = match note {
            Note::Stdout(fd) => (step.opened(&mut self.watcher, task, 0, fd)).map(Note::Stdout),
            Note::Stderr(fd) => (step.opened(&mut self.watcher, task, 1, fd)).map(Note::Stderr),
            note => Some(note),
        };
        if let Some(note) = note {
            self.note_from_task(step, note);
        }
    }

    pub(in crate::shepherd) fn status_ready(&mut self, serial: u32, task: usize) {
        let Some(mut step) = self.steps.remove(&serial) else {
            return;
        };
        self.read_status(&mut step, task);
        self.steps.insert(serial, step);
    }

    fn read_status(&mut self, step: &mut Step, task: usize) {
        let Some((token, status)) = step.tasks.get_mut(task).and_then(|t| t.status.take()) else {
            return;
        };
        let mut notes = Vec::new();
        if spawn::notes(&status, false, &mut notes).unwrap_or(false) {
            if let Some(t) = step.tasks.get_mut(task) {
                t.status = Some((token, status));
            }
        } else {
            self.watcher.remove(token, &status);
        }
        for note in notes {
            self.heard_from_task(step, task, note);
        }
    }

    /// Acts on what a task said before its program took over.
    fn note_from_task(&mut self, step: &mut Step, note: Note) {
        let batch = step.plan.id == StepId::Batch;
        // The batch script speaks for a batch job, step 0 for one of `srun`.
        let job_step =
            batch || (self.info.spec.kind == JobKind::Run && step.plan.id == StepId::Num(0));
        match note {
            Note::Stderr(fd) => {
                let file = File::from(fd);
                // A notice must never wait: a pipe that nobody empties would hold us.
                if batch && file.metadata().is_ok_and(|m| m.is_file()) {
                    step.notice.get_or_insert(file);
                }
            }
            // Only asked of the batch script, whose output ends the job's record.
            Note::Readable(fd) => self.output = Some(File::from(fd)),
            Note::Stdout(_) | Note::Opened => {}
            // Whatever a task cannot set up or start is built from what the job asked for,
            // except that the node provides its cgroup.
            Note::Failed(stage, e) => {
                let stream = match stage {
                    Stage::Stdin => Some(0),
                    Stage::Stdout => Some(1),
                    Stage::Stderr => Some(2),
                    Stage::Setup
                    | Stage::Cgroup
                    | Stage::Exec
                    | Stage::CpuBind
                    | Stage::MemBind => None,
                };
                let text = match stream.and_then(|s| pattern_of(&step.plan.stdio, s)) {
                    Some(path) => format!("cannot open {path}: {}", reason(&e)),
                    None if stream.is_some() => {
                        format!(
                            "cannot open the output file in {}: {}",
                            step.plan.cwd,
                            reason(&e)
                        )
                    }
                    None if stage == Stage::Exec => {
                        let command = step.plan.argv.first().map_or("", String::as_str);
                        format!("cannot execute {command}: {}", reason(&e))
                    }
                    None if stage == Stage::CpuBind => {
                        format!("cannot bind task CPUs: {}", reason(&e))
                    }
                    None if stage == Stage::MemBind => {
                        format!("cannot bind task memory: {}", reason(&e))
                    }
                    None if stage == Stage::Setup && step.plan.extras.debug_pin.is_some() => {
                        format!(
                            "cannot enter the pinned rank runtime with its owner and limits ({})",
                            reason(&e)
                        )
                    }
                    None if stage == Stage::Cgroup => {
                        format!("cannot enter the job's cgroup: {}", reason(&e))
                    }
                    None => format!("cannot set up the task: {}", reason(&e)),
                };
                let text = shorten(text);
                log(&text);
                // Of a program that cannot be started the task has said so itself.
                if !batch && stage != Stage::Exec {
                    let line = format!("slurmstepd: error: {text}\n");
                    step.tell(&mut self.watcher, self.rank, &line);
                }
                if job_step {
                    let end = match stage {
                        Stage::Cgroup => node_trouble(e).end,
                        Stage::Setup
                        | Stage::Stdin
                        | Stage::Stdout
                        | Stage::Stderr
                        | Stage::Exec
                        | Stage::CpuBind
                        | Stage::MemBind => NodeEnd::BadJob,
                    };
                    if self.end == NodeEnd::Ended {
                        self.end = end;
                    }
                    self.note.get_or_insert(text);
                }
            }
        }
    }

    pub(in crate::shepherd) fn task_exited(&mut self, pid: u32, exited: Exited, io: (u64, u64)) {
        let found = self.steps.iter().find_map(|(serial, step)| {
            let task = step
                .tasks
                .iter()
                .position(|t| t.pid == pid && t.exit.is_none())?;
            Some((*serial, task))
        });
        let Some((serial, task)) = found else {
            for step in self.steps.values_mut() {
                if let Some(at) = step.epilogs.iter().position(|e| e.0 == pid) {
                    let (_, token, pidfd) = step.epilogs.swap_remove(at);
                    self.watcher.remove(token, &pidfd);
                    // Of `--task-epilog`, whoever asked for it is told.
                    let status = match exited.signal {
                        0 => exited.code,
                        signal => 128 + signal,
                    };
                    if step.own_epilog && status != 0 {
                        let line =
                            format!("slurmstepd: error: TaskEpilog failed status={status}\n");
                        step.tell(&mut self.watcher, self.rank, &line);
                    }
                }
            }
            return;
        };
        let Some(mut step) = self.steps.remove(&serial) else {
            return;
        };
        self.read_status(&mut step, task);
        let exit = if let Some(debug) = step.debug.take() {
            step.debug_check = None;
            let (code, signal) = debug.result().unwrap_or((1, 0));
            Exit { code, signal }
        } else {
            Exit {
                code: exited.code,
                signal: exited.signal,
            }
        };
        step.used.user_us += exited.user_us;
        step.used.sys_us += exited.sys_us;
        step.used.max_rss_kb = step.used.max_rss_kb.max(exited.max_rss_kb);
        step.used.read_bytes += io.0;
        step.used.write_bytes += io.1;
        step.exit = step.exit.worst(exit);
        if !exit.success() && self.order.params.soak.is_some() {
            self.tell_daemon(crate::proto::FromShepherd::TaskFailed);
        }
        let mut failed = false;
        if let Some(t) = step.tasks.get_mut(task) {
            t.exit = Some(exit);
            t.binding = super::rank::Binding::default();
            t.used = Some(TaskUsage {
                task: t.rank,
                cpu_us: exited.user_us + exited.sys_us,
                rss_kb: exited.max_rss_kb,
                read_bytes: io.0,
                write_bytes: io.1,
                ..TaskUsage::default()
            });
            if let Some((token, pidfd)) = t.pidfd.take() {
                self.watcher.remove(token, &pidfd);
            }
            let rank = t.rank;
            step.send(&mut self.watcher, &FromStep::TaskExit { task: rank, exit });
            failed = !exit.success() && step.plan.tasks.kill_on_bad_exit && step.kill.is_none();
        }
        self.steps.insert(serial, step);
        if failed {
            self.stop_step(serial, JobState::Failed);
        }
    }
}
