//! What the controller of the job says, and what `srun` does when it loses it.

use std::io;
use std::time::Duration;

use purr_core::job::{Job, JobState, Reason};
use purr_core::msg::{ErrorCode, JobEvent, JobSel, Reply, Request, SignalScope};
use purr_net::ServerMsg;

use super::{ANSWER_WAIT, DRAIN_WAIT, Mode, RETRY, Session, Timer, unconfirmed};
use crate::ctl::{Controller, CtlError};
use crate::launch::{self, Halt};
use crate::text;

impl Session<'_> {
    pub(super) fn adopt(&mut self, ctl: Controller) {
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort nonblocking setup on adopted controller socket
        let _ = ctl.conn().stream().set_nonblocking(true);
        self.ctl = Some(ctl);
    }

    pub(super) fn hear_ctl(&mut self) -> Result<(), Halt> {
        loop {
            let Some(ctl) = &mut self.ctl else {
                return Ok(());
            };
            match ctl.receive() {
                Ok(ServerMsg::Reply(reply)) => self.job_news(reply)?,
                Ok(_) => {}
                Err(CtlError::Unreachable(e)) if e.kind() == io::ErrorKind::WouldBlock => {
                    return Ok(());
                }
                // The job goes on without the controller; `srun` waits for it to come back.
                Err(_) => {
                    self.ctl = None;
                    self.lost = true;
                    self.after(Timer::Reconnect, RETRY);
                }
            }
        }
    }

    pub(super) fn reconnect(&mut self) -> Result<(), Halt> {
        let request = match self.mode {
            Mode::Job => Request::Reattach(self.job),
            Mode::Step { .. } => Request::Watch(self.job),
        };
        let again = self.home.try_connect().and_then(|mut ctl| {
            ctl.conn().stream().set_read_timeout(Some(ANSWER_WAIT))?;
            let reply = ctl.request(request)?;
            Ok((ctl, reply))
        });
        match again {
            Ok((ctl, reply)) => {
                self.adopt(ctl);
                self.job_news(reply)?;
                self.hear_ctl()
            }
            // Upgraded: what runs stays, and its holder says when the job is over.
            Err(CtlError::Version(_)) if self.running && self.hold() => Ok(()),
            Err(e @ CtlError::Version(_)) if !self.running => Err(self.cmd.fail(&e.to_string())),
            Err(_) => {
                self.after(Timer::Reconnect, RETRY);
                Ok(())
            }
        }
    }

    fn hold(&mut self) -> bool {
        let holder = self.home.hold(self.job).ok();
        self.holder = holder.filter(|h| h.stream().set_nonblocking(true).is_ok());
        self.holder.is_some()
    }

    pub(super) fn hear_holder(&mut self) {
        while let Some(holder) = &mut self.holder {
            match holder.recv::<bool>() {
                Ok(Some(true)) => {}
                Ok(Some(false)) => {
                    self.holder = None;
                    self.over = true;
                    self.after(Timer::Drain, DRAIN_WAIT);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return,
                // Closed without an answer: try to get back in.
                _ => {
                    // exhaustive-ok: Result<Option<bool>, io::Error> handles EOF, closed, and non-WouldBlock errors
                    self.holder = None;
                    self.after(Timer::Reconnect, RETRY);
                }
            }
        }
    }

    pub(super) fn job_news(&mut self, reply: Reply) -> Result<(), Halt> {
        let step = matches!(self.mode, Mode::Step { .. });
        match reply {
            Reply::Event(JobEvent::Waiting(_)) if step => {
                if !self.waited {
                    self.waited = true;
                    let job = self.job;
                    self.cmd.say(&format!(
                        "Job {job} step creation temporarily disabled, retrying (Job is \
                         pending execution)"
                    ));
                }
            }
            Reply::Event(JobEvent::Waiting(why)) => self.queued(why)?,
            Reply::Event(JobEvent::Started(info)) if step => self.knock_there(&info)?,
            Reply::Event(JobEvent::Started(info)) if !self.running => {
                if self.waited && !self.set.quiet {
                    self.cmd
                        .say(&format!("job {} has been allocated resources", self.job));
                }
                self.timers.retain(|t| t.1 != Timer::Immediate);
                self.attach(info)?;
            }
            Reply::Event(JobEvent::Finished(_)) if step => {
                return Err(unconfirmed(self.cmd, self.job, "Invalid job id specified"));
            }
            Reply::Event(JobEvent::Finished(record)) => self.finished(record),
            Reply::Refused(e) if step => {
                return Err(unconfirmed(self.cmd, self.job, e.code.text()));
            }
            Reply::Refused(e) => return Err(self.cmd.fail(e.code.text())),
            Reply::Event(JobEvent::Started(_) | JobEvent::Requeued)
            | Reply::Submitted { .. }
            | Reply::Estimate { .. }
            | Reply::Reserved(_)
            | Reply::Failed(_)
            | Reply::Accounted(_)
            | Reply::Undone { .. }
            | Reply::Service(_)
            | Reply::Sweep(_)
            | Reply::Dispatch(_)
            | Reply::Federation(_)
            | Reply::Artifact(_, _)
            | Reply::TriggerSet(_) => {}
        }
        Ok(())
    }

    pub(super) fn say(&self, message: &str) {
        if !self.set.quiet {
            self.cmd.say(message);
        }
    }

    fn queued(&mut self, why: Reason) -> Result<(), Halt> {
        let away = why == Reason::ReqNodeNotAvail;
        if let Some(secs) = self.set.immediate {
            if secs <= 1 {
                return Err(self.not_at_once(away));
            }
            self.after(Timer::Immediate, Duration::from_secs(secs));
        }
        if !self.waited {
            if away {
                self.say(launch::NODES_AWAY);
            }
            self.say(&format!(
                "job {} queued and waiting for resources",
                self.job
            ));
        }
        self.waited = true;
        Ok(())
    }

    /// `--immediate` cannot be met.
    pub(super) fn not_at_once(&mut self, away: bool) -> Halt {
        self.cancel();
        let why = if away {
            launch::NODES_AWAY
        } else {
            "Requested nodes are busy"
        };
        self.cmd
            .complain(&format!("Unable to allocate resources: {why}"));
        Halt(launch::exit_immediate())
    }

    fn finished(&mut self, record: Box<Job>) {
        if !self.running {
            // It ended without starting: cancelled, or waiting for what cannot happen.
            self.say("Job has been cancelled");
            self.cmd.complain(&format!(
                "Unable to allocate resources: {}",
                ErrorCode::AlreadyDone.text()
            ));
            if let Some(note) = &record.note {
                self.cmd.complain(note);
            }
        } else if record.state == JobState::NodeFail {
            let ran = self.links.iter().filter(|l| !l.holder);
            let nodes: Vec<&str> = ran.map(|l| l.node.as_str()).collect();
            self.cmd
                .complain(&format!("Node failure on {}", text::node_list(&nodes)));
        }
        self.record = Some(record);
        self.ctl = None;
        self.after(Timer::Drain, DRAIN_WAIT);
    }

    /// Withdraws the job, so that it counts as cancelled by the user rather than abandoned.
    pub(super) fn cancel(&mut self) {
        let Some(mut ctl) = self.ctl.take() else {
            return;
        };
        let socket = ctl.conn().stream();
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort blocking mode restore during cancel cleanup
        let _ = socket.set_nonblocking(false);
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort read timeout setup during cancel cleanup
        let _ = socket.set_read_timeout(Some(Duration::from_secs(5)));
        // The answer comes once the cancellation is stored.
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort cancel request during abort cleanup
        let _ = ctl.request(Request::Cancel {
            jobs: vec![JobSel::job(self.job)],
            signal: None,
            scope: SignalScope::Full,
        });
    }
}
