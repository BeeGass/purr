//! What passes through the shepherd while a step runs: the output of its tasks on the way to
//! the client or a file, and their input on the way to them or to their terminal.

use std::fs::File;
use std::io::Write;
use std::os::fd::OwnedFd;

use purr_core::job::StepId;
use purr_core::step::FromStep;
use purr_net::poll::Ready;
use rustix::io::Errno;

use super::{Input, Output, Sink, Step, winsize};
use crate::shepherd::{Shepherd, Watcher, reason};

/// Output goes to the client in whole lines; a longer one goes out in pieces.
const LINE: usize = 64 << 10;
/// Output and input are not read while this much waits to go on.
const BACKLOG: usize = 1 << 20;
/// Interactive writers can outrun a stopped terminal. Two maximum-size
/// lines are enough for a local terminal. Bulk pipes keep the larger window.
const TERMINAL_BACKLOG: usize = 2 * LINE;

impl Step {
    /// Queues a message for the client and sends what the socket takes.
    pub(in crate::shepherd) fn send(&mut self, watcher: &mut Watcher, message: &FromStep) {
        if matches!(message, FromStep::TaskExit { .. } | FromStep::Ended { .. }) {
            self.audience.tell(watcher, message);
        }
        let Some(client) = &mut self.client else {
            return;
        };
        client.end.queue(message);
        // A client that is gone is noticed when its end of the stream is read.
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort client flush; disconnect is detected on read
        let _ = client.end.flush();
        client.watch(watcher);
        let high = if self.terminal.is_some() {
            TERMINAL_BACKLOG
        } else {
            BACKLOG
        };
        if client.end.backlog() > high && !self.paused {
            self.paused = true;
            for output in self.tasks.iter().flat_map(|t| t.output.iter().flatten()) {
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort pause of task output reading under backpressure
                let _ = watcher.poller.remove(&output.pipe);
            }
            if let Some(t) = &self.terminal {
                let (was, now) = ((true, t.watched), (false, t.watched));
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort pause of terminal reading under backpressure
                let _ = watcher.poller.change(&t.master, t.token, was, now);
            }
        }
    }

    /// Reads output again once the client has caught up.
    pub(in crate::shepherd) fn resume(&mut self, watcher: &mut Watcher) {
        let high = if self.terminal.is_some() {
            TERMINAL_BACKLOG
        } else {
            BACKLOG
        };
        let behind = self
            .client
            .as_ref()
            .is_some_and(|c| c.end.backlog() > high / 2);
        if !self.paused || behind {
            return;
        }
        self.paused = false;
        for output in self.tasks.iter().flat_map(|t| t.output.iter().flatten()) {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort resume of task output reading after backpressure clears
            let _ = watcher.poller.add(&output.pipe, output.token, false);
        }
        if let Some(t) = &self.terminal {
            let (was, now) = ((false, t.watched), (true, t.watched));
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort resume of terminal reading after backpressure clears
            let _ = watcher.poller.change(&t.master, t.token, was, now);
        }
    }

