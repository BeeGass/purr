//! Running a plugin for one question: the question is its standard input, and its answer is what
//! it writes on its standard output before it ends.

use std::ffi::OsString;
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Seek, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use purr_core::plugin::Hook;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::OFlags;
use rustix::process::{Pid, Signal};

use crate::answer::Answer;

#[cfg(test)]
mod tests;

/// Why a plugin gave no answer.
#[derive(Debug, PartialEq, Eq)]
pub enum Failure {
    /// It could not be started.
    NotRun(String),
    /// It ended without success, with this status.
    Ended(String),
    /// It took longer than this.
    Late(Duration),
    /// What it wrote is no answer.
    Rubbish(String),
}

impl std::error::Error for Failure {}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotRun(why) => write!(f, "could not be run: {why}"),
            Self::Ended(how) => write!(f, "failed: {how}"),
            Self::Late(time) => write!(f, "did not answer within {} s", time.as_secs_f64()),
            Self::Rubbish(why) => write!(f, "gave no answer that can be read: {why}"),
        }
    }
}

/// How a plugin is started.
#[derive(Clone, Copy, Debug)]
pub struct Launch<'a> {
    /// The program and its arguments.
    pub command: &'a [String],
    /// Its whole environment; without one it has ours.
    pub env: Option<&'a [(OsString, OsString)]>,
    /// The directory it runs in; without one ours.
    pub dir: Option<&'a Path>,
    /// In a process group of its own, which is killed with it.
    pub group: bool,
}

/// A plugin that has been asked.
#[derive(Debug)]
pub struct Running {
    child: Child,
    pidfd: OwnedFd,
    output: ChildStdout,
    read: Vec<u8>,
    /// Nothing more will come on its output.
    closed: bool,
    /// The most that it may write.
    most: usize,
    group: bool,
    /// Its status has been taken, so its pid may be somebody else's.
    reaped: bool,
}

impl Running {
    /// Starts the program with the question as its input. What it writes to standard error
    /// goes to ours.
    pub fn start(launch: &Launch<'_>, question: &str, most: usize) -> io::Result<Self> {
        let Some((program, args)) = launch.command.split_first() else {
            return Err(io::Error::other("no program is named"));
        };
        // A file in memory: writing the question never waits for the program to read it.
        let mut input = File::from(purr_sys::os::scratch_file("question")?);
        input.write_all(question.as_bytes())?;
        input.write_all(b"\n")?;
        input.rewind()?;
        let mut command = Command::new(program);
        command
            .args(args)
            .stdin(input)
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        if let Some(env) = launch.env {
            command.env_clear().envs(env.iter().map(|(k, v)| (k, v)));
        }
        if let Some(dir) = launch.dir {
            command.current_dir(dir);
        }
        if launch.group {
            command.process_group(0);
        }
        let mut child = command.spawn()?;
        let watched = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("no output"))
            .and_then(|output| {
                rustix::fs::fcntl_setfl(&output, OFlags::NONBLOCK)?;
                let pid = Pid::from_child(&child);
                Ok((output, purr_sys::os::process_end(pid)?))
            });
        let (output, pidfd) = match watched {
            Ok(watched) => watched,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
        };
        Ok(Self {
            child,
            pidfd,
            output,
            read: Vec::new(),
            closed: false,
            most,
            group: launch.group,
            reaped: false,
        })
    }

    /// Its process id.
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Becomes readable when it has ended.
    pub fn ended(&self) -> BorrowedFd<'_> {
        self.pidfd.as_fd()
    }

    /// Ends it, with what is left of its process group.
    pub fn kill(&mut self) {
        if self.reaped {
            return;
        }
        let pid = Pid::from_child(&self.child);
        // It can only fail if there is nothing left to kill.
        let _ = if self.group {
            rustix::process::kill_process_group(pid, Signal::KILL)
        } else {
            rustix::process::kill_process(pid, Signal::KILL)
        };
    }

    /// Reads what it has written so far. False once that is more than it may.
    fn drain(&mut self) -> bool {
        let mut chunk = [0; 4096];
        while !self.closed {
            match self.output.read(&mut chunk) {
                Ok(0) => self.closed = true,
                Ok(n) if self.read.len() + n > self.most => return false,
                Ok(n) => self.read.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => self.closed = true,
            }
        }
        true
    }

    /// Its answer to `hook` once it has ended and has been waited for, whoever waited for it:
    /// `failure` says how it ended if not with success.
    pub fn finish(mut self, failure: Option<String>, hook: Hook) -> Result<Answer, Failure> {
        self.reaped = true;
        if !self.drain() {
            return Err(self.too_much());
        }
        if let Some(how) = failure {
            return Err(Failure::Ended(how));
        }
        answer(&self.read, hook)
    }

    fn too_much(&self) -> Failure {
        Failure::Rubbish(format!("more than {} bytes", self.most))
    }
}

/// The single nonempty answer line from a one-shot plugin, including one launched
/// with the credentials and cgroup of a task.
pub fn answer(bytes: &[u8], hook: Hook) -> Result<Answer, Failure> {
    let text = std::str::from_utf8(bytes).map_err(|_| Failure::Rubbish("not UTF-8".to_owned()))?;
    let mut lines = text.lines().filter(|l| !l.trim().is_empty());
    let Some(line) = lines.next() else {
        return Err(Failure::Rubbish("nothing was written".to_owned()));
    };
    if lines.next().is_some() {
        return Err(Failure::Rubbish("more than one line".to_owned()));
    }
    Answer::read(line, hook).map_err(Failure::Rubbish)
}

impl Drop for Running {
    fn drop(&mut self) {
        if !self.reaped {
            self.kill();
            let _ = self.child.wait();
        }
    }
}

/// Asks a program once and waits for it, for at most `timeout`. It may write no more than
/// `most` bytes.
pub fn once(
    launch: &Launch<'_>,
    question: &str,
    hook: Hook,
    most: usize,
    timeout: Duration,
) -> Result<Answer, Failure> {
    let mut running =
        Running::start(launch, question, most).map_err(|e| Failure::NotRun(e.to_string()))?;
    let deadline = Instant::now() + timeout;
    loop {
        match running.child.try_wait() {
            Ok(Some(status)) => {
                let failure = (!status.success()).then(|| status.to_string());
                return running.finish(failure, hook);
            }
            Ok(None) => {}
            Err(e) => return Err(Failure::NotRun(e.to_string())),
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(Failure::Late(timeout));
        }
        {
            let mut fds = vec![PollFd::new(&running.pidfd, PollFlags::IN)];
            if !running.closed {
                fds.push(PollFd::new(&running.output, PollFlags::IN));
            }
            let left = Timespec::try_from(left).ok();
            // Whatever wakes it, the loop looks again.
            let _ = poll(&mut fds, left.as_ref());
        }
        if !running.drain() {
            return Err(running.too_much());
        }
    }
}
