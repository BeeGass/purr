use std::time::{Duration, Instant};

use purr_core::ids::Run;
use purr_core::msg::{Reply, Request};
use purr_core::sweep::{Answer, Operation, Status};

use crate::ctl::{Controller, CtlError};

/// Only idempotent requests are retried. A reconnection re-enters the same
/// scope and authenticates using the normal client path.
pub(super) struct Client {
    run: Run,
    connection: Option<Controller>,
}

impl Client {
    pub(super) const fn new(run: Run) -> Self {
        Self {
            run,
            connection: None,
        }
    }

    fn send(&mut self, op: Operation) -> Result<Answer, CtlError> {
        if self.connection.is_none() {
            let ctl = Controller::connect()?;
            let timeout = Some(Duration::from_secs(5));
            ctl.conn().stream().set_read_timeout(timeout)?;
            ctl.conn().stream().set_write_timeout(timeout)?;
            self.connection = Some(ctl);
        }
        let ctl = self.connection.as_mut().ok_or(CtlError::Unexpected)?;
        match ctl.request(Request::Sweep { run: self.run, op })? {
            Reply::Sweep(answer) => Ok(answer),
            Reply::Refused(e) => Err(CtlError::Refused(e)),
            Reply::Submitted { .. }
            | Reply::Estimate { .. }
            | Reply::Reserved(_)
            | Reply::Failed(_)
            | Reply::Event(_)
            | Reply::Accounted(_)
            | Reply::Undone { .. }
            | Reply::Service(_)
            | Reply::Dispatch(_)
            | Reply::Federation(_)
            | Reply::Artifact(_, _)
            | Reply::TriggerSet(_) => Err(CtlError::Unexpected),
        }
    }

    pub(super) fn ask(&mut self, op: Operation) -> Result<(Answer, Instant), String> {
        let restart = Instant::now();
        loop {
            let before = Instant::now();
            match self.send(op.clone()) {
                Ok(reply) => return Ok((reply, before)),
                Err(CtlError::Unreachable(_)) if restart.elapsed() < Duration::from_secs(20) => {
                    self.connection = None;
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(error) => return Err(error.to_string()),
            }
        }
    }

    pub(super) fn status(&mut self) -> Result<Status, String> {
        match self.ask(Operation::Status)?.0 {
            Answer::Status(status) => Ok(status),
            Answer::Granted(..) | Answer::Wait(_) | Answer::Accepted | Answer::Stale => {
                Err("unexpected sweep status response".into())
            }
        }
    }
}
