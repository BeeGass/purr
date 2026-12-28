//! A plugin that the controller keeps running: its pipes, which are never waited for, and what
//! it has written so far.

use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};

use purr_net::poll::Poller;
use rustix::fs::OFlags;
use rustix::process::{Pid, PidfdFlags, Signal};

/// The longest answer: a changed script is at most 4 MiB, and escaping makes it longer.
const ANSWER: usize = 16 << 20;
/// What of a line on standard error is kept.
const COMPLAINT: usize = 4096;

/// Which of its descriptors a token stands for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Pipe {
    Input,
    Output,
    Errors,
    Ended,
}

pub(super) struct Process {
    child: Child,
    pidfd: OwnedFd,
    stdin: Option<ChildStdin>,
    stdout: ChildStdout,
    stderr: Option<ChildStderr>,
    /// The token of each [`Pipe`], in order.
    pub(super) tokens: [u64; 4],
    input: Vec<u8>,
    written: usize,
    /// Whether standard input is watched for room.
    waiting: bool,
    output: Vec<u8>,
    /// Up to where `output` has been looked at for the end of a line.
    scanned: usize,
    complaint: Vec<u8>,
}

fn nonblocking(fd: impl AsFd) -> io::Result<()> {
    Ok(rustix::fs::fcntl_setfl(fd, OFlags::NONBLOCK)?)
}

