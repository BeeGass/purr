//! Signals to `srun`: what is passed on to the tasks, and when to end them or give up.

use std::time::{Duration, Instant};

use purr_core::step::ToStep;
use rustix::process::Signal;
use rustix::termios;

use super::{FORCE_WAIT, Mode, Session, Timer};
use crate::launch::{self, Halt};
use crate::text;

impl Session<'_> {
    fn send(&mut self, message: &ToStep) {
        if !self.held.is_empty() {
            self.said.push(message.clone());
        }
        for end in self.links.iter_mut().filter_map(|l| l.end.as_mut()) {
            end.queue(message);
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort flush after queueing signal; poll loop drains backlog
            let _ = end.flush();
        }
    }

    /// Passes a signal that arrived here on to the tasks, under the number it has there.
    pub(super) fn forward(&mut self, signal: Signal) {
        let number = purr_sys::signal::to_linux(signal.as_raw());
        self.send(&ToStep::Signal(number));
    }

    pub(super) fn hear_signals(&mut self) -> Result<(), Halt> {
        let got = self.signals.take();
        let ending = [Signal::INT, Signal::TERM, Signal::HUP, Signal::QUIT];
        if self.running && self.quiet_links() && ending.into_iter().any(&got) {
            // Only the controller's word and our own reader are missing; a signal does
            // without them.
            if self.out.next().is_some() {
                self.cmd
                    .complain("interrupted before all of the output was written");
                return Err(Halt(self.status().max(launch::exit_error())));
            }
            return Err(Halt(self.status()));
        }
        if got(Signal::WINCH)
            && self.set.pty
            && let Ok(size) = termios::tcgetwinsize(rustix::stdio::stdin())
        {
            self.send(&ToStep::Resize(size.ws_row, size.ws_col));
        }
        if got(Signal::CONT) && self.terminal.is_some() {
            // The shell may have changed the modes while `srun` was stopped.
            self.restore_terminal();
            self.raw_terminal();
        }
        for signal in [Signal::TERM, Signal::HUP] {
            if got(signal) {
                if !self.running {
                    return Err(self.give_up());
                }
                self.quiet_deaths = true;
                self.forward(signal);
            }
        }
        if got(Signal::QUIT) {
            if !self.running {
                return Err(self.give_up());
            }
            self.terminate();
        }
        if got(Signal::INT) {
            self.interrupt()?;
        }
        for signal in [Signal::USR1, Signal::USR2] {
            if got(signal) {
                self.forward(signal);
            }
        }
        Ok(())
    }

    /// A signal before the tasks run withdraws the request.
    fn give_up(&mut self) -> Halt {
        if let Mode::Job = self.mode {
            self.cancel();
            self.say(&format!("Job allocation {} has been revoked", self.job));
        } else {
            self.say("Job step creation interrupted");
        }
        Halt(launch::exit_error())
    }

    /// Ctrl-C: the first one reports, a second one within a second ends the tasks, a third
    /// one gives up waiting for them.
    fn interrupt(&mut self) -> Result<(), Halt> {
        if !self.running {
            return Err(self.give_up());
        }
        if self
            .timers
            .iter()
            .any(|t| matches!(t.1, Timer::Force | Timer::Kill))
        {
            return Err(self.abort());
        }
        let now = Instant::now();
        let again = self
            .interrupted
            .replace(now)
            .is_some_and(|t| now - t < Duration::from_secs(1));
        if again || self.set.quit_on_interrupt {
            self.terminate();
        } else if self.set.disable_status {
            self.forward(Signal::INT);
        } else {
            self.cmd.say("interrupt (one more within 1 sec to abort)");
            self.status_lines();
        }
        Ok(())
    }

    fn status_lines(&self) {
        let exited: Vec<u32> = self.tally.exited.iter().copied().collect();
        let running: Vec<u32> = (0..self.tasks)
            .filter(|t| !self.tally.exited.contains(t))
            .collect();
        for (tasks, state) in [(running, "running"), (exited, "exited")] {
            if !tasks.is_empty() {
                let s = if tasks.len() > 1 { "s" } else { "" };
                let tasks = text::number_set(&tasks);
                let (job, step) = (self.job, self.step);
                self.cmd
                    .say(&format!("StepId={job}.{step} task{s} {tasks}: {state}"));
            }
        }
    }

    /// Ends the tasks, firmly if they do not go by themselves.
    pub(super) fn terminate(&mut self) {
        self.cmd.say(&format!(
            "sending Ctrl-C to StepId={}.{}",
            self.job, self.step
        ));
        self.quiet_deaths = true;
        self.forward(Signal::INT);
        self.cmd
            .say("Job step aborted: Waiting up to 32 seconds for job step to finish.");
        self.after(Timer::Force, FORCE_WAIT);
    }

    /// Stops waiting; closing the connections ends what is left.
    pub(super) fn abort(&mut self) -> Halt {
        if let Mode::Job = self.mode {
            self.cancel();
        }
        Halt(self.tally.status().max(launch::exit_error()))
    }
}
