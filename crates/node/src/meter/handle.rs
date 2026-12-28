//! The daemon's side of a meter: starting it, ours or the site's own, reading it without
//! waiting, and ending it with all that it started.

use std::collections::VecDeque;
use std::io::{self, Read};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use purr_net::poll::Poller;

use super::text::{Parser, descriptions};
use super::{Described, MeterSample};
use crate::daemon::log;

/// Loading a driver takes a while, so the first sample may take this long.
const STARTING: Duration = Duration::from_secs(30);
/// After that, a meter that has been silent this long hangs.
const HUNG: Duration = Duration::from_secs(10);
/// Samples kept for a reader that is late.
const BACKLOG: usize = 16;
/// Most bytes a meter has a reason to write in a second, or in a description.
const FLOOD: usize = 4 << 20;
/// With this many ended programs still there, no more are started.
const LINGERING_MOST: usize = 8;

/// Programs that were killed and have not gone yet: a driver that hangs keeps them.
static LINGERING: AtomicUsize = AtomicUsize::new(0);

/// The program of the site, or else this binary once more, as the meter.
fn command(program: Option<&str>) -> Command {
    program.map_or_else(
        || {
            let mut own = Command::new("/proc/self/exe");
            own.arg0("purr").arg("meter");
            own
        },
        Command::new,
    )
}

/// Starts a program whose output is read without waiting, at the head of a process group of
/// its own, so that it can be ended with all that it starts.
fn spawn(mut command: Command) -> io::Result<(Child, ChildStdout)> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .process_group(0)
        .spawn()?;
    let output = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("no pipe"));
    let output = output.and_then(|out| {
        rustix::io::ioctl_fionbio(&out, true)?;
        Ok(out)
    });
    match output {
        Ok(output) => Ok((child, output)),
        Err(e) => {
            end(child);
            Err(e)
        }
    }
}

/// Ends a program of ours and all that it started, without waiting for it: one that is stuck
/// in a driver does not go before the driver lets it.
fn end(mut child: Child) {
    // It leads a process group and has not been collected, so the number is still its own.
    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort kill of meter process group
    let _ = purr_sys::process::kill(-(child.id() as i32), libc::SIGKILL);
    if matches!(child.try_wait(), Ok(None)) {
        LINGERING.fetch_add(1, Ordering::SeqCst);
        // Should there be no thread to be had, the child stays a zombie, which harms nobody.
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort reaper thread spawn; zombie is harmless if unavailable
        let _ = std::thread::Builder::new()
            .name("meter-end".into())
            .spawn(move || {
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort wait in detached meter reaper thread
                let _ = child.wait();
                LINGERING.fetch_sub(1, Ordering::SeqCst);
            });
    }
}

/// A meter that runs, on the daemon's side. Dropping it ends the program.
#[derive(Debug)]
pub(crate) struct Meter {
    /// Gone only while the handle is dropped.
    child: Option<Child>,
    output: ChildStdout,
    parser: Parser,
    /// When it last completed a sample, or else was started.
    heard: Instant,
    spoke: bool,
    /// Since when its output is counted, and the bytes since then.
    written: (Instant, usize),
}

impl Meter {
    /// Starts `program`, or without one `purr meter`. The handle belongs to the thread
    /// that calls this: the built-in meter dies with it.
    pub(crate) fn start(program: Option<&str>) -> io::Result<Self> {
        Self::run(command(program))
    }

    fn run(command: Command) -> io::Result<Self> {
        if LINGERING.load(Ordering::SeqCst) >= LINGERING_MOST {
            let why = "earlier meters are still stuck in the driver";
            return Err(io::Error::other(why));
        }
        let (child, output) = spawn(command)?;
        Ok(Self {
            child: Some(child),
            output,
            parser: Parser::default(),
            heard: Instant::now(),
            spoke: false,
            written: (Instant::now(), 0),
        })
    }

    /// When it counts as hung, unless it delivers a sample before.
    pub(crate) fn deadline(&self) -> Instant {
        self.heard + if self.spoke { HUNG } else { STARTING }
    }

    /// Takes in what has arrived, without waiting, and returns the samples that are complete,
    /// oldest first. An error means that the meter is of no further use; it comes only after
    /// the last sample.
    pub(crate) fn read(&mut self) -> io::Result<Vec<MeterSample>> {
        let mut samples = VecDeque::new();
        let mut buffer = [0; 1 << 14];
        let mut ended = None;
        // Bounded, so that a program that never stops writing cannot hold the daemon here.
        for _ in 0..16 {
            match self.output.read(&mut buffer) {
                Ok(0) => ended = Some(io::Error::from(io::ErrorKind::UnexpectedEof)),
                Ok(n) => {
                    self.count(n)?;
                    self.parser.feed(&buffer[..n], &mut |sample| {
                        if samples.len() == BACKLOG {
                            samples.pop_front();
                        }
                        samples.push_back(sample);
                    });
                    continue;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => ended = Some(e),
            }
            break;
        }
        if !samples.is_empty() {
            self.heard = Instant::now();
            self.spoke = true;
        }
        match ended {
            Some(e) if samples.is_empty() => Err(e),
            _ => Ok(samples.into()),
        }
    }

    /// Fails once more arrives in a second than a meter has any reason to write.
    fn count(&mut self, bytes: usize) -> io::Result<()> {
        if self.written.0.elapsed() > Duration::from_secs(1) {
            self.written = (Instant::now(), 0);
        }
        self.written.1 += bytes;
        if self.written.1 > FLOOD {
            return Err(io::Error::other(
                "it writes far more than it can have to say",
            ));
        }
        Ok(())
    }
}

impl AsFd for Meter {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.output.as_fd()
    }
}

impl Drop for Meter {
    fn drop(&mut self) {
        if let Some(child) = self.child.take() {
            end(child);
        }
    }
}

/// Asks the meter what the drivers know, and waits at most `limit` for the answer. What it
/// has said by then counts, so that a broken driver costs no more than that.
pub(crate) fn describe(program: Option<&str>, limit: Duration) -> Vec<Described> {
    let mut command = command(program);
    command.arg("--describe");
    match answer(command, limit) {
        Ok(text) => descriptions(&text),
        Err(e) => {
            log(format!("cannot ask the meter about the GPUs: {e}"));
            Vec::new()
        }
    }
}

/// Everything a program writes until it ends or the time is up.
fn answer(command: Command, limit: Duration) -> io::Result<String> {
    let (child, mut output) = spawn(command)?;
    let text = collect(&mut output, Instant::now() + limit);
    end(child);
    text
}

fn collect(output: &mut ChildStdout, until: Instant) -> io::Result<String> {
    let poller = Poller::new()?;
    poller.add(&*output, 0, false)?;
    let (mut text, mut buffer, mut ready) = (Vec::new(), [0; 4096], Vec::new());
    while text.len() < FLOOD {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            log("the meter did not finish describing the GPUs in time");
            break;
        }
        match output.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => text.extend_from_slice(&buffer[..n]),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                poller.wait(Some(left), &mut ready)?;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(String::from_utf8_lossy(&text).into_owned())
}

#[cfg(test)]
mod tests;
