//! A task hook uses the same launcher as a task, with its identity, groups,
//! cgroup, limits, affinity and filesystem view. It gets no task descriptors.

use std::fs::File;
use std::io::{self, Read, Seek, Write};
use std::os::fd::AsFd;
use std::time::{Duration, Instant};

use purr_core::plugin::{Hook, Plugin};
use purr_plugin::{Answer, run};
use purr_sys::process;
use purr_sys::spawn::{self, Command, Identity, Stream};
use rustix::event::{PollFd, PollFlags, Timespec, poll};

use super::{ANSWER, Env, Shepherd, Step, span};
use crate::cgroup::Group;
use crate::shepherd::step::c_string;

impl Shepherd {
    /// Runs `TaskInit` and `TaskPostFork` SPANK phases before launching a task when native
    /// `task_hooks` executes.
    ///
    /// # Errors
    /// Returns an `io::Error` if an active `plugstack.conf` fails validation or a required
    /// plugin aborts or fails.
    pub(super) fn spank_task_hook_env(
        &self,
        step: &Step,
        rank: u32,
        env: &mut Env,
    ) -> io::Result<()> {
        self.spank_task_start(step, rank, env)
    }

    pub(super) fn ask_as_task(
        &self,
        step: &Step,
        cpus: &[usize],
        env: &Env,
        plugin: &Plugin,
        question: &str,
    ) -> io::Result<Answer> {
        let mut input = File::from(purr_sys::os::scratch_file("question")?);
        writeln!(input, "{question}")?;
        input.rewind()?;
        let (read, write) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC)?;
        rustix::io::ioctl_fionbio(&read, true)?;
        let args = plugin.command.iter().map(|s| c_string(s.as_str()));
        let args = args.collect::<io::Result<Vec<_>>>()?;
        let program = args
            .first()
            .ok_or_else(|| io::Error::other("missing program"))?;
        let cred = &self.info.spec.cred;
        if !self.root && cred.uid != rustix::process::geteuid().as_raw() {
            return Err(io::Error::other("the node cannot assume this user"));
        }
        let group = step.group.as_ref().map(Group::dir).transpose()?;
        let (strings, [pid_entry]) = env.strings(["SLURM_TASK_PID"]);
        let child = spawn::spawn(&Command {
            program: vec![program.clone()],
            args,
            env: strings,
            dir: c_string(step.plan.cwd.as_str())?,
            stdio: [
                Stream::Fd(input.as_fd()),
                Stream::Fd(write.as_fd()),
                Stream::Write {
                    path: c"/dev/null".to_owned(),
                    truncate: false,
                    dirs: Vec::new(),
                    through: None,
                },
            ],
            user: self.root.then(|| Identity {
                uid: cred.uid,
                gid: cred.gid,
                groups: self.groups.clone(),
            }),
            umask: step.plan.umask,
            limits: self.task_limits(),
            cpus: cpus.to_vec(),
            memory: None,
            niceness: self.niceness,
            cgroup: group.as_ref().map(AsFd::as_fd),
            terminal: false,
            pid_entry,
            tmp_entry: None,
            no_dir_message: Vec::new(),
            exec_message: Vec::new(),
            read_back: false,
            view: self.view.as_ref(),
            prolog: None,
            user_prolog: None,
            announce: None,
            keep: None,
        })?;
        drop(write);
        let output = receive(&child, File::from(read), span(plugin.timeout));
        // A process left behind must not hold the pipe or the step open. Until the
        // direct child is reaped, its process group cannot be somebody else's.
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort cleanup of plugin process group before reaping child
        let _ = process::kill(-(child.pid as i32), libc::SIGKILL);
        if output.is_err() {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort pidfd kill of failed plugin child
            let _ = rustix::process::pidfd_send_signal(&child.pidfd, rustix::process::Signal::KILL);
        }
        // After a timeout the shepherd will collect the child if it is still ending.
        let ended = process::reap(child.pid)?;
        let output = output?;
        let status = ended.ok_or_else(|| io::Error::other("no exit status"))?;
        if status.code != 0 || status.signal != 0 {
            return Err(io::Error::other(format!(
                "exit {}:{}",
                status.code, status.signal
            )));
        }
        run::answer(&output, Hook::TaskStart).map_err(io::Error::other)
    }
}

/// Read while the program writes, without waiting for a descendant to close the pipe.
fn receive(child: &spawn::Child, mut pipe: File, timeout: Duration) -> io::Result<Vec<u8>> {
    let deadline = Instant::now() + timeout;
    let mut output = Vec::new();
    let mut closed = false;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "task plugin timed out",
            ));
        }
        let ended = {
            let mut fds = [
                PollFd::new(&child.pidfd, PollFlags::IN),
                PollFd::new(&pipe, PollFlags::IN),
            ];
            let count = if closed { 1 } else { 2 };
            match poll(&mut fds[..count], Timespec::try_from(left).ok().as_ref()) {
                Ok(_) => !fds[0].revents().is_empty(),
                Err(rustix::io::Errno::INTR) => continue,
                Err(e) => return Err(e.into()),
            }
        };
        let mut buf = [0; 4096];
        while !closed {
            match pipe.read(&mut buf) {
                Ok(0) => closed = true,
                Ok(n) if output.len() + n > ANSWER => {
                    return Err(io::Error::other("answer exceeds 1 MiB"));
                }
                Ok(n) => output.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        if ended {
            return Ok(output);
        }
    }
}
