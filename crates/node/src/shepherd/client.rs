//! The connections of a run's clients: taking them over from the daemon, what they say while
//! their steps run, and what happens when they go away.

use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use purr_core::job::{JobState, NodeEnd, StepId};
use purr_core::spec::JobKind;
use purr_core::step::{Extras, FromStep, Knock, ToStep};
use purr_net::Endpoint;
use purr_net::poll::Ready;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;

use super::{Shepherd, Source, Watcher, log};
use crate::proto::ToShepherd;

/// How long clients are given to take the last output of a run that is over.
pub(super) const PATIENCE: Duration = Duration::from_mins(10);
/// How long whoever only asked for something is given to take the answer.
const LEAVING: Duration = Duration::from_secs(10);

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
    pub(super) fn hung_up(&self) -> bool {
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
        let own =
            self.info.spec.tenant.is_none() && !vouched && cred.uid == self.info.spec.cred.uid;
        let exact = matches!(&*knock, Knock::DebugRank(..) | Knock::JoinDebugRank(..));
        let passed: Vec<OwnedFd> = fds.filter(|_| own && !exact).collect();
        self.serial += 1;
        let serial = self.serial;
        let client = match self.connect(serial, connection, &received) {
            Ok(client) => client,
            Err(e) => return log(format!("cannot talk to a client: {e}")),
        };
        if cred.uid != self.info.spec.cred.uid && cred.uid != 0 {
            return self.turn_away(client, "Access/permission denied");
        }
        if self.info.spec.tenant.is_some()
            && (self.tenant.is_none()
                || self.ending.is_some()
                || !matches!(
                    &*knock,
                    Knock::Attach(_) | Knock::AttachWith(..) | Knock::StepUsage { .. }
                ))
        {
            return self.turn_away(client, "tenant jobs do not accept additional host sessions");
        }
        // What a knock does not say is as `srun` has it by default.
        let owner = cred.uid == self.info.spec.cred.uid;
        let knock = match *knock {
            Knock::DebugPin(slot) => {
                let reply = match self.pin_rank(slot, owner) {
                    Ok(pin) => FromStep::DebugPin(slot, pin),
                    Err(why) => FromStep::Refused(why.to_string()),
                };
                return self.answer(serial, client, &reply);
            }
            Knock::DebugRank(request, mut extras, slot, pin) => {
                extras.debug_pin = Some(pin);
                Knock::RankShell(request, extras, slot)
            }
            Knock::JoinDebugRank(part, mut extras, slot, pin) => {
                extras.debug_pin = Some(pin);
                Knock::JoinRankShell(part, extras, slot)
            }
            knock => knock,
        };
        let (knock, extras) = match knock {
            Knock::RankSlots(run, rank) => {
                if !owner {
                    return self.turn_away(client, "only the job owner may select a rank");
                }
                if run != self.info.run || self.ending.is_some() || self.frozen.is_some() {
                    return self.turn_away(client, "the requested attempt is not running");
                }
                let reply = FromStep::RankSlots(self.rank_slots(rank));
                return self.answer(serial, client, &reply);
            }
            Knock::RankShell(request, mut extras, slot) => {
                if let Err(why) = self.check_rank_shell(slot, owner, &request.spec, &extras, None) {
                    return self.turn_away(client, why);
                }
                extras.rank_slot = Some(slot);
                (Knock::Step(request), *extras)
            }
            Knock::JoinRankShell(part, mut extras, slot) => {
                if let Err(why) =
                    self.check_rank_shell(slot, owner, &part.spec, &extras, Some(&part))
                {
                    return self.turn_away(client, why);
                }
                extras.rank_slot = Some(slot);
                (Knock::Join(part), *extras)
            }
            Knock::AttachWith(run, extras) => (Knock::Attach(run), *extras),
            Knock::X11Attach(run, mut extras, x11) => {
                extras.x11 = Some(x11);
                (Knock::Attach(run), *extras)
            }
            Knock::OciStep(request, mut extras, bundle) => {
                extras.oci = Some(bundle);
                (Knock::Step(request), *extras)
            }
            Knock::OciJoin(part, mut extras, bundle) => {
                extras.oci = Some(bundle);
                (Knock::Join(part), *extras)
            }
            Knock::X11Step(request, mut extras, x11) => {
                extras.x11 = Some(x11);
                (Knock::Step(request), *extras)
            }
            Knock::X11Join(part, mut extras, x11) => {
                extras.x11 = Some(x11);
                (Knock::Join(part), *extras)
            }
            Knock::StepWith(request, extras) | Knock::HcaStep(request, extras) => {
                (Knock::Step(request), *extras)
            }
            Knock::JoinWith(part, extras) | Knock::HcaJoin(part, extras) => {
                (Knock::Join(part), *extras)
            }
            knock => (knock, Extras::default()),
        };
        match knock {
            Knock::Attach(run) if run == self.info.run => {
                self.attach(serial, client, passed, extras);
            }
            Knock::Step(request) if request.job == self.info.run.job => {
                self.request(serial, client, passed, *request, extras);
            }
            Knock::Join(part) if part.run == self.info.run => {
                self.join(serial, client, passed, *part, extras);
            }
            Knock::StepUsage { job, over } if job == self.info.run.job => {
                let usage = FromStep::StepUsage(Box::new(self.usage(over)));
                return self.answer(serial, client, &usage);
            }
            Knock::MeasuredSteps(job) if job == self.info.run.job => {
                let usage = FromStep::MeasuredSteps(Box::new(self.usage(true)));
                return self.answer(serial, client, &usage);
            }
            Knock::Ready(run) if run == self.info.run => {
                let ready = self.ready && self.ending.is_none() && !self.suspended && !self.paused;
                return self.answer(serial, client, &FromStep::Ready(run, ready));
            }
            Knock::Processes(run) if run == self.info.run && self.ending.is_none() => {
                let view = FromStep::StepUsage(Box::new(self.usage(false)));
                return self.answer(serial, client, &view);
            }
            Knock::Notify(run, text) if run == self.info.run && self.rank == 0 => {
                if !purr_core::step::valid_notice(&text) {
                    return self.turn_away(client, "invalid notification");
                }
                if self.ending.is_some() || self.running_steps().next().is_none() {
                    return self.turn_away(client, "no active diagnostic stream");
                }
                if self.running_steps().any(|(_, step)| {
                    step.client
                        .as_ref()
                        .is_some_and(|c| c.end.backlog() > 128 << 10)
                }) {
                    return self.turn_away(client, "job output is backlogged");
                }
                self.tell_job(&format!("purr: job {}: {text}\n", run.job));
                return self.answer(serial, client, &FromStep::Notified(run));
            }
            Knock::Watch { job, step } if job == self.info.run.job => {
                return self.watch(serial, client, step);
            }
            Knock::File(spec) if spec.job == self.info.run.job => {
                return self.receive(serial, client, *spec, None, None);
            }
            Knock::FileRelay(relay) if relay.spec.job == self.info.run.job => {
                return self.receive(
                    serial,
                    client,
                    relay.spec,
                    None,
                    Some((relay.treewidth, relay.targets)),
                );
            }
            Knock::Layer { run, file, digest }
                if run == self.info.run
                    && run.job == file.job
                    && file.mode == 0o400
                    && file.times.is_none()
                    && !file.make_dir
                    && !file.remove
                    && std::path::Path::new(&file.path)
                        .file_name()
                        .and_then(|n| n.to_str())
                        == Some(purr_net::layer::hex(&digest).as_str()) =>
            {
                return self.receive(serial, client, *file, Some(digest), None);
            }
            Knock::Adopt { job, pid } if job == self.info.run.job && cred.uid == 0 && !vouched => {
                self.adopt(client, pid);
            }
            _ => self.turn_away(client, "this is not the job you asked for"),
        }
        // What came along with the knock.
        self.messages(serial);
    }

    /// Sends a last message and closes the connection once it is gone, without waiting for
    /// whoever takes it.
    pub(super) fn answer(&mut self, serial: u32, mut client: Client, message: &FromStep) {
        client.end.queue(message);
        self.dismiss(serial, client, LEAVING);
    }

    /// Closes a connection once what is queued for it is gone.
    pub(super) fn dismiss(&mut self, serial: u32, mut client: Client, wait: Duration) {
        if !matches!(client.end.flush(), Ok(false)) {
            return self.watcher.remove(client.token, &client.end);
        }
        client.watch(&mut self.watcher);
        let until = Instant::now() + wait;
        self.leaving.push((serial, client, until));
    }

    /// Sends more of what a connection that is on its way out still has to take.
    fn leaving_ready(&mut self, at: usize, event: Ready) {
        let Some((_, client, _)) = self.leaving.get_mut(at) else {
            return;
        };
        let closed = event.readable && !client.discard();
        if closed || !matches!(client.end.flush(), Ok(false)) {
            let (_, client, _) = self.leaving.swap_remove(at);
            return self.watcher.remove(client.token, &client.end);
        }
        client.watch(&mut self.watcher);
    }

    /// Gives up on whoever does not take what was queued for them.
    pub(super) fn expire_leaving(&mut self, now: Instant) {
        while let Some(at) = self.leaving.iter().position(|l| l.2 <= now) {
            let (_, client, _) = self.leaving.swap_remove(at);
            self.watcher.remove(client.token, &client.end);
        }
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
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort flush of Refused reply before removing watcher
        let _ = client.end.flush();
        self.watcher.remove(client.token, &client.end);
    }

    pub(super) fn client_ready(&mut self, serial: u32, event: Ready) {
        if let Some(at) = self.leaving.iter().position(|l| l.0 == serial) {
            return self.leaving_ready(at, event);
        }
        if self.sender_ready(serial, event) {
            return;
        }
        let Some(step) = self.steps.get_mut(&serial) else {
            return self.tap_ready(serial, event);
        };
        let Some(client) = &mut step.client else {
            return;
        };
        if event.writable {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort writable flush; disconnect is detected on read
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
        for step in self.steps.values_mut() {
            step.audience.drop_silent(&mut self.watcher);
        }
        self.drop_silent_senders();
    }

    fn step_message(&mut self, serial: u32, message: ToStep) {
        let Some(step) = self.steps.get_mut(&serial) else {
            return;
        };
        // A client that sends its input does not mean for us to read it from anywhere else.
        if matches!(
            message,
            ToStep::Stdin(_) | ToStep::StdinEnd | ToStep::StdinFor(..) | ToStep::StdinEndFor(_)
        ) {
            step.close_feed(&mut self.watcher);
        }
        match message {
            ToStep::Stdin(data) => {
                step.input_came(data.len());
                step.input(&mut self.watcher, None, Some(&data));
            }
            ToStep::StdinEnd => step.input(&mut self.watcher, None, None),
            ToStep::StdinFor(task, data) => step.input(&mut self.watcher, Some(task), Some(&data)),
            ToStep::StdinEndFor(task) => step.input(&mut self.watcher, Some(task), None),
            ToStep::Start => self.start_held(serial),
            ToStep::Resize(rows, columns) => step.resize(rows, columns),
            ToStep::Signal(signal) => {
                if (1..=64).contains(&signal) {
                    self.signal_step(serial, signal);
                }
            }
            ToStep::Mpi(down) => self.pmi_down(serial, down),
            ToStep::X11Data { channel, data } => self.x11_down_data(serial, channel, &data),
            ToStep::X11Close { channel } => self.x11_down_close(serial, channel),
            // Compressed broadcast blocks are handled on file-transfer connections.
            ToStep::StdinLz4 { .. } => {}
        }
    }

    fn client_gone(&mut self, serial: u32) {
        let Some(step) = self.steps.get_mut(&serial) else {
            return;
        };
        if let Some(client) = step.client.take() {
            self.watcher.remove(client.token, &client.end);
        }
        step.close_x11(&mut self.watcher);
        // With no one to send to, output is read and dropped.
        step.resume(&mut self.watcher);
        if step.waiting {
            self.steps.remove(&serial);
            self.queue.retain(|&s| s != serial);
            return self.serve_queue();
        }
        // One that only kept a step gives back what it took.
        if step.recorded || step.holder {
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
            self.expire_leaving(Instant::now());
            let clients = self.steps.values_mut().filter_map(|s| s.client.as_mut());
            let leaving = self.leaving.iter_mut().map(|l| &mut l.1);
            let behind: Vec<_> = clients
                .chain(leaving)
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
