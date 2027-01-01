//! What the daemon says to the shepherd and the signals that reach it: how both are passed on
//! to the job, and how the job is stopped and resumed.

use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use purr_core::job::{EndCause, Exit, NodeEnd, StepId};
use purr_core::msg::{CtlMsg, SignalScope};
use purr_core::spec::JobKind;
use purr_core::step::FromStep;
use purr_net::Endpoint;

use super::{Shepherd, Source, log};
use crate::proto::{Envelope, FromShepherd, ToShepherd, Watching};
use crate::spool;

/// Everything here is ended at once when the machine is shut down: how much later than a task
/// the shepherd may hear of it.
const TOGETHER: Duration = Duration::from_millis(50);
/// How many different signals wait for the start of a job.
const OWED: usize = 64;

impl Shepherd {
    pub(super) fn accept(&mut self) {
        while let Ok((stream, _)) = self.listener.accept() {
            let Ok(end) = Endpoint::new(stream) else {
                continue;
            };
            let uid = end.cred().uid;
            if uid != 0 && uid != rustix::process::geteuid().as_raw() {
                continue;
            }
            // A newer daemon replaces the one before it.
            if let Some((token, old)) = self.daemon.take() {
                self.watcher.remove(token, &old);
            }
            if let Ok(token) = self.watcher.add(&end, Source::Daemon) {
                self.daemon = Some((token, end));
                if self.unkillable {
                    self.tell_daemon(FromShepherd::Unkillable);
                }
            }
        }
    }

    pub(super) fn signalled(&mut self) {
        self.signals.clear();
        if purr_sys::signal::take() & (1 << libc::SIGTERM) == 0 {
            return;
        }
        self.terminated = true;
        // What has ended by itself keeps its result, even if we have not heard of it yet.
        self.collect();
        if self.ending.is_none() && self.end == NodeEnd::Ended && !self.job_step_over() {
            self.end = NodeEnd::Lost;
        }
        self.end_job(Some("DUE to SIGNAL Terminated"));
    }

