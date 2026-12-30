//! Whoever reads along with a step from a second place, as `sattach` does. They hear what the
//! tasks write and how they end, and what they type goes to the tasks. Nothing waits for them:
//! what one of them does not take in time is left out for it, and the step goes on.

use std::collections::VecDeque;

use purr_core::job::StepId;
use purr_core::step::{FromStep, ToStep, Watched};
use purr_net::poll::Ready;

use super::client::Client;
use super::step::Step;
use super::{Shepherd, Watcher, log};

/// Output kept for who joins later.
const RECENT: usize = 4096;
/// Output waiting for one of them beyond this is left out.
const BEHIND: usize = 1 << 20;
/// Most that read along with one step.
const MOST: usize = 16;

/// Those who read along with a step.
#[derive(Default)]
pub(super) struct Audience {
    taps: Vec<Tap>,
    /// The end of what was written: standard error or not, the task, the bytes.
    recent: VecDeque<(bool, u32, Vec<u8>)>,
    held: usize,
    /// The tasks write straight to the streams of their `srun`, past this process.
    pub(super) direct: bool,
}

struct Tap {
    serial: u32,
    client: Client,
    /// Output left out since something last went to it.
    skipped: u64,
}

impl Tap {
    fn queue(&mut self, watcher: &mut Watcher, message: &FromStep) {
        let skipped = std::mem::take(&mut self.skipped);
        if skipped > 0 {
            self.client.end.queue(&FromStep::Skipped(skipped));
        }
        self.client.end.queue(message);
        // One that is gone is noticed when its end of the stream is read.
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort watcher flush; disconnect is detected on read
        let _ = self.client.end.flush();
        self.client.watch(watcher);
    }
}

impl Audience {
    /// Output of a task, without labels.
    pub(super) fn show(&mut self, watcher: &mut Watcher, err: bool, task: u32, data: &[u8]) {
        let end = &data[data.len().saturating_sub(RECENT)..];
        if !end.is_empty() {
            self.held += end.len();
            self.recent.push_back((err, task, end.to_vec()));
        }
        while self.held > RECENT
            && let Some((.., old)) = self.recent.pop_front()
        {
            self.held -= old.len();
        }
        for tap in &mut self.taps {
            if tap.client.end.backlog() > BEHIND {
                tap.skipped += data.len() as u64;
            } else {
                let data = data.to_vec();
                tap.queue(watcher, &FromStep::Output { err, task, data });
            }
        }
    }

    /// What is not output: the ends of tasks and of the step.
    pub(super) fn tell(&mut self, watcher: &mut Watcher, message: &FromStep) {
        for tap in &mut self.taps {
            tap.queue(watcher, message);
        }
    }

    /// Stops or starts reading what they send, as the tasks keep up.
    pub(super) fn hold_input(&mut self, watcher: &mut Watcher, full: bool) {
        for tap in &mut self.taps {
            tap.client.input_full = full;
            tap.client.watch(watcher);
        }
    }

    /// Drops those that went away while they were not read.
    pub(super) fn drop_silent(&mut self, watcher: &mut Watcher) {
        self.taps.retain(|tap| {
            let gone = tap.client.input_full && tap.client.hung_up();
            if gone {
                watcher.remove(tap.client.token, &tap.client.end);
            }
            !gone
        });
    }

    /// True if one of them is not being read.
    pub(super) fn held_back(&self) -> bool {
        self.taps.iter().any(|t| t.client.input_full)
    }

    /// Takes everyone, for their connections to be closed.
    pub(super) fn leave(&mut self) -> impl Iterator<Item = (u32, Client)> + '_ {
        self.taps.drain(..).map(|t| (t.serial, t.client))
    }
}

/// The files the tasks of a step write to, where they have the streams of their `srun`
/// themselves. Terminals and pipes cannot be read along with.
fn files(step: &Step) -> Vec<(bool, String)> {
    let mut files: Vec<(bool, String)> = Vec::new();
    let Some(pid) = step.tasks.first().map(|t| t.pid) else {
        return files;
    };
    for (fd, err) in [(1, false), (2, true)] {
        // Only the name is taken: whoever asked opens it, with their own rights.
        let Ok(path) = std::fs::read_link(format!("/proc/{pid}/fd/{fd}")) else {
            continue;
        };
        let Some(path) = path.to_str() else { continue };
        let file =
            path.starts_with('/') && !path.starts_with("/dev/") && !path.ends_with(" (deleted)");
        if file && files.iter().all(|f| f.1 != path) {
            files.push((err, path.to_owned()));
        }
    }
    files
}

