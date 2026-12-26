//! What `srun` keeps about the tasks: how they ended, their output on its way out and standard
//! input on its way in.

use std::collections::{BTreeSet, VecDeque};
use std::io::PipeWriter;
use std::os::fd::BorrowedFd;

use purr_core::job::Exit;
use rustix::io::Errno;

/// How the tasks did.
#[derive(Default)]
pub(super) struct Tally {
    pub(super) code: u8,
    pub(super) signal: u8,
    pub(super) oom: bool,
    /// A launch failed or a node was lost.
    pub(super) failed: bool,
    pub(super) exited: BTreeSet<u32>,
    /// Failed tasks not mentioned yet: node, task, how.
    pub(super) unreported: Vec<(String, u32, Exit)>,
}

impl Tally {
    pub(super) fn add(&mut self, exit: Exit) {
        self.code = self.code.max(exit.code);
        self.signal = self.signal.max(exit.signal);
    }

    /// The highest exit code, 128 more than the highest signal, one after an out-of-memory.
    pub(super) fn status(&self) -> i32 {
        if self.oom {
            1
        } else if self.signal > 0 {
            128 + i32::from(self.signal)
        } else if self.code > 0 {
            self.code.into()
        } else {
            i32::from(self.failed)
        }
    }
}

/// What to say about a task that ended like this, if anything. `quiet` if `srun` ended it.
pub(super) fn describe(exit: Exit, oom: bool, quiet: bool) -> Option<String> {
    // What `strsignal` says.
    const TEXTS: &str = "Hangup|Interrupt|Quit|Illegal instruction|Trace/breakpoint trap|Aborted|\
        Bus error|Floating point exception|Killed|User defined signal 1|Segmentation fault|\
        User defined signal 2|Broken pipe|Alarm clock|Terminated|Stack fault|Child exited|\
        Continued|Stopped (signal)|Stopped|Stopped (tty input)|Stopped (tty output)|\
        Urgent I/O condition|CPU time limit exceeded|File size limit exceeded|\
        Virtual timer expired|Profiling timer expired|Window changed|I/O possible|Power failure|\
        Bad system call";
    match exit {
        Exit { signal: 0, code: 0 } => None,
        Exit { signal: 0, code } => Some(format!("Exited with exit code {code}")),
        Exit { signal: 9, .. } if oom => Some("Out Of Memory".into()),
        _ if quiet => None,
        Exit { signal, .. } => {
            let text = TEXTS.split('|').nth(usize::from(signal) - 1);
            Some(text.map_or_else(|| format!("Real-time signal {signal}"), str::to_owned))
        }
    }
}

pub(super) fn stream(err: bool) -> BorrowedFd<'static> {
    if err {
        rustix::stdio::stderr()
    } else {
        rustix::stdio::stdout()
    }
}

/// The output of tasks that still has to be written.
#[derive(Default)]
pub(super) struct Output {
    /// Pieces for standard error (true) or output, in the order they came.
    queue: VecDeque<(bool, Vec<u8>)>,
    /// Bytes of the first piece that were written.
    at: usize,
    pub(super) bytes: usize,
    closed: [bool; 2],
}

impl Output {
    /// The stream that waits to be written, if any.
    pub(super) fn next(&self) -> Option<bool> {
        self.queue.front().map(|piece| piece.0)
    }

    /// Queues a piece for standard error or output, as it came from the node.
    pub(super) fn push(&mut self, err: bool, data: Vec<u8>) {
        if self.closed[usize::from(err)] || data.is_empty() {
            return;
        }
        self.bytes += data.len();
        self.queue.push_back((err, data));
    }

    /// Writes what fits without blocking. A stream that takes nothing more is given up, with
    /// what was queued for it, and the reason is returned.
    pub(super) fn write(&mut self) -> Result<(), Errno> {
        let Some((err, data)) = self.queue.front() else {
            return Ok(());
        };
        let (err, len) = (*err, data.len());
        // A pipe that polls writable takes this much without blocking.
        let end = len.min(self.at + 4096);
        match rustix::io::write(stream(err), &data[self.at..end]) {
            Ok(n) => {
                self.at += n;
                self.bytes -= n;
                if self.at >= len {
                    self.queue.pop_front();
                    self.at = 0;
                }
            }
            Err(Errno::AGAIN | Errno::INTR) => {}
            Err(why) => {
                self.closed[usize::from(err)] = true;
                if let Some((e, _)) = self.queue.front()
                    && *e == err
                {
                    self.at = 0;
                }
                self.queue.retain(|piece| piece.0 != err);
                self.bytes = self.queue.iter().map(|piece| piece.1.len()).sum();
                return Err(why);
            }
        }
        Ok(())
    }
}

/// Standard input on its way to tasks that do not have the descriptor.
pub(super) struct Feed {
    /// To the tasks of this host.
    pub(super) pipe: Option<PipeWriter>,
    /// Read, and not yet written to the pipe.
    pub(super) buffered: Vec<u8>,
    pub(super) over: bool,
    pub(super) terminal: bool,
}

impl Feed {
    pub(super) fn new(pipe: Option<PipeWriter>) -> Self {
        Self {
            pipe,
            buffered: Vec::new(),
            over: false,
            terminal: rustix::termios::isatty(rustix::stdio::stdin()),
        }
    }

    /// Writes what the pipe takes; closes it once the input is over and written.
    pub(super) fn write_pipe(&mut self) {
        if let Some(pipe) = &self.pipe
            && !self.buffered.is_empty()
        {
            match rustix::io::write(pipe, &self.buffered) {
                Ok(n) => drop(self.buffered.drain(..n)),
                Err(Errno::AGAIN | Errno::INTR) => {}
                // The tasks no longer read.
                Err(_) => {
                    self.buffered.clear();
                    self.pipe = None;
                }
            }
        }
        if self.over && self.buffered.is_empty() {
            self.pipe = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signals_are_named_as_the_library_does() {
        let said = |signal| describe(Exit { code: 0, signal }, false, false);
        assert_eq!(said(1).as_deref(), Some("Hangup"));
        assert_eq!(said(9).as_deref(), Some("Killed"));
        assert_eq!(said(13).as_deref(), Some("Broken pipe"));
        assert_eq!(said(31).as_deref(), Some("Bad system call"));
        assert_eq!(said(40).as_deref(), Some("Real-time signal 40"));
        assert_eq!(
            describe(
                Exit {
                    code: 0,
                    signal: 15
                },
                false,
                true
            ),
            None
        );
    }
}