    /// Passes output of a task on, by whole lines and with labels as asked for.
    fn forward(
        &mut self,
        watcher: &mut Watcher,
        task: usize,
        stream: usize,
        data: &[u8],
        end: bool,
    ) {
        let ntasks = self.plan.ntasks();
        let width = (ntasks.saturating_sub(1)).to_string().len();
        let (label, unbuffered) = (self.plan.tasks.label, self.plan.tasks.unbuffered);
        let Some(t) = self.tasks.get_mut(task) else {
            return;
        };
        let rank = t.rank;
        let Some(output) = &mut t.output[stream] else {
            return;
        };
        output.partial.extend_from_slice(data);
        let whole = output
            .partial
            .iter()
            .rposition(|&b| b == b'\n')
            .map(|i| i + 1);
        let ready = if unbuffered || end || output.partial.len() >= LINE {
            output.partial.len()
        } else {
            whole.unwrap_or(0)
        };
        if ready == 0 && !(end && label && output.mid_line) {
            return;
        }
        let mut chunk: Vec<u8> = output.partial.drain(..ready).collect();
        if matches!(output.sink, Sink::Client) {
            self.audience.show(watcher, stream == 1, rank, &chunk);
        }
        if label {
            // GUARDRAIL-ALLOW(DA-RS-UNTRUSTED-PREALLOC): owner=ALLOC-AUDIT reason=chunk is already allocated in memory from output.partial and +16 fits the rank prefix
            let mut labelled = Vec::with_capacity(chunk.len() + 16);
            for line in chunk.split_inclusive(|&b| b == b'\n') {
                if !output.mid_line {
                    labelled.extend_from_slice(format!("{rank:>width$}: ").as_bytes());
                }
                labelled.extend_from_slice(line);
                output.mid_line = !line.ends_with(b"\n");
            }
            if end && std::mem::take(&mut output.mid_line) {
                labelled.push(b'\n');
            }
            chunk = labelled;
        }
        let mut err = stream == 1;
        if let Sink::File(file) = &mut output.sink {
            let written = file.as_mut().map_or(Ok(()), |f| f.write_all(&chunk));
            let Err(e) = written else { return };
            // The task learns of it as well: there is nobody left to read what it writes next.
            if let Some(output) = t.output[stream].take() {
                watcher.remove(output.token, &output.pipe);
            }
            let why = reason(&e);
            chunk = format!("slurmstepd: error: cannot write the output of task {rank}: {why}\n")
                .into_bytes();
            err = true;
        }
        let message = FromStep::Output {
            err,
            task: rank,
            data: chunk,
        };
        self.send(watcher, &message);
    }

    /// Takes the file that a task has opened for its output if that passes through here, and
    /// returns it otherwise.
    pub(super) fn opened(
        &mut self,
        watcher: &mut Watcher,
        task: usize,
        stream: usize,
        fd: OwnedFd,
    ) -> Option<OwnedFd> {
        let t = self.tasks.get_mut(task)?;
        let rank = t.rank;
        let Some(Output {
            sink: Sink::File(sink @ None),
            ..
        }) = &mut t.output[stream]
        else {
            return Some(fd);
        };
        let file = File::from(fd);
        let labelled = file.metadata().is_ok_and(|m| m.is_file());
        *sink = Some(file);
        if !labelled {
            let text = "slurmstepd: warning: --label works only for regular files\n";
            let data = text.as_bytes().to_vec();
            self.send(
                watcher,
                &FromStep::Output {
                    err: true,
                    task: rank,
                    data,
                },
            );
        }
        None
    }

    /// Reads once from a task's output. False once there is nothing more to read for now.
    pub(super) fn read_output(
        &mut self,
        watcher: &mut Watcher,
        task: usize,
        stream: usize,
    ) -> bool {
        let Some(Some(output)) = self.tasks.get(task).map(|t| &t.output[stream]) else {
            return false;
        };
        let mut buffer = vec![0; LINE];
        match rustix::io::read(&output.pipe, &mut buffer[..]) {
            Ok(n) if n > 0 => {
                self.forward(watcher, task, stream, &buffer[..n], false);
                true
            }
            Err(Errno::AGAIN) => false,
            Err(Errno::INTR) => true,
            _ => {
                self.close_output(watcher, task, stream);
                false
            }
        }
    }

    pub(super) fn close_output(&mut self, watcher: &mut Watcher, task: usize, stream: usize) {
        self.forward(watcher, task, stream, &[], true);
        if let Some(output) = self
            .tasks
            .get_mut(task)
            .and_then(|t| t.output[stream].take())
        {
            watcher.remove(output.token, &output.pipe);
        }
    }

    /// Writes queued input into a task as far as it takes it.
    fn pump(watcher: &mut Watcher, slot: &mut Option<Input>) {
        let Some(input) = slot else {
            return;
        };
        let mut broken = false;
        while !input.queue.is_empty() {
            let (front, _) = input.queue.as_slices();
            match rustix::io::write(&input.pipe, front) {
                Ok(n) => {
                    input.queue.drain(..n);
                }
                Err(Errno::INTR) => {}
                Err(Errno::AGAIN) => break,
                Err(_) => {
                    broken = true;
                    break;
                }
            }
        }
        if broken || (input.closing && input.queue.is_empty()) {
            watcher.remove(input.token, &input.pipe);
            *slot = None;
            return;
        }
        let want = !input.queue.is_empty();
        if want != input.watched {
            let changed = watcher.poller.change(
                &input.pipe,
                input.token,
                (false, input.watched),
                (false, want),
            );
            input.watched = changed.is_ok() && want;
        }
    }