    /// True if what ended like this did not do so by itself, but with everything here. It may
    /// have died of its SIGTERM before we hear of ours.
    pub(super) fn ended_with_all(&mut self, exit: Exit) -> bool {
        const TERM: u8 = libc::SIGTERM as u8;
        // A shell says it with its exit code if the signal has ended what it waited for.
        if exit.signal != TERM && exit.code != 128 + TERM {
            return false;
        }
        let until = Instant::now() + TOGETHER;
        while !self.terminated && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(2));
            self.terminated = purr_sys::signal::take() & (1 << TERM) != 0;
        }
        self.terminated
    }

    /// Writes down who watches over the run, for a daemon that cannot ask.
    pub(super) fn note_watching(&self) {
        let watching = Watching {
            pid: std::process::id(),
            group: self.group.as_ref().map(|g| g.0.clone()),
            ending: self.ending.is_some(),
            measured: true,
        };
        let path = self.dir.join(spool::SHEPHERD);
        if let Err(e) = spool::write(&path, watching.write().as_bytes()) {
            log(format!("cannot write {}: {e}", path.display()));
        }
    }

    pub(super) fn tell_daemon(&mut self, message: FromShepherd) {
        if let Some((_, end)) = &mut self.daemon {
            end.queue(&message);
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort flush to daemon; disconnect is detected on read
            let _ = end.flush();
        }
    }

    pub(super) fn daemon_ready(&mut self) {
        let Some((_, end)) = &mut self.daemon else {
            return;
        };
        let mut open = matches!(end.fill(), Ok(true));
        self.passed.extend(end.take_fds());
        let mut envelopes = Vec::new();
        loop {
            match end.take::<Envelope>() {
                Ok(Some(e)) => envelopes.push(e),
                Ok(None) => break,
                Err(e) => {
                    log(format!("the daemon sent nonsense: {e}"));
                    open = false;
                    break;
                }
            }
        }
        if !open && let Some((token, end)) = self.daemon.take() {
            self.watcher.remove(token, &end);
        }
        for envelope in envelopes {
            let count = usize::from(envelope.fds).min(self.passed.len());
            let fds: Vec<OwnedFd> = self.passed.drain(..count).collect();
            match envelope.open() {
                Some(ToShepherd::Control(order)) => self.control(order),
                Some(client @ ToShepherd::Client { .. }) if self.ready || client.before_start() => {
                    self.client_arrived(client, fds);
                }
                Some(client @ ToShepherd::Client { .. }) => self.early.push((client, fds)),
                Some(ToShepherd::GpuUse(cards)) => self.measure(&cards),
                Some(ToShepherd::Measurements { steps, energy }) => self.account(steps, energy),
                Some(ToShepherd::SharedEnergy(energy)) => self.account_shared_energy(energy),
                Some(ToShepherd::Pause(on)) => {
                    self.paused = on && self.ending.is_none();
                    self.stop_or_go();
                }
                Some(ToShepherd::Leave) => self.leave(true),
                None => Self::not_understood(fds),
            }
        }
    }

    /// An order from a newer daemon. A client that came with it is told so.
    fn not_understood(fds: Vec<OwnedFd>) {
        log("an order of a newer daemon is not understood");
        let client = fds.into_iter().next().map(UnixStream::from);
        if let Some(Ok(mut end)) = client.map(|c| Endpoint::resume(c, &[], Vec::new())) {
            let why = "the job was started by an older version of purr";
            end.queue(&FromStep::Refused(why.to_owned()));
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort flush of Refused reply for unknown daemon order
            let _ = end.flush();
        }
    }

    fn control(&mut self, message: CtlMsg) {
        match message {
            CtlMsg::End { cause, .. } => {
                let why = match cause {
                    EndCause::Cancelled(_) => Some("DUE to SIGNAL Terminated"),
                    EndCause::Requeue { .. } => Some("DUE TO JOB REQUEUE"),
                    EndCause::NodeFail => {
                        Some("DUE TO NODE FAILURE, SEE SLURMCTLD LOG FOR DETAILS")
                    }
                    EndCause::Yield => return self.leave(false),
                    EndCause::GpuIdle => Some("DUE TO IDLE GPUS"),
                    EndCause::UsageLimit => Some("DUE TO TIME LIMIT"),
                    EndCause::ScopeEnded => Some("DUE TO THE END OF ITS SCOPE"),
                    EndCause::ClientGone => {
                        // What is over already has ended by itself, wherever its client is.
                        let over = self.ending.is_some() || self.job_step_over();
                        if self.end == NodeEnd::Ended && !over {
                            self.end = NodeEnd::ClientGone;
                        }
                        None
                    }
                    EndCause::Done | EndCause::Released(_) => None,
                };
                self.end_job(why);
            }
            CtlMsg::Signal { signal, scope, .. } => self.signal(signal, scope),
            CtlMsg::Limit { limit, .. } => self.limit = limit,
            CtlMsg::Freeze { on, .. } => {
                if on && self.ending.is_some() {
                    return;
                }
                self.suspended = on;
                self.stop_or_go();
            }
            CtlMsg::Welcome { .. }
            | CtlMsg::Refused(_)
            | CtlMsg::Launch(_)
            | CtlMsg::Seed(..)
            | CtlMsg::Invite { .. }
            | CtlMsg::ArmCancel(..)
            | CtlMsg::SpreadCancel(..)
            | CtlMsg::Reboot(_)
            | CtlMsg::CheckMemory(_)
            | CtlMsg::Confirm(_)
            | CtlMsg::Probe(_)
            | CtlMsg::AbortProbe(_) => {}
        }
    }

    pub(super) fn signal(&mut self, signal: i32, scope: SignalScope) {
        if !(1..=64).contains(&signal) {
            return;
        }
        let starts_something = match self.info.spec.kind {
            JobKind::Batch => self.rank == 0,
            JobKind::Run => true,
            JobKind::Alloc => false,
        };
        if starts_something && self.steps.is_empty() && self.ending.is_none() {
            if self.owed.len() < OWED && !self.owed.contains(&(signal, scope)) {
                self.owed.push((signal, scope));
            }
            return;
        }
        let chosen: Vec<u32> = self
            .running_steps()
            .filter(|(_, step)| match scope {
                SignalScope::Batch => false,
                SignalScope::Steps => step.plan.id != StepId::Batch,
                SignalScope::Full => true,
                SignalScope::Step(n) => step.plan.id == StepId::Num(n),
            })
            .map(|(serial, _)| *serial)
            .collect();
        if scope == SignalScope::Batch {
            self.signal_script(signal);
        }
        for serial in chosen {
            self.signal_step(serial, signal);
        }
    }

    /// Signals only the batch script's own process.
    pub(super) fn signal_script(&self, signal: i32) {
        let script = self
            .running_steps()
            .find(|(_, s)| s.plan.id == StepId::Batch)
            .and_then(|(_, s)| s.tasks.first())
            .filter(|t| t.exit.is_none());
        if let Some(task) = script {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort signal to batch script task; process may already have exited
            let _ = purr_sys::process::kill(task.pid as i32, signal);
        }
    }

    /// Stops or resumes the job, as an administrator and the owners of its GPU want it.
    pub(super) fn stop_or_go(&mut self) {
        let on = self.suspended || self.paused;
        if on == self.frozen.is_some() {
            return;
        }
        match self.frozen.take() {
            // No time passes for a job that does not run.
            Some(since) => {
                let pause = since.elapsed();
                self.phases.resume(pause);
                self.started += pause;
                for step in self.steps.values_mut() {
                    if let Some(deadline) = &mut step.deadline {
                        *deadline += pause;
                    }
                }
            }
            None => self.frozen = Some(Instant::now()),
        }
        let frozen = self.group.as_ref().map(|g| g.freeze(on));
        if !matches!(frozen, Some(Ok(()))) {
            self.signal_job(if on { libc::SIGSTOP } else { libc::SIGCONT });
        }
    }
}
