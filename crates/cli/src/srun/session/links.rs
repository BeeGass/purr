//! The connections to the nodes: how each is opened, and what comes over it.

use std::fs::File;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

use purr_core::ids::Run;
use purr_core::job::NodeEnd;
use purr_core::msg::{ErrorCode, Peer, RunInfo};
use purr_core::step::{FromStep, Knock, StepPart, StepRequest, ToStep};
use purr_net::{Endpoint, paths};
use rustix::event::PollFlags;
use rustix::termios;

use super::{
    GATHER, Link, Mode, REKNOCK_FAST, REKNOCK_GIVE_UP, RETRY, Session, Timer, unreachable,
};
use crate::launch::{self, Halt};
use crate::srun::streams::Feed;

fn is_reknockable(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::NotFound
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::UnexpectedEof
    )
}

/// `PURR_ATTACHABLE=1`: the tasks do not get the streams of this process, so that `sattach`
/// can join them.
pub(super) fn attachable() -> bool {
    std::env::var("PURR_ATTACHABLE").is_ok_and(|v| v == "1")
}

fn binds_hca(env: &[u8]) -> bool {
    env.rsplit(|&b| b == 0)
        .find_map(|e| e.strip_prefix(b"PURR_HCA_BIND="))
        .is_some_and(|m| m != b"none")
}