    /// Takes input from a client for every task, or for one, and stops reading from clients
    /// while the tasks do not keep up.
    pub(in crate::shepherd) fn input(
        &mut self,
        watcher: &mut Watcher,
        only: Option<u32>,
        data: Option<&[u8]>,
    ) {
        let wanted = |rank: u32| only.is_none_or(|one| one == rank);
        for task in self.tasks.iter_mut().filter(|t| wanted(t.rank)) {
            if let Some(input) = &mut task.input {
                match data {
                    Some(data) => input.queue.extend(data),
                    None => input.closing = true,
                }
                Self::pump(watcher, &mut task.input);
            }
        }
        // The terminal is that of task zero.
        if let (Some(terminal), Some(data)) = (&mut self.terminal, data)
            && wanted(0)
        {
            terminal.queue.extend(data);
        }
        self.pump_terminal(watcher);
        self.input_pressure(watcher);
    }

    /// True if what a client sends is read by some task.
    pub(in crate::shepherd) fn takes_input(&self) -> bool {
        self.terminal.is_some() || self.tasks.iter().any(|t| t.input.is_some())
    }

    /// True while the tasks have more input waiting than they should.
    fn input_full(&self) -> bool {
        // With PMI the client bounds what is on its way, and has more to say than input.
        let most = if self.pmi.is_some() {
            16 * BACKLOG
        } else {
            BACKLOG
        };
        let queued = self.tasks.iter().filter_map(|t| t.input.as_ref());
        queued.map(|i| i.queue.len()).max().unwrap_or(0) > most
            || self.terminal.as_ref().is_some_and(|t| t.queue.len() > most)
    }

    fn input_pressure(&mut self, watcher: &mut Watcher) {
        self.tell_taken(watcher);
        let full = self.input_full();
        self.audience.hold_input(watcher, full);
        match &mut self.feed {
            Some(feed) if feed.watched == full => {
                let changed = if full {
                    watcher.poller.remove(&feed.pipe)
                } else {
                    watcher.poller.add(&feed.pipe, feed.token, false)
                };
                feed.watched = full != changed.is_ok();
            }
            // Its socket still brings signals and new window sizes.
            Some(_) => {}
            None => {
                if let Some(client) = &mut self.client {
                    client.input_full = full;
                    client.watch(watcher);
                }
            }
        }
    }

    /// Passes on what has arrived of the client's standard input.
    fn read_feed(&mut self, watcher: &mut Watcher) {
        let Some(feed) = &self.feed else {
            return;
        };
        let mut chunk = [0; 16 * 1024];
        let taken = self.takes_input();
        match rustix::io::read(&feed.pipe, &mut chunk) {
            Ok(n) if n > 0 && taken => self.input(watcher, None, Some(&chunk[..n])),
            Err(Errno::INTR | Errno::AGAIN) => {}
            _ => {
                self.close_feed(watcher);
                self.input(watcher, None, None);
            }
        }
    }

    pub(in crate::shepherd) fn close_feed(&mut self, watcher: &mut Watcher) {
        if let Some(feed) = self.feed.take() {
            watcher.remove(feed.token, &feed.pipe);
        }
    }

    fn pump_terminal(&mut self, watcher: &mut Watcher) {
        let Some(terminal) = &mut self.terminal else {
            return;
        };
        while !terminal.queue.is_empty() {
            let (front, _) = terminal.queue.as_slices();
            match rustix::io::write(&terminal.master, front) {
                Ok(n) => {
                    terminal.queue.drain(..n);
                }
                Err(Errno::INTR) => {}
                Err(Errno::AGAIN) => break,
                Err(_) => terminal.queue.clear(),
            }
        }
        let want = !terminal.queue.is_empty();
        let (was, now) = ((!self.paused, terminal.watched), (!self.paused, want));
        if want != terminal.watched
            && watcher
                .poller
                .change(&terminal.master, terminal.token, was, now)
                .is_ok()
        {
            terminal.watched = want;
        }
    }

