//! The connections of a run's clients: taking them over from the daemon, what they say while
//! their steps run, and what happens when they go away.

use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use purr_core::job::{JobState, NodeEnd, StepId};
use purr_core::spec::JobKind;
use purr_core::step::{FromStep, Knock, ToStep};
use purr_net::Endpoint;
use purr_net::poll::Ready;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;

use super::{Shepherd, Source, Watcher, log};
use crate::proto::ToShepherd;

/// How long clients are given to take the last output of a run that is over.
const PATIENCE: Duration = Duration::from_mins(10);

/// A connection to a client.
pub(super) struct Client {
    pub(super) token: u64,
    pub(super) end: Endpoint,
    /// What the connection is watched for: reading and writing.
    watching: (bool, bool),
    /// The tasks have not taken the input that came.
    pub(super) input_full: bool,
    /// It said something that cannot be understood; what it sends is thrown away.
    deaf: bool,
}

impl Client {
    /// True if the other side is gone, for a connection that is not being read.
    fn hung_up(&self) -> bool {
        let mut fds = [PollFd::new(&self.end, PollFlags::empty())];
        let polled = poll(&mut fds, Some(&Timespec::default()));
        matches!(polled, Ok(1..)) && fds[0].revents().intersects(PollFlags::HUP | PollFlags::ERR)
    }

    /// Reads and drops what arrived. False once the other side has closed.
    fn discard(&mut self) -> bool {
        let mut buffer = [0_u8; 4096];
        loop {
            match rustix::io::read(&self.end, &mut buffer) {
                Ok(0) => return false,
                Ok(_) | Err(Errno::INTR) => {}
                Err(e) => return e == Errno::AGAIN,
            }
        }
    }

    /// Watches for what is wanted now.
    pub(super) fn watch(&mut self, watcher: &mut Watcher) {
        let want = (!self.input_full, self.end.backlog() > 0);
        if want != self.watching
            && watcher
                .poller
                .change(&self.end, self.token, self.watching, want)
                .is_ok()
        {
            self.watching = want;
        }
    }
}

impl Shepherd {
    /// Takes over the connection of a client the daemon passed on, with what it passed.
    pub(super) fn client_arrived(&mut self, message: ToShepherd, fds: Vec<OwnedFd>) {
        let ToShepherd::Client {
            knock,
            cred,
            vouched,
            received,
            ..
        } = message
        else {
            return;
        };
        let mut fds = fds.into_iter();
        let Some(connection) = fds.next() else {
            return;
        };
        // Only the job's own user may hand descriptors to its tasks, which would otherwise
        // hold another's terminal, root's for one. Everyone else is relayed, and nothing can
        // be passed from another host.
        let own = !vouched && cred.uid == self.info.spec.cred.uid;
        let passed: Vec<OwnedFd> = fds.filter(|_| own).collect();
        self.serial += 1;
        let serial = self.serial;
        let client = match self.connect(serial, connection, &received) {
            Ok(client) => client,
            Err(e) => return log(format!("cannot talk to a client: {e}")),
        };
        if cred.uid != self.info.spec.cred.uid && cred.uid != 0 {
            return self.turn_away(client, "Access/permission denied");
        }
        match *knock {
            Knock::Attach(run) if run == self.info.run => self.attach(serial, client, passed),
            Knock::Step(request) if request.job == self.info.run.job => {
                self.request(serial, client, passed, *request);
            }
            Knock::Join(part) if part.run == self.info.run => {
                self.join(serial, client, passed, *part);
            }
            _ => self.turn_away(client, "this is not the job you asked for"),
        }
        // What came along with the knock.
        self.messages(serial);
    }

    fn connect(&mut self, serial: u32, fd: OwnedFd, received: &[u8]) -> io::Result<Client> {
        let end = Endpoint::resume(UnixStream::from(fd), received, Vec::new())?;
        let token = self.watcher.add(&end, Source::Client(serial))?;
        Ok(Client {
            token,
            end,
            watching: (true, false),
            input_full: false,
            deaf: false,
        })
    }

    pub(super) fn turn_away(&mut self, mut client: Client, why: &str) {
        client.end.queue(&FromStep::Refused(why.to_owned()));
        let _ = client.end.flush();
        self.watcher.remove(client.token, &client.end);
    }