impl Shepherd {
    /// Lets a client read along with a running step.
    pub(super) fn watch(&mut self, serial: u32, client: Client, number: u32) {
        let id = StepId::Num(number);
        let mut steps = self.steps.values_mut();
        let Some(step) = steps.find(|s| s.plan.id == id && !s.waiting && !s.recorded) else {
            let over = number < self.next_step || self.records.iter().any(|r| r.id == id);
            let why = if over {
                "Job/step already completing or completed"
            } else {
                "Invalid job id specified"
            };
            return self.turn_away(client, why);
        };
        if step.plan.extras.debug_pin.is_some() {
            return self.turn_away(client, "exact debug sessions are private to their owner");
        }
        if step.audience.taps.len() >= MOST {
            return self.turn_away(client, "too many are attached to this step");
        }
        let watched = Watched {
            layout: step.plan.layout.clone(),
            input: step.takes_input(),
            files: step.audience.direct.then(|| files(step)),
        };
        let mut tap = Tap {
            serial,
            client,
            skipped: 0,
        };
        let watcher = &mut self.watcher;
        tap.queue(watcher, &FromStep::Watching(Box::new(watched)));
        for (err, task, data) in &step.audience.recent {
            let (err, task, data) = (*err, *task, data.clone());
            tap.queue(watcher, &FromStep::Output { err, task, data });
        }
        // Tasks that ended before it came.
        for task in &step.tasks {
            if let Some(exit) = task.exit {
                let task = task.rank;
                tap.queue(watcher, &FromStep::TaskExit { task, exit });
            }
        }
        step.audience.taps.push(tap);
        // What came along with the knock.
        self.hear_tap(serial);
    }

    /// Something happened on the connection of one who reads along.
    pub(super) fn tap_ready(&mut self, serial: u32, event: Ready) {
        let mut taps = self.steps.values_mut().flat_map(|s| &mut s.audience.taps);
        let Some(tap) = taps.find(|t| t.serial == serial) else {
            return;
        };
        if event.writable {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort writable flush on watcher socket
            let _ = tap.client.end.flush();
            tap.client.watch(&mut self.watcher);
        }
        let open = !event.readable || matches!(tap.client.end.fill(), Ok(true));
        self.hear_tap(serial);
        if !open {
            self.drop_tap(serial);
        }
    }

    /// Takes what one who reads along has sent.
    fn hear_tap(&mut self, serial: u32) {
        loop {
            let found = self.steps.values_mut().find_map(|step| {
                let at = step.audience.taps.iter().position(|t| t.serial == serial)?;
                Some((step, at))
            });
            let Some((step, at)) = found else {
                return;
            };
            let watcher = &mut self.watcher;
            match step.audience.taps[at].client.end.take::<ToStep>() {
                Ok(Some(ToStep::Stdin(data))) => step.input(watcher, None, Some(&data)),
                Ok(Some(ToStep::StdinEnd)) => step.input(watcher, None, None),
                Ok(Some(ToStep::StdinFor(task, data))) => {
                    step.input(watcher, Some(task), Some(&data));
                }
                Ok(Some(ToStep::StdinEndFor(task))) => step.input(watcher, Some(task), None),
                // Leaving does not end the step, and the terminal stays that of its `srun`.
                Ok(Some(
                    ToStep::Signal(_)
                    | ToStep::Resize(..)
                    | ToStep::Start
                    | ToStep::Mpi(_)
                    | ToStep::X11Data { .. }
                    | ToStep::X11Close { .. }
                    | ToStep::StdinLz4 { .. },
                )) => {}
                Ok(None) => return,
                Err(e) => {
                    log(format!("an attached client sent something unknown: {e}"));
                    return self.drop_tap(serial);
                }
            }
        }
    }

    fn drop_tap(&mut self, serial: u32) {
        for step in self.steps.values_mut() {
            let taps = &mut step.audience.taps;
            if let Some(at) = taps.iter().position(|t| t.serial == serial) {
                let tap = taps.swap_remove(at);
                self.watcher.remove(tap.client.token, &tap.client.end);
            }
        }
    }
}