impl Session<'_> {
    /// The node of the job's cluster whose daemon runs here, if one does. Only its daemon
    /// takes descriptors; all other nodes are reached by way of [`Target::node`].
    pub(super) fn local_node(&self) -> Option<String> {
        self.home
            .is_own()
            .then(|| paths::local_node(&self.run_dir))
            .flatten()
    }

    pub(super) fn daemon(&self) -> io::Result<UnixStream> {
        UnixStream::connect(paths::node(&self.run_dir))
    }

    /// Says on `socket` what the connection is for, with the descriptors that go along.
    pub(super) fn link(
        socket: io::Result<UnixStream>,
        knock: &Knock,
        node: &str,
        streams: Vec<OwnedFd>,
    ) -> io::Result<Link> {
        let mut end = Endpoint::new(socket?)?;
        let fed = streams.is_empty();
        end.queue_with(knock, streams);
        end.flush()?;
        Ok(Link {
            end: Some(end),
            node: node.to_owned(),
            fed,
            started: false,
            holder: false,
            told: false,
            sent: 0,
            taken: None,
        })
    }

    /// A tenant never receives host descriptors. Use the remote stream
    /// protocol even when the submitting host also runs the task.
    pub(super) fn relay(&self) -> bool {
        self.extras.debug_pin.is_some()
            || self.extras.x11.is_some()
            || self.set.indexed_logs
            || attachable()
            || self.info.as_ref().is_some_and(|i| i.spec.tenant.is_some())
    }

    pub(super) fn start_log(&mut self, info: &RunInfo) -> Result<(), Halt> {
        if self.set.indexed_logs {
            let capture = crate::indexed::Capture::start(info, self.step, self.set.label);
            self.capture = Some(
                capture.map_err(|e| self.cmd.fail(&format!("cannot create indexed log: {e}")))?,
            );
        }
        Ok(())
    }

    /// A 0.1.0 shepherd reads the original requests and would silently run the
    /// ranks without PMI. The extended requests make it refuse such a step.
    fn plain_knock(&self) -> bool {
        self.extras.is_plain() && !self.pmi.offered
    }

    /// The knock that attaches to a run, with what else was asked for.
    fn attach_knock(&self, run: Run) -> Knock {
        if let Some(x11) = self.extras.x11 {
            return Knock::X11Attach(run, Box::new(self.extras.clone()), x11);
        }
        if self.plain_knock() {
            Knock::Attach(run)
        } else {
            Knock::AttachWith(run, Box::new(self.extras.clone()))
        }
    }

    /// The knock that asks for a step.
    pub(super) fn step_knock(&self, request: Box<StepRequest>) -> Knock {
        if let Some(bundle) = &self.extras.oci {
            return Knock::OciStep(request, Box::new(self.extras.clone()), bundle.clone());
        }
        if let Some(slot) = self.extras.rank_slot {
            if let Some(pin) = self.extras.debug_pin {
                return Knock::DebugRank(request, Box::new(self.extras.clone()), slot, pin);
            }
            Knock::RankShell(request, Box::new(self.extras.clone()), slot)
        } else if let Some(x11) = self.extras.x11 {
            Knock::X11Step(request, Box::new(self.extras.clone()), x11)
        } else if binds_hca(&request.spec.env) {
            Knock::HcaStep(request, Box::new(self.extras.clone()))
        } else if self.plain_knock() {
            Knock::Step(request)
        } else {
            Knock::StepWith(request, Box::new(self.extras.clone()))
        }
    }

    /// The knock that joins a node to a step.
    pub(super) fn join_knock(&self, part: StepPart) -> Knock {
        if let Some(bundle) = &self.extras.oci {
            return Knock::OciJoin(
                Box::new(part),
                Box::new(self.extras.clone()),
                bundle.clone(),
            );
        }
        if let Some(slot) = self.extras.rank_slot {
            if let Some(pin) = self.extras.debug_pin {
                return Knock::JoinDebugRank(
                    Box::new(part),
                    Box::new(self.extras.clone()),
                    slot,
                    pin,
                );
            }
            Knock::JoinRankShell(Box::new(part), Box::new(self.extras.clone()), slot)
        } else if let Some(x11) = self.extras.x11 {
            Knock::X11Join(Box::new(part), Box::new(self.extras.clone()), x11)
        } else if binds_hca(&part.spec.env) {
            Knock::HcaJoin(Box::new(part), Box::new(self.extras.clone()))
        } else if self.plain_knock() {
            Knock::Join(Box::new(part))
        } else {
            Knock::JoinWith(Box::new(part), Box::new(self.extras.clone()))
        }
    }

    /// A connection to a node that is not this one.
    pub(super) fn reach(&self, peer: &Peer, knock: &Knock) -> io::Result<Link> {
        let socket = self.home.node(&peer.name);
        let socket = socket.and_then(|conn| conn.stream().try_clone());
        Self::link(socket, knock, &peer.name, Vec::new())
    }

    /// The descriptors that go with a knock on this host. If all tasks are on this host they
    /// get standard input itself; a terminal, or input that other hosts need too, is copied
    /// through a pipe, so that `srun` reads it only when it may.
    pub(super) fn streams(&mut self, alone: bool) -> Result<Vec<OwnedFd>, Halt> {
        let stdin = rustix::stdio::stdin();
        let failed = |e: io::Error| {
            self.cmd
                .fail(&format!("Unable to pass the standard streams: {e}"))
        };
        let named = self.set.stdin.as_deref();
        let input = if named.is_some_and(|f| !f.bytes().all(|b| b.is_ascii_digit())) {
            // The node opens the file itself.
            File::open("/dev/null").map(OwnedFd::from)
        } else if alone && (self.set.pty || !termios::isatty(stdin)) {
            stdin.try_clone_to_owned()
        } else {
            io::pipe().and_then(|(reader, writer)| {
                rustix::io::ioctl_fionbio(&writer, true)?;
                self.feed = Some(Feed::new(Some(writer)));
                Ok(reader.into())
            })
        };
        let output = rustix::stdio::stdout().try_clone_to_owned();
        let errors = rustix::stdio::stderr().try_clone_to_owned();
        Ok(vec![
            input.map_err(failed)?,
            output.map_err(failed)?,
            errors.map_err(failed)?,
        ])
    }

    /// True if standard input goes to the tasks at all.
    pub(super) fn forwards_input(&self) -> bool {
        let named = self.set.stdin.as_deref();
        named.is_none_or(|f| f.bytes().all(|b| b.is_ascii_digit()))
    }

    /// Starts the tasks of a job of our own on each of its nodes.
    pub(super) fn attach(&mut self, info: Arc<RunInfo>) -> Result<(), Halt> {
        if let Err(stop) = self.start_log(&info) {
            self.cancel();
            return Err(stop);
        }
        self.running = true;
        self.tasks = info.alloc.tasks();
        self.info = Some(Arc::clone(&info));
        self.pmi
            .set_nodes(info.peers.iter().map(|p| p.name.clone()).collect());
        let local = self.local_node();
        let here = info
            .peers
            .iter()
            .position(|p| local.as_ref() == Some(&p.name));
        if (here.is_none() || self.relay()) && self.forwards_input() {
            self.feed = Some(Feed::new(None));
        }
        // What the tasks are to run is on each node before they are told to start.
        if let Some(bcast) = &self.bcast {
            for peer in &info.peers {
                if let Err(why) = bcast.send(&self.home, self.job, 0, &peer.name) {
                    self.cmd
                        .complain(&format!("REQUEST_FILE_BCAST({}): {why}", peer.name));
                    self.cancel();
                    return Err(Halt(launch::exit_error()));
                }
            }
        }
        // The node of this host first: what it gets decides how input travels. Before that
        // comes a node that others have to wait for.
        let order: Vec<usize> = if info.peers.len() > 1 && self.writes_one_file() {
            let later = info.peers.iter().skip(1);
            let knock = self.attach_knock(info.run);
            self.held.extend(later.map(|p| (p.clone(), knock.clone())));
            vec![0]
        } else {
            let others = (0..info.peers.len()).filter(|i| here != Some(*i));
            here.into_iter().chain(others).collect()
        };
        for peer in order.into_iter().map(|i| &info.peers[i]) {
            match self.attach_to(peer, info.run, info.peers.len())? {
                Ok(link) => self.links.push(link),
                Err(e) if is_reknockable(&e) => {
                    self.links.push(Link::disconnected(&peer.name));
                    self.schedule_reknock(REKNOCK_FAST);
                }
                Err(e) => return Err(unreachable(self.cmd, &peer.name)(e)),
            }
        }
        Ok(())
    }

    fn schedule_reknock(&mut self, delay: Duration) {
        let now = Instant::now();
        self.reknock_until
            .get_or_insert_with(|| now + REKNOCK_GIVE_UP);
        self.after(Timer::Reknock, delay);
    }

    /// True if tasks on several nodes may write into a file that the first node empties.
    pub(super) fn writes_one_file(&self) -> bool {
        let named = |file: &Option<String>| {
            let file = file.as_deref();
            file.is_some_and(|f| f != "/dev/null" && f.parse::<u32>().is_err())
        };
        self.set.append != Some(true) && (named(&self.set.stdout) || named(&self.set.stderr))
    }

    /// The first node has emptied the files, so the others may write.
    fn call_held(&mut self) -> Result<(), Halt> {
        let nodes = self.held.len() + 1;
        for (peer, knock) in std::mem::take(&mut self.held) {
            let is_attach = matches!(
                knock,
                Knock::Attach(_) | Knock::AttachWith(..) | Knock::X11Attach(..)
            );
            let link = match knock {
                Knock::Attach(run) | Knock::AttachWith(run, _) | Knock::X11Attach(run, _, _) => {
                    self.attach_to(&peer, run, nodes)?
                }
                knock => self.reach(&peer, &knock),
            };
            match link {
                Ok(mut link) => {
                    if let Some(end) = &mut link.end {
                        self.said.iter().for_each(|message| end.queue(message));
                        // A full socket is flushed by the loop; a broken one shows when read.
                        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=poll loop drains socket backlog and surfaces broken link on read
                        let _ = end.flush();
                    }
                    self.links.push(link);
                }
                Err(e) if is_attach && is_reknockable(&e) => {
                    self.links.push(Link::disconnected(&peer.name));
                    self.schedule_reknock(REKNOCK_FAST);
                }
                Err(e) => return Err(unreachable(self.cmd, &peer.name)(e)),
            }
        }
        if self
            .links
            .iter()
            .all(|l| l.end.is_some() || l.started || l.told)
        {
            self.said.clear();
        }
        Ok(())
    }

    /// Tells one of the `nodes` of a job of our own to start its tasks. The outer error is
    /// about this end; the inner one says that the node cannot be reached.
    fn attach_to(&mut self, peer: &Peer, run: Run, nodes: usize) -> Result<io::Result<Link>, Halt> {
        let knock = self.attach_knock(run);
        if self.local_node().as_ref() != Some(&peer.name) {
            return Ok(self.reach(peer, &knock));
        }
        let socket = match self.daemon() {
            Ok(socket) => socket,
            Err(e) => return Ok(Err(e)),
        };
        let streams = if self.relay() {
            Vec::new()
        } else {
            self.streams(nodes == 1)?
        };
        Ok(Self::link(Ok(socket), &knock, &peer.name, streams))
    }

    /// Attaches again to the nodes whose connection broke before their tasks started. A node
    /// daemon that is restarted loses the knocks it has not passed on yet.
    pub(super) fn knock_again(&mut self) -> Result<(), Halt> {
        let over = self.record.is_some() || self.over;
        let Some(info) = self.info.clone().filter(|_| !over) else {
            return Ok(());
        };
        let expired = self
            .reknock_until
            .is_some_and(|until| Instant::now() >= until);
        let mut pending = false;
        for i in 0..self.links.len() {
            let link = &self.links[i];
            if link.end.is_some() || link.started || link.told {
                continue;
            }
            let Some(peer) = info.peers.iter().find(|p| p.name == link.node) else {
                continue;
            };
            match self.attach_to(peer, info.run, info.peers.len())? {
                Ok(mut link) => {
                    if let Some(end) = &mut link.end {
                        self.said.iter().for_each(|message| end.queue(message));
                        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=poll loop drains socket backlog and surfaces broken link on read
                        let _ = end.flush();
                    }
                    self.links[i] = link;
                }
                // Not back yet.
                Err(e) if !expired && is_reknockable(&e) => {
                    pending = true;
                }
                Err(e) => {
                    self.cancel();
                    return Err(unreachable(self.cmd, &peer.name)(e));
                }
            }
        }
        if pending {
            self.after(Timer::Reknock, Duration::from_millis(100));
        } else {
            self.reknock_until = None;
            self.said.clear();
        }
        Ok(())
    }

    pub(super) fn hear_node(&mut self, i: usize, events: PollFlags) -> Result<(), Halt> {
        if events.contains(PollFlags::IN) {
            self.heard_one();
        }
        let Some(end) = self.links.get_mut(i).and_then(|l| l.end.as_mut()) else {
            return Ok(());
        };
        let mut open = !events.contains(PollFlags::OUT) || end.flush().is_ok();
        open &= end.fill().unwrap_or(false);
        let mut messages = Vec::new();
        loop {
            match end.take::<FromStep>() {
                Ok(Some(message)) => messages.push(message),
                Ok(None) => break,
                Err(e) => {
                    self.cmd.complain(&format!("{}: {e}", self.links[i].node));
                    open = false;
                    break;
                }
            }
        }
        for message in messages {
            match message {
                // The connections are replaced; nothing after this counts.
                FromStep::Refused(why) => return self.refused(i, why),
                message => self.hear(i, message)?,
            }
        }
        let due = self.timers.iter().any(|t| t.1 == Timer::Report);
        if !self.tally.unreported.is_empty() && !due {
            self.after(Timer::Report, GATHER);
        }
        if !open {
            self.closed(i)?;
        }
        Ok(())
    }

    fn hear(&mut self, i: usize, message: FromStep) -> Result<(), Halt> {
        match message {
            FromStep::Waiting => {
                if !self.waited && !self.set.quiet {
                    let job = self.job;
                    self.cmd.say(&format!(
                        "Job {job} step creation temporarily disabled, retrying (Requested \
                         nodes are busy)"
                    ));
                }
                self.waited = true;
            }
            FromStep::Granted { info, step, layout } => self.granted(&info, step, &layout)?,
            FromStep::Started => {
                self.links[i].started = true;
                self.raw_terminal();
                if i == self.lead {
                    self.call_held()?;
                }
            }
            FromStep::Output { err, task, data } => {
                if let Some(capture) = &mut self.capture
                    && let Err(e) = capture.record(&self.links[i].node, task, err, &data)
                {
                    // A full disk must not take the running tasks or their normal output with it.
                    self.cmd.complain(&format!("cannot write indexed log: {e}"));
                    self.capture = None;
                    self.capture_failed = true;
                }
                self.output(err, task, data);
            }
            FromStep::TaskExit { task, exit } => self.task_ended(i, task, exit),
            FromStep::Ended { exit, end, note } => {
                self.running = true;
                self.tally.add(exit);
                self.tally.oom |= matches!(end, NodeEnd::OutOfMemory | NodeEnd::ShardLimit);
                self.tally.failed |= matches!(end, NodeEnd::BadJob | NodeEnd::BadNode);
                self.restore_terminal();
                let node = self.links[i].node.clone();
                self.report(Some((&node, end)));
                if let Some(note) = note {
                    self.flush_output();
                    self.cmd.complain(&format!("{node}: {note}"));
                }
                self.links[i].end = None;
                self.links[i].told = true;
                if let Some(x11) = &mut self.x11 {
                    x11.close_link(i);
                }
                // Over before it had started: there is nothing for the others to add to.
                if i == self.lead {
                    self.held.clear();
                }
            }
            FromStep::Refused(why) => return self.refused(i, why),
            FromStep::Mpi(said) => self.pmi_heard(i, said),
            FromStep::Took(taken) => self.links[i].taken = Some(taken),
            FromStep::X11Open { channel } => self.x11_open(i, channel),
            FromStep::X11Data { channel, data } => self.x11_data(i, channel, &data),
            FromStep::X11Close { channel } => {
                if let Some(x11) = &mut self.x11 {
                    x11.from_step_close(i, channel);
                }
            }
            // Replies for the inspection and adoption commands.
            FromStep::Usage(_)
            | FromStep::Ready(..)
            | FromStep::Notified(_)
            | FromStep::StepUsage(_)
            | FromStep::MeasuredSteps(_)
            | FromStep::RankSlots(_)
            | FromStep::DebugPin(..)
            | FromStep::Watching(_)
            | FromStep::Skipped(_)
            | FromStep::Residents(_)
            | FromStep::Holder(_)
            | FromStep::Adopted => {}
        }
        Ok(())
    }

    fn refused(&mut self, i: usize, why: String) -> Result<(), Halt> {
        // A node where it is over has nothing to start, which says nothing about the rest.
        if self.running && why == ErrorCode::AlreadyDone.text() {
            if i == self.lead {
                self.held.clear();
            }
            self.links[i].end = None;
            self.links[i].told = true;
            self.too_late = Some(why);
            return Ok(());
        }
        match self.mode {
            Mode::Step { .. } if self.may_locate() => self.locate(Some(why)),
            Mode::Step { .. } => Err(self.no_step(&why)),
            Mode::Job => Err(self.cmd.fail(&format!("Application launch failed: {why}"))),
        }
    }

    /// True if a step that this host turned down may run on another.
    fn may_locate(&self) -> bool {
        let asked = matches!(self.mode, Mode::Step { located: true, .. });
        !asked && !self.running && !self.waited
    }

    /// A node closed its connection without saying how its tasks ended.
    fn closed(&mut self, i: usize) -> Result<(), Halt> {
        if self.links.get_mut(i).is_none_or(|l| l.end.take().is_none()) {
            return Ok(());
        }
        if let Some(x11) = &mut self.x11 {
            x11.close_link(i);
        }
        // No task runs where the step is only kept.
        if self.links[i].holder {
            return Ok(());
        }
        let node = self.links[i].node.clone();
        self.report(Some((&node, NodeEnd::Lost)));
        match self.mode {
            // The controller knows what happened and says so. A node on which nothing ran yet
            // may only have restarted its daemon, with our knock in its hands.
            Mode::Job if !self.links[i].started => {
                if self.record.is_none() && !self.over {
                    self.schedule_reknock(RETRY);
                }
                Ok(())
            }
            Mode::Step { .. } if self.may_locate() => {
                self.locate(Some("the node daemon closed the connection".into()))
            }
            // Even if all goes well there, what its tasks wrote may be missing here.
            Mode::Job | Mode::Step { .. } => {
                self.cmd
                    .complain(&format!("Lost connection to node {node}"));
                self.tally.failed = true;
                self.running = true;
                // The ranks on the other nodes wait for those of this one for ever.
                if self.pmi.offered {
                    self.pmi_abort(None);
                }
                Ok(())
            }
        }
    }

    fn send_to_link(&mut self, link: usize, message: &ToStep) {
        if let Some(end) = self.links.get_mut(link).and_then(|l| l.end.as_mut()) {
            end.queue(message);
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=poll loop drains socket backlog and surfaces broken link on read
            let _ = end.flush();
        }
    }

    fn x11_open(&mut self, link: usize, channel: u32) {
        let Some(x11) = &mut self.x11 else {
            return self.send_to_link(link, &ToStep::X11Close { channel });
        };
        if let Err(err) = x11.open(link, channel) {
            self.cmd
                .complain(&format!("X11 forwarding failed to open display: {err}"));
            self.send_to_link(link, &ToStep::X11Close { channel });
        }
    }

    fn x11_data(&mut self, link: usize, channel: u32, data: &[u8]) {
        let close = match &mut self.x11 {
            Some(x11) => x11.from_step_data(link, channel, data),
            None => Some(ToStep::X11Close { channel }),
        };
        if let Some(msg) = close {
            self.send_to_link(link, &msg);
        }
    }

    pub(super) fn x11_ready(&mut self, link: usize, channel: u32, events: PollFlags) {
        let messages = match &mut self.x11 {
            Some(x11) => x11.handle_ready(
                link,
                channel,
                events.contains(PollFlags::IN),
                events.contains(PollFlags::OUT),
            ),
            None => return,
        };
        for message in &messages {
            self.send_to_link(link, message);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reknockable_classifies_transient_daemon_restart_errors_only() {
        for kind in [
            io::ErrorKind::ConnectionRefused,
            io::ErrorKind::NotFound,
            io::ErrorKind::ConnectionReset,
            io::ErrorKind::BrokenPipe,
            io::ErrorKind::UnexpectedEof,
        ] {
            assert!(is_reknockable(&io::Error::from(kind)), "{kind:?}");
        }
        for kind in [
            io::ErrorKind::PermissionDenied,
            io::ErrorKind::InvalidInput,
            io::ErrorKind::AddrInUse,
        ] {
            assert!(!is_reknockable(&io::Error::from(kind)), "{kind:?}");
        }
        let link = Link::disconnected("n0");
        assert!(link.end.is_none());
        assert!(!link.started);
        assert!(!link.told);
        assert!(!link.holder);
    }
}
