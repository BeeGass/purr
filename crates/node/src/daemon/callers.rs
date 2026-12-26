//! Clients that have connected and are not yet with their run: how many may wait, for how
//! long, and where they are passed on to.

use std::os::fd::OwnedFd;
use std::time::Instant;

use purr_core::ids::{JobId, Run};
use purr_core::job::NodeEnd;
use purr_core::msg::Report;
use purr_core::spec::Cred;
use purr_core::step::{FromStep, Knock};

use super::{Caller, Daemon, log, push};
use crate::proto::ToShepherd;

/// Most connections that have not been passed on yet.
const CALLERS: usize = 256;
/// Most of those from one user, so that others still get through.
const CALLERS_OF_ONE: usize = 64;
/// How far a client may be ahead of being passed on. More waits in its socket.
const AHEAD: usize = 1 << 20;
/// Far more than any command and environment a client could ask to have run.
const LONGEST_KNOCK: usize = 8 << 20;

impl Daemon {
    pub(super) fn accept(&mut self) {
        loop {
            match self.listener.accept() {
                Ok(Some(end)) => {
                    let uid = end.cred().uid;
                    let theirs = self.callers.values().filter(|c| c.end.cred().uid == uid);
                    if self.callers.len() >= CALLERS || uid != 0 && theirs.count() >= CALLERS_OF_ONE
                    {
                        continue;
                    }
                    let token = self.token();
                    if self.poller.add(&end, token, false).is_ok() {
                        let caller = Caller {
                            end,
                            knock: None,
                            since: Instant::now(),
                        };
                        self.callers.insert(token, caller);
                    }
                }
                Ok(None) => return,
                Err(e) => return log(format!("cannot accept a client: {e}")),
            }
        }
    }

    pub(super) fn caller_ready(&mut self, token: u64) {
        let Some(caller) = self.callers.get_mut(&token) else {
            return;
        };
        let open = matches!(caller.end.fill(), Ok(true));
        if caller.knock.is_none() {
            match caller.end.take::<Knock>() {
                Ok(Some(knock)) => {
                    caller.knock = Some(knock);
                    caller.since = Instant::now();
                }
                Ok(None) if caller.end.buffered() <= LONGEST_KNOCK => {}
                Ok(None) | Err(_) => return self.drop_caller(token),
            }
        }
        self.route(token);
        if !open {
            self.drop_caller(token);
        } else if let Some(caller) = self.callers.get(&token)
            && caller.knock.is_some()
            && caller.end.buffered() > AHEAD
        {
            // The shepherd that takes the connection over reads the rest.
            let _ = self.poller.remove(&caller.end);
        }
    }

    fn drop_caller(&mut self, token: u64) {
        if let Some(caller) = self.callers.remove(&token) {
            let _ = self.poller.remove(&caller.end);
        }
    }

    pub(super) fn refuse(&mut self, token: u64, why: &str) {
        if let Some(mut caller) = self.callers.remove(&token) {
            let _ = self.poller.remove(&caller.end);
            caller.end.queue(&FromStep::Refused(why.to_owned()));
            // A short message on a quiet socket; a client that does not take it loses it.
            let _ = caller.end.flush();
        }
    }

    fn latest_run(&self, job: JobId) -> Option<Run> {
        let all = Run { job, attempt: 0 }..=Run {
            job,
            attempt: u32::MAX,
        };
        self.runs.range(all).next_back().map(|(run, _)| *run)
    }

    /// The run a knock is about, if this node knows its job.
    fn run_of(&self, knock: &Knock) -> Option<Run> {
        match knock {
            Knock::Attach(run) => Some(*run),
            Knock::Join(part) => Some(part.run),
            Knock::Step(request) => self.latest_run(request.job),
        }
    }

    /// Passes a client on, if the run it wants is here. Otherwise it waits.
    fn route(&mut self, token: u64) {
        let Some(caller) = self.callers.get(&token) else {
            return;
        };
        let Some(knock) = &caller.knock else {
            return;
        };
        let Some(run) = self.run_of(knock) else {
            return;
        };
        let Some(record) = self.runs.get(&run) else {
            return;
        };
        let cred = caller.end.cred();
        if cred.uid != record.facts.owner && cred.uid != 0 {
            return self.refuse(token, "Access/permission denied");
        }
        match &record.report {
            None => self.hand_over(token, run),
            // It never ran here, and the client should hear why.
            Some(Report {
                end: NodeEnd::BadNode | NodeEnd::BadJob,
                note: Some(why),
                ..
            }) => {
                let why = why.clone();
                self.refuse(token, &why);
            }
            Some(_) => self.refuse(token, "Job/step already completing or completed"),
        }
    }

    pub(super) fn serve_callers(&mut self) {
        let waiting: Vec<u64> = self.callers.keys().copied().collect();
        for token in waiting {
            self.route(token);
        }
    }

    /// Gives a client's connection to the shepherd of its run.
    fn hand_over(&mut self, token: u64, run: Run) {
        let Some(mut caller) = self.callers.remove(&token) else {
            return;
        };
        // Before the descriptor goes elsewhere: the watch would outlive our copy.
        let _ = self.poller.remove(&caller.end);
        let Some(knock) = caller.knock.take() else {
            return;
        };
        let Some((shepherd_token, shepherd)) =
            self.runs.get_mut(&run).and_then(|r| r.shepherd.as_mut())
        else {
            return;
        };
        let cred: Cred = caller.end.cred().clone();
        let vouched = caller.end.is_vouched();
        let (stream, received, mut passed) = caller.end.into_parts();
        passed.truncate(3);
        let message = ToShepherd::Client {
            knock: Box::new(knock),
            cred,
            vouched,
            received,
        };
        let mut fds = vec![OwnedFd::from(stream)];
        fds.append(&mut passed);
        shepherd.queue_with(&message.envelope(fds.len()), fds);
        if push(&self.poller, shepherd, *shepherd_token).is_err() {
            self.shepherd_gone(run);
        }
    }
}
