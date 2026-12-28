//! Bounded, deadline-aware pipes. No ready or reset frame may block a slot
//! after its allowance, even if the backend neither reads nor writes.

use std::io::{self, BufReader, Read, Write};
use std::os::fd::AsFd;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};

pub(super) struct Wire {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
}

fn nonblocking(fd: &impl AsFd) -> Result<(), String> {
    let flags = fcntl_getfl(fd).map_err(|e| e.to_string())?;
    fcntl_setfl(fd, flags | OFlags::NONBLOCK).map_err(|e| e.to_string())
}

fn wait(fd: &impl AsFd, events: PollFlags, deadline: Instant) -> Result<(), String> {
    let mut fds = [PollFd::new(fd, events)];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let timeout = Timespec {
            tv_sec: left.as_secs() as i64,
            tv_nsec: left.subsec_nanos().into(),
        };
        match poll(&mut fds, Some(&timeout)) {
            Ok(0) => return Err("pool worker timed out".into()),
            Ok(_) => return Ok(()),
            Err(rustix::io::Errno::INTR) => {}
            Err(e) => return Err(e.to_string()),
        }
    }
}

impl Wire {
    pub(super) fn start(command: &mut Command) -> Result<Self, String> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())?;
        let input = child.stdin.take().ok_or("no worker input")?;
        let output = child.stdout.take().ok_or("no worker output")?;
        let this = Self {
            child,
            input: Some(input),
            output: BufReader::new(output),
        };
        nonblocking(this.input.as_ref().ok_or("no worker input")?)?;
        nonblocking(this.output.get_ref())?;
        Ok(this)
    }

    pub(super) fn send(&mut self, mut bytes: &[u8], deadline: Instant) -> Result<(), String> {
        let fd = self.input.as_mut().ok_or("worker is closed")?;
        while !bytes.is_empty() {
            if Instant::now() >= deadline {
                return Err("pool worker timed out".into());
            }
            match fd.write(bytes) {
                Ok(0) => return Err("worker closed its input".into()),
                Ok(n) => bytes = &bytes[n..],
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    wait(fd, PollFlags::OUT, deadline)?;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e.to_string()),
            }
        }
        Ok(())
    }

    pub(super) fn read(&mut self, mut bytes: &mut [u8], deadline: Instant) -> Result<(), String> {
        while !bytes.is_empty() {
            if Instant::now() >= deadline {
                return Err("pool worker timed out".into());
            }
            match self.output.read(bytes) {
                Ok(0) => return Err("worker closed its output".into()),
                Ok(n) => bytes = &mut bytes[n..],
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    wait(self.output.get_ref(), PollFlags::IN, deadline)?;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e.to_string()),
            }
        }
        Ok(())
    }

    pub(super) fn line(&mut self, deadline: Instant) -> Result<String, String> {
        let mut line = String::new();
        for _ in 0..160 {
            let mut byte = [0];
            self.read(&mut byte, deadline)?;
            if byte[0] == b'\n' {
                return Ok(line);
            }
            if !(32..127).contains(&byte[0]) {
                return Err("invalid pool protocol header".into());
            }
            line.push(char::from(byte[0]));
        }
        Err("oversize pool protocol header".into())
    }

    pub(super) fn shutdown(mut self, deadline: Instant) -> Result<(), String> {
        self.input.take();
        loop {
            if let Some(status) = self.child.try_wait().map_err(|e| e.to_string())? {
                return if status.success() {
                    Ok(())
                } else {
                    Err(format!("worker exited with {status}"))
                };
            }
            if Instant::now() >= deadline {
                return Err("worker cleanup timed out".into());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Wire {
    fn drop(&mut self) {
        // No failed process is ever reused. Closing its srun links retires
        // the job and lets the shepherd remove the whole cgroup.
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort child kill during Drop teardown
            let _ = self.child.kill();
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort child reap during Drop teardown
            let _ = self.child.wait();
        }
    }
}