/// Reads what is there into `into`, up to `most` bytes in all. False at the end of the stream.
fn drain(from: &mut impl Read, into: &mut Vec<u8>, most: usize) -> bool {
    let mut chunk = [0; 16 << 10];
    loop {
        match from.read(&mut chunk) {
            Ok(0) => return false,
            // What is beyond is dropped: whoever reads it sees that it is too long.
            Ok(n) => into.extend_from_slice(&chunk[..n.min(most.saturating_sub(into.len()))]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return e.kind() == io::ErrorKind::WouldBlock,
        }
        if into.len() >= most {
            return true;
        }
    }
}

impl Process {
    /// Starts the program in a process group of its own and watches its pipes, with tokens
    /// from `first` on.
    pub(super) fn start(
        command: &[String],
        env: &[(OsString, OsString)],
        user: Option<(u32, u32)>,
        first: u64,
        poller: &Poller,
    ) -> io::Result<Self> {
        let (program, args) = command
            .split_first()
            .ok_or_else(|| io::Error::other("no program is named"))?;
        let mut command = Command::new(program);
        command
            .args(args)
            .env_clear()
            .envs(env.iter().map(|(k, v)| (k, v)))
            .current_dir("/")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        if let Some((uid, gid)) = user {
            command.uid(uid).gid(gid);
        }
        let mut child = command.spawn()?;
        let watched = Self::watch(&mut child, first, poller);
        match watched {
            Ok((pidfd, stdin, stdout, stderr)) => Ok(Self {
                child,
                pidfd,
                stdin: Some(stdin),
                stdout,
                stderr: Some(stderr),
                tokens: std::array::from_fn(|i| first + i as u64),
                input: Vec::new(),
                written: 0,
                waiting: false,
                output: Vec::new(),
                scanned: 0,
                complaint: Vec::new(),
            }),
            Err(e) => {
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort kill on watch failure cleanup
                let _ = child.kill();
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort reap after kill on watch failure cleanup
                let _ = child.wait();
                Err(e)
            }
        }
    }

    fn watch(
        child: &mut Child,
        first: u64,
        poller: &Poller,
    ) -> io::Result<(OwnedFd, ChildStdin, ChildStdout, ChildStderr)> {
        let none = || io::Error::other("a pipe is missing");
        let stdin = child.stdin.take().ok_or_else(none)?;
        let stdout = child.stdout.take().ok_or_else(none)?;
        let stderr = child.stderr.take().ok_or_else(none)?;
        nonblocking(&stdin)?;
        nonblocking(&stdout)?;
        nonblocking(&stderr)?;
        let pidfd = rustix::process::pidfd_open(Pid::from_child(child), PidfdFlags::empty())?;
        poller.add(&stdout, first + 1, false)?;
        poller.add(&stderr, first + 2, false)?;
        poller.add(&pidfd, first + 3, false)?;
        Ok((pidfd, stdin, stdout, stderr))
    }

    /// Queues a line for its standard input.
    pub(super) fn tell(&mut self, line: &str, poller: &Poller) -> io::Result<()> {
        self.input.extend_from_slice(line.as_bytes());
        self.input.push(b'\n');
        self.write(poller)
    }

    /// Writes what is queued, and watches for room if not all of it went.
    pub(super) fn write(&mut self, poller: &Poller) -> io::Result<()> {
        let Some(stdin) = &mut self.stdin else {
            return Err(io::ErrorKind::BrokenPipe.into());
        };
        while self.written < self.input.len() {
            match stdin.write(&self.input[self.written..]) {
                Ok(n) => self.written += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e),
            }
        }
        let left = self.written < self.input.len();
        if !left {
            self.input.clear();
            self.written = 0;
        }
        if left != self.waiting {
            poller.change(
                &*stdin,
                self.tokens[0],
                (false, self.waiting),
                (false, left),
            )?;
            self.waiting = left;
        }
        Ok(())
    }

    /// Reads what it has written. False once it has closed its output.
    pub(super) fn read(&mut self) -> bool {
        drain(&mut self.stdout, &mut self.output, ANSWER + 1)
    }

    /// The next line that is not blank, if one is complete. `Err` if a line is too long.
    pub(super) fn line(&mut self) -> Result<Option<String>, &'static str> {
        loop {
            let end = self.output[self.scanned..].iter().position(|&b| b == b'\n');
            let Some(end) = end.map(|at| at + self.scanned) else {
                self.scanned = self.output.len();
                if self.output.len() > ANSWER {
                    return Err("its answer is longer than 16 MiB");
                }
                return Ok(None);
            };
            let line: Vec<u8> = self.output.drain(..=end).take(end).collect();
            self.scanned = 0;
            let line = String::from_utf8(line).map_err(|_| "its answer is not UTF-8")?;
            if !line.trim().is_empty() {
                return Ok(Some(line));
            }
        }
    }

    /// Whether it has written more than blanks that no question was asked for.
    pub(super) fn has_unasked(&self) -> bool {
        self.output.iter().any(|b| !b.is_ascii_whitespace())
    }

    /// The lines it has written to standard error since the last call.
    pub(super) fn complaints(&mut self) -> Vec<String> {
        let Some(stderr) = &mut self.stderr else {
            return Vec::new();
        };
        let mut new = Vec::new();
        if !drain(stderr, &mut new, 64 << 10) {
            // Closed: the descriptor stays, but is not watched any more.
            self.stderr = None;
        }
        let mut lines = Vec::new();
        for byte in new {
            if byte == b'\n' {
                lines.push(String::from_utf8_lossy(&std::mem::take(&mut self.complaint)).into());
            } else if self.complaint.len() < COMPLAINT {
                self.complaint.push(byte);
            }
        }
        lines
    }

    /// The end of its standard error that has no end of line.
    pub(super) fn last_complaint(&mut self) -> Option<String> {
        let rest = std::mem::take(&mut self.complaint);
        (!rest.is_empty()).then(|| String::from_utf8_lossy(&rest).into())
    }

    /// Stops writing: the program does not read what it is told.
    pub(super) fn close_input(&mut self, poller: &Poller) {
        if let Some(stdin) = self.stdin.take()
            && self.waiting
        {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort stdin deregistration before drop closes it
            let _ = poller.remove(&stdin);
        }
        self.waiting = false;
    }

    /// Stops watching its output, which it has closed.
    pub(super) fn forget_output(&self, poller: &Poller) {
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort stdout deregistration after peer closed output
        let _ = poller.remove(&self.stdout);
    }

    /// Stops watching its pipes and closes its input.
    pub(super) fn unwatch(&mut self, poller: &Poller) {
        if let Some(stdin) = self.stdin.take()
            && self.waiting
        {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort stdin deregistration during unwatch teardown
            let _ = poller.remove(&stdin);
        }
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort stdout deregistration during unwatch teardown
        let _ = poller.remove(&self.stdout);
        if let Some(stderr) = &self.stderr {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort stderr deregistration during unwatch teardown
            let _ = poller.remove(stderr);
        }
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort pidfd deregistration during unwatch teardown
        let _ = poller.remove(&self.pidfd);
    }

    /// Kills it with everything in its process group.
    pub(super) fn kill(&self) {
        // Fails only if the whole group is gone, which is what is wanted.
        let pid = Pid::from_child(&self.child);
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=SIGKILL process group fails only if group already exited
        let _ = rustix::process::kill_process_group(pid, Signal::KILL);
    }

    /// How it ended, if it has.
    pub(super) fn status(&mut self) -> Option<ExitStatus> {
        self.child.try_wait().ok().flatten()
    }

    /// Hands over what is left to collect: the child and the descriptor that says when it has
    /// ended.
    pub(super) fn leftover(self) -> (Child, OwnedFd) {
        (self.child, self.pidfd)
    }
}