    /// Reads once from the pseudo terminal. False once there is nothing more for now.
    pub(super) fn read_terminal(&mut self, watcher: &mut Watcher, rank: u32) -> bool {
        let Some(terminal) = &self.terminal else {
            return false;
        };
        let mut buffer = vec![0; LINE];
        match rustix::io::read(&terminal.master, &mut buffer[..]) {
            Ok(n) if n > 0 => {
                self.audience.show(watcher, false, rank, &buffer[..n]);
                let message = FromStep::Output {
                    err: false,
                    task: rank,
                    data: buffer[..n].to_vec(),
                };
                self.send(watcher, &message);
                true
            }
            Err(Errno::AGAIN) => false,
            Err(Errno::INTR) => true,
            // Reading fails once the last process has closed its side.
            _ => {
                if let Some(terminal) = self.terminal.take() {
                    watcher.remove(terminal.token, &terminal.master);
                }
                false
            }
        }
    }

    pub(in crate::shepherd) fn resize(&mut self, rows: u16, columns: u16) {
        if let Some(terminal) = &self.terminal {
            let size = winsize(rows, columns);
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort PTY resize
            let _ = rustix::termios::tcsetwinsize(&terminal.master, size);
        }
    }

    /// Writes what Slurm would into the step's standard error.
    pub(super) fn tell(&mut self, watcher: &mut Watcher, rank: usize, text: &str) {
        if let Some(file) = &mut self.notice {
            // A full disk must not stop the job from being ended.
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort error notice write; full disk must not block ending job
            let _ = file.write_all(text.as_bytes());
            return;
        }
        let task = self.first_rank(rank);
        self.audience.show(watcher, true, task, text.as_bytes());
        let message = FromStep::Output {
            err: true,
            task,
            data: text.as_bytes().to_vec(),
        };
        self.send(watcher, &message);
    }

    pub(super) fn output_open(&self) -> bool {
        self.terminal.is_some()
            || self
                .tasks
                .iter()
                .any(|t| t.output.iter().any(Option::is_some))
    }
}

impl Shepherd {
    pub(in crate::shepherd) fn output_ready(&mut self, serial: u32, task: usize, stream: usize) {
        let waits = |step: &Step| {
            let output = step.tasks.get(task).map(|t| &t.output[stream]);
            matches!(output, Some(Some(o)) if matches!(o.sink, Sink::File(None)))
        };
        if self.steps.get(&serial).is_some_and(waits) {
            // The task has said which file is its own before its program said anything.
            self.status_ready(serial, task);
        }
        if let Some(step) = self.steps.get_mut(&serial) {
            step.read_output(&mut self.watcher, task, stream);
        }
    }

    pub(in crate::shepherd) fn input_ready(&mut self, serial: u32, task: usize) {
        if let Some(step) = self.steps.get_mut(&serial)
            && let Some(t) = step.tasks.get_mut(task)
        {
            Step::pump(&mut self.watcher, &mut t.input);
            step.input_pressure(&mut self.watcher);
        }
    }

    pub(in crate::shepherd) fn feed_ready(&mut self, serial: u32) {
        if let Some(step) = self.steps.get_mut(&serial) {
            step.read_feed(&mut self.watcher);
        }
    }

    pub(in crate::shepherd) fn terminal_ready(&mut self, serial: u32, event: Ready) {
        let rank = self.rank;
        let Some(step) = self.steps.get_mut(&serial) else {
            return;
        };
        if event.writable {
            step.pump_terminal(&mut self.watcher);
        }
        if event.readable {
            let rank = step.first_rank(rank);
            step.read_terminal(&mut self.watcher, rank);
        }
    }

    pub(in crate::shepherd) fn tell(&mut self, serial: u32, text: &str) {
        // The file of the batch script is known once its child has said so.
        let unknown = self
            .steps
            .get(&serial)
            .is_some_and(|s| s.notice.is_none() && s.plan.id == StepId::Batch);
        if unknown {
            self.status_ready(serial, 0);
        }
        if let Some(step) = self.steps.get_mut(&serial) {
            step.tell(&mut self.watcher, self.rank, text);
        }
    }
}