    pub(super) fn client_ready(&mut self, serial: u32, event: Ready) {
        let Some(step) = self.steps.get_mut(&serial) else {
            return;
        };
        let Some(client) = &mut step.client else {
            return;
        };
        if event.writable {
            let _ = client.end.flush();
            client.watch(&mut self.watcher);
            step.resume(&mut self.watcher);
        }
        let open = !event.readable
            || step.client.as_mut().is_some_and(|c| {
                if c.deaf {
                    c.discard()
                } else {
                    matches!(c.end.fill(), Ok(true))
                }
            });
        self.messages(serial);
        if !open {
            self.client_gone(serial);
        }
    }

    fn messages(&mut self, serial: u32) {
        loop {
            let Some(client) = self.steps.get_mut(&serial).and_then(|s| s.client.as_mut()) else {
                return;
            };
            if client.deaf {
                return;
            }
            match client.end.take::<ToStep>() {
                Ok(Some(message)) => self.step_message(serial, message),
                Ok(None) => return,
                // A newer srun must not cost the job its life: it is only not listened to.
                Err(e) => {
                    log(format!("a client sent something unknown: {e}"));
                    client.deaf = true;
                }
            }
        }
    }

    /// Clients that are not being read are asked now and then whether they are still there.
    pub(super) fn check_silent_clients(&mut self) {
        let gone: Vec<u32> = self
            .steps
            .iter()
            .filter(|(_, s)| {
                s.client
                    .as_ref()
                    .is_some_and(|c| c.input_full && c.hung_up())
            })
            .map(|(serial, _)| *serial)
            .collect();
        for serial in gone {
            self.client_gone(serial);
        }
    }

    fn step_message(&mut self, serial: u32, message: ToStep) {
        let Some(step) = self.steps.get_mut(&serial) else {
            return;
        };
        // A client that sends its input does not mean for us to read it from anywhere else.
        if matches!(message, ToStep::Stdin(_) | ToStep::StdinEnd) {
            step.close_feed(&mut self.watcher);
        }
        match message {
            ToStep::Stdin(data) => step.input(&mut self.watcher, Some(&data)),
            ToStep::StdinEnd => step.input(&mut self.watcher, None),
            ToStep::Resize(rows, columns) => step.resize(rows, columns),
            ToStep::Signal(signal) => {
                if (1..=64).contains(&signal) {
                    self.signal_step(serial, signal);
                }
            }
        }
    }

    fn client_gone(&mut self, serial: u32) {
        let Some(step) = self.steps.get_mut(&serial) else {
            return;
        };
        if let Some(client) = step.client.take() {
            self.watcher.remove(client.token, &client.end);
        }
        // With no one to send to, output is read and dropped.
        step.resume(&mut self.watcher);
        if step.waiting {
            self.steps.remove(&serial);
            self.queue.retain(|&s| s != serial);
            return self.serve_queue();
        }
        if step.recorded {
            self.steps.remove(&serial);
            return self.serve_queue();
        }
        if self.info.spec.kind == JobKind::Run && step.plan.id == StepId::Num(0) {
            // An interactive job does not outlive its srun.
            if self.end == NodeEnd::Ended {
                self.end = NodeEnd::ClientGone;
            }
            self.note.get_or_insert_with(|| "srun went away".to_owned());
            self.end_job(None);
        } else {
            self.stop_step(serial, JobState::Cancelled);
        }
    }

    /// Writes out what is still queued for clients, as long as they take it. The run is over, so
    /// nothing else is listened to: whatever comes now would only keep this from resting.
    pub(super) fn flush_clients(&mut self) {
        let until = Instant::now() + PATIENCE;
        loop {
            let clients = self.steps.values_mut().filter_map(|s| s.client.as_mut());
            let behind: Vec<_> = clients
                .filter_map(|c| matches!(c.end.flush(), Ok(false)).then_some(&c.end))
                .collect();
            let left = until.saturating_duration_since(Instant::now());
            if behind.is_empty() || left.is_zero() {
                return;
            }
            // One that goes away wakes this as well, and then fails to take more.
            let room = |end| PollFd::new(end, PollFlags::OUT);
            let mut fds: Vec<_> = behind.into_iter().map(room).collect();
            let left = Timespec::try_from(left).unwrap_or_default();
            if !matches!(poll(&mut fds, Some(&left)), Ok(_) | Err(Errno::INTR)) {
                return;
            }
        }
    }
}
