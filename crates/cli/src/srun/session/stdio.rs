//! What passes between the tasks and the streams of `srun`: their output and how they end,
//! standard input and the terminal.

use std::io;
use std::time::{Duration, Instant};

use purr_core::job::{Exit, NodeEnd};
use purr_core::step::ToStep;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;
use rustix::process::Signal;
use rustix::termios::{self, OptionalActions};

use super::{Mode, Session, Timer};
use crate::launch::in_foreground;
use crate::srun::streams::{Feed, describe, stream};
use crate::text;

impl Session<'_> {
    pub(super) fn output(&mut self, err: bool, task: u32, data: Vec<u8>) {
        // `--output=3` shows what task 3 writes and nothing else.
        let choice = match &self.set.stderr {
            Some(file) if err => Some(file),
            _ => self.set.stdout.as_ref(),
        };
        if choice
            .and_then(|c| c.parse::<u32>().ok())
            .is_none_or(|t| t == task)
        {
            self.out.push(err, data);
        }
    }

    pub(super) fn task_ended(&mut self, i: usize, task: u32, exit: Exit) {
        self.running = true;
        self.tally.exited.insert(task);
        self.tally.add(exit);
        if !exit.success() {
            let node = self.links[i].node.clone();
            self.tally.unreported.push((node, task, exit));
            // Each node ends its own tasks; the others are told from here.
            let step = matches!(self.mode, Mode::Step { .. });
            if step && self.set.kill_on_bad_exit == Some(true) && self.links.len() > 1 {
                self.report(None);
                self.quiet_deaths = true;
                self.forward(Signal::KILL);
            }
        }
        let wait = self.set.wait_time.filter(|w| *w > 0);
        if let Some(wait) = wait
            && self.tally.exited.len() == 1
        {
            self.after(Timer::FirstExit, Duration::from_secs(wait));
        }
    }

    /// Says which tasks failed, grouped by how. A task killed by `SIGKILL` waits until its
    /// node says whether the memory limit did it.
    pub(super) fn report(&mut self, ended: Option<(&str, NodeEnd)>) {
        let waiting = std::mem::take(&mut self.tally.unreported);
        let (held, ready): (Vec<_>, Vec<_>) = waiting
            .into_iter()
            .partition(|(node, _, exit)| exit.signal == 9 && ended.is_none_or(|(n, _)| n != node));
        self.tally.unreported = held;
        let oom =
            ended.is_some_and(|(_, e)| matches!(e, NodeEnd::OutOfMemory | NodeEnd::ShardLimit));
        let mut groups: Vec<(String, Vec<String>, Vec<u32>)> = Vec::new();
        for (node, task, exit) in ready {
            let Some(what) = describe(exit, oom, self.quiet_deaths) else {
                continue;
            };
            match groups.iter_mut().find(|g| g.0 == what) {
                Some(group) => {
                    group.1.push(node);
                    group.2.push(task);
                }
                None => groups.push((what, vec![node], vec![task])),
            }
        }
        if groups.is_empty() {
            return;
        }
        // What the tasks wrote comes before what is said about them.
        self.flush_output();
        for (what, nodes, mut tasks) in groups {
            tasks.sort_unstable();
            let s = if tasks.len() > 1 { "s" } else { "" };
            let (nodes, tasks) = (text::node_list(&nodes), text::number_set(&tasks));
            self.cmd
                .complain(&format!("{nodes}: task{s} {tasks}: {what}"));
        }
    }

    /// Writes some of the output. False if a stream takes nothing more: because its reader has
    /// gone, which is no failure, or because it cannot be written to, which is one.
    pub(super) fn write_output(&mut self) -> bool {
        let errors = self.out.next() == Some(true);
        let Err(why) = self.out.write() else {
            return true;
        };
        if !matches!(why, Errno::PIPE | Errno::CONNRESET) {
            let name = if errors { "error" } else { "output" };
            let why = io::Error::from(why);
            self.cmd
                .complain(&format!("cannot write standard {name}: {why}"));
            self.tally.failed = true;
        }
        // As if the tasks had written to the closed pipe themselves.
        self.quiet_deaths = true;
        self.forward(Signal::PIPE);
        false
    }

    /// Writes out the output queued so far, unless its reader is stuck.
    pub(super) fn flush_output(&mut self) {
        let until = Instant::now() + Duration::from_secs(1);
        while let Some(err) = self.out.next() {
            let mut fds = [PollFd::from_borrowed_fd(stream(err), PollFlags::OUT)];
            let left = until.saturating_duration_since(Instant::now());
            let timeout = Timespec::try_from(left).ok();
            if poll(&mut fds, timeout.as_ref()).is_ok_and(|n| n == 0) || !self.write_output() {
                return;
            }
        }
    }

    fn feed_nodes(&mut self, message: &ToStep) {
        for link in self.links.iter_mut().filter(|l| l.fed && !l.holder) {
            if let Some(end) = &mut link.end {
                end.queue(message);
                if let ToStep::Stdin(data) = message {
                    link.sent += data.len() as u64;
                }
                // A full socket is flushed by the loop; a broken one shows when read.
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=poll loop drains socket backlog and surfaces broken link on read
                let _ = end.flush();
            }
        }
    }

    pub(super) fn read_input(&mut self) {
        let mut buffer = vec![0; 64 << 10];
        match rustix::io::read(rustix::stdio::stdin(), &mut buffer) {
            Ok(n) if n > 0 => {
                buffer.truncate(n);
                if self
                    .links
                    .iter()
                    .any(|l| l.fed && !l.holder && l.end.is_some())
                {
                    self.feed_nodes(&ToStep::Stdin(buffer.clone()));
                }
                if let Some(feed) = &mut self.feed
                    && feed.pipe.is_some()
                {
                    feed.buffered = buffer;
                }
            }
            Err(Errno::AGAIN | Errno::INTR) => return,
            // End of input, or a terminal that cannot be read any more.
            _ => {
                self.feed_nodes(&ToStep::StdinEnd);
                self.feed.iter_mut().for_each(|f| f.over = true);
            }
        }
        self.feed.iter_mut().for_each(Feed::write_pipe);
    }

    /// `--pty`: keys go to the task as they are typed.
    pub(super) fn raw_terminal(&mut self) {
        let stdin = rustix::stdio::stdin();
        if !self.set.pty || self.terminal.is_some() || !in_foreground(stdin) {
            return;
        }
        if let Ok(saved) = termios::tcgetattr(stdin) {
            let mut raw = saved.clone();
            raw.make_raw();
            if termios::tcsetattr(stdin, OptionalActions::Drain, &raw).is_ok() {
                self.terminal = Some(saved);
            }
        }
    }

    pub(super) fn restore_terminal(&mut self) {
        if let Some(saved) = self.terminal.take() {
            let stdin = rustix::stdio::stdin();
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort termios restore on session end
            let _ = termios::tcsetattr(stdin, OptionalActions::Drain, &saved);
        }
    }
}
