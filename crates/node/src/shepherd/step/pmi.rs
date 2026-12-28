//! The PMI of a step on this node: what its tasks get to find the server, the server's
//! process, and what passes between it and the client of the step.
//!
//! For PMI-1 and PMI-2 each task gets one end of a socket pair, and the server is started only
//! when a task first speaks, so that a step of an MPI-less program costs no process even under
//! `MpiDefault=pmi2`. PMIx needs its server before the tasks, to tell them where it is.

mod server;

use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use purr_core::job::{JobState, StepId};
use purr_core::mpi::{Down, Mpi, Up};
use purr_core::spec::WarnSignal;
use purr_core::step::{FromStep, StepNode};
use purr_core::time::Span;
use purr_net::Endpoint;
use purr_net::poll::Ready;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::net::RecvFlags;

use super::{Failed, Plan, Step, node_trouble};
use crate::cgroup::Group;
use crate::mpi::proto::{FromServer, Serve, Setup, ToServer};
use crate::shepherd::{Kill, Shepherd, Source, Watcher, log, now, reason, stamp};

/// Most that is taken from a server before what it says is handled; it runs as the user.
const MOST: usize = 64 << 20;
/// How much more input the tasks take before the client is told.
const TELL: u64 = 64 << 10;
/// The most that waits for a server or for a client that does not take it.
const BEHIND: usize = 256 << 20;
/// How long a server may take to say its last words.
const LAST: Duration = Duration::from_secs(2);

/// The process of a server.
struct Process {
    end: Endpoint,
    token: u64,
    pidfd: OwnedFd,
}

/// What a task gets.
#[derive(Default)]
struct Given {
    /// Its end of its socket, which it keeps under this number.
    socket: Option<UnixStream>,
    variables: Vec<(String, Vec<u8>)>,
}

/// The PMI of a step on this node.
pub(in crate::shepherd) struct Pmi {
    setup: Setup,
    server: Option<Process>,
    /// Our ends of the sockets of tasks that have not spoken, by their position here.
    waiting: Vec<(u32, u64, UnixStream)>,
    given: Vec<Given>,
    /// The cgroup of the server.
    group: Option<Group>,
    /// The files of the PMIx session.
    dir: Option<PathBuf>,
    /// Input that came in messages, and how much of it the client was told is taken.
    received: u64,
    told: u64,
}

impl Pmi {
    /// Tells the server that the tasks are over, and takes what it still has to say.
    fn last_words(&mut self) -> Vec<Up> {
        let Some(server) = &mut self.server else {
            return Vec::new();
        };
        server.end.queue(&ToServer::Last);
        let until = Instant::now() + LAST;
        let mut said = Vec::new();
        loop {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort flush during last_words drain
            let _ = server.end.flush();
            let open = matches!(server.end.fill(), Ok(true));
            while let Ok(Some(message)) = server.end.take::<FromServer>() {
                if let FromServer::Up(up) = message {
                    said.push(up);
                }
            }
            let left = until.saturating_duration_since(Instant::now());
            if !open || left.is_zero() || server.end.buffered() > MOST {
                return said;
            }
            let mut fds = [PollFd::new(&server.end, PollFlags::IN)];
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort poll during last_words drain; loop checks deadline
            let _ = poll(&mut fds, Timespec::try_from(left).ok().as_ref());
        }
    }

    /// The descriptor that task `index` keeps open, and the variables it gets.
    pub(super) fn task(&mut self, index: u32) -> (Option<UnixStream>, &[(String, Vec<u8>)]) {
        match self.given.get_mut(index as usize) {
            Some(given) => (given.socket.take(), &given.variables),
            None => (None, &[]),
        }
    }

    /// Stops watching what is watched, and ends the server.
    pub(super) fn end(mut self: Box<Self>, watcher: &mut Watcher) {
        for (_, token, socket) in self.waiting.drain(..) {
            watcher.remove(token, &socket);
        }
        if let Some(server) = &self.server {
            watcher.remove(server.token, &server.end);
        }
    }
}

impl Drop for Pmi {
    fn drop(&mut self) {
        if let Some(server) = self.server.take() {
            let signal = rustix::process::Signal::KILL;
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort kill of PMI server in Drop
            let _ = rustix::process::pidfd_send_signal(&server.pidfd, signal);
            // It is gone before its files are, so that it makes none behind us.
            let mut fds = [PollFd::new(&server.pidfd, PollFlags::IN)];
            let patience = Timespec {
                tv_sec: 2,
                tv_nsec: 0,
            };
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort wait for PMI server exit in Drop
            let _ = poll(&mut fds, Some(&patience));
        }
        if let Some(dir) = self.dir.take()
            && let Err(e) = std::fs::remove_dir_all(&dir)
            && e.kind() != io::ErrorKind::NotFound
        {
            log(format!("cannot remove {}: {e}", dir.display()));
        }
        if let Some(group) = self.group.take()
            && let Err(e) = group.remove()
        {
            log(format!("cannot remove {}: {e}", group.0.display()));
        }
    }
}

impl Step {
    /// Input that came in a message.
    pub(in crate::shepherd) fn input_came(&mut self, bytes: usize) {
        if let Some(pmi) = &mut self.pmi {
            pmi.received += bytes as u64;
        }
    }

    /// Tells the client of a step with PMI how much of its input the tasks have taken, so that
    /// it sends no more than that: what it says about a fence must not wait behind input that
    /// nobody takes.
    pub(super) fn tell_taken(&mut self, watcher: &mut Watcher) {
        let Some(pmi) = &mut self.pmi else {
            return;
        };
        let inputs = self.tasks.iter().filter_map(|t| t.input.as_ref());
        let terminal = self.terminal.as_ref().map(|t| t.queue.len());
        let queued = inputs
            .map(|i| i.queue.len())
            .chain(terminal)
            .max()
            .unwrap_or(0);
        let taken = pmi.received.saturating_sub(queued as u64);
        if taken > pmi.told && (queued == 0 || taken - pmi.told >= TELL) {
            pmi.told = taken;
            self.send(watcher, &FromStep::Took(taken));
        }
    }
}

/// Whether something waits to be read on a task's socket: `Some(false)` once it is closed and
/// nothing is left, `None` while nothing has come.
fn words(socket: &UnixStream) -> Option<bool> {
    let mut first = [0; 1];
    let flags = RecvFlags::PEEK | RecvFlags::DONTWAIT;
    let got = rustix::net::recv(socket, &mut first[..], flags);
    got.ok().map(|(read, _)| read > 0)
}

/// The PMI that the environment of a step asks for, as `srun` has put it there. Every step is
/// looked at, so nothing is built to do it.
pub(super) fn asked(plan: &Plan) -> Option<Mpi> {
    if plan.id == StepId::Batch || plan.extras.rank_slot.is_some() {
        return None;
    }
    let mut entries = plan.env.rsplit(|&b| b == 0);
    let name = entries.find_map(|e| e.strip_prefix(b"SLURM_MPI_TYPE="))?;
    let name = String::from_utf8_lossy(name).to_ascii_lowercase();
    Mpi::from_name(&name).filter(|&kind| kind != Mpi::None)
}

impl Shepherd {
    /// Sets the PMI of a step up now, so that a step that cannot have it is turned down before
    /// anything of it runs: why, if it cannot.
    pub(in crate::shepherd) fn refused_mpi(
        &mut self,
        serial: u32,
        step: &mut Step,
    ) -> Option<String> {
        let here = step.plan.here(self.rank)?;
        let error = self.prepare_mpi(serial, step, here).err()?.error;
        Some(format!("cannot start the tasks: {}", reason(&error)))
    }

    /// Sets up what a step that offers PMI needs before its tasks start.
    pub(super) fn prepare_mpi(
        &mut self,
        serial: u32,
        step: &mut Step,
        here: StepNode,
    ) -> Result<(), Failed> {
        let Some(kind) = asked(&step.plan).filter(|_| step.pmi.is_none()) else {
            return Ok(());
        };
        if self.tenant.is_some() {
            return Err(io::Error::other("PMI sockets cannot cross the tenant boundary").into());
        }
        let StepId::Num(number) = step.plan.id else {
            return Ok(());
        };
        let nodes = step
            .plan
            .layout
            .iter()
            .map(|n| {
                let peer = self.info.peers.get(n.rank as usize);
                let name = peer.map_or_else(String::new, |p| p.name.clone());
                (name, n.first_task, n.tasks)
            })
            .collect();
        let node = step.plan.layout.iter().position(|n| n.rank == here.rank);
        let setup = Setup {
            job: self.info.run.job.0,
            step: number,
            nodes,
            node: node.unwrap_or(0) as u32,
            serve: Serve::Pmi,
        };
        let mut pmi = Box::new(Pmi {
            setup,
            server: None,
            waiting: Vec::new(),
            given: Vec::new(),
            group: None,
            dir: None,
            received: 0,
            told: 0,
        });
        let mark = self.phases.mark();
        let ready = match kind {
            Mpi::Pmix(major) => self.serve_pmix(serial, &mut pmi, major),
            Mpi::None | Mpi::Pmi2 => self.sockets(serial, &mut pmi, here).map_err(node_trouble),
        };
        let phase = if matches!(kind, Mpi::Pmix(_)) {
            purr_core::trace::Kind::Pmix
        } else {
            purr_core::trace::Kind::Pmi
        };
        self.phases
            .complete(mark, phase, Some(step.plan.id), ready.is_ok());
        match ready {
            Ok(()) => {
                step.pmi = Some(pmi);
                Ok(())
            }
            Err(e) => {
                pmi.end(&mut self.watcher);
                Err(e)
            }
        }
    }

    /// A socket for each task, and the variables that PMI-1 and PMI-2 clients read.
    fn sockets(&mut self, serial: u32, pmi: &mut Pmi, here: StepNode) -> io::Result<()> {
        let (id, size) = (pmi.setup.id(), pmi.setup.size());
        for index in 0..here.tasks {
            let (ours, theirs) = UnixStream::pair()?;
            let token = self.watcher.add(&ours, Source::PmiTask(serial, index))?;
            pmi.waiting.push((index, token, ours));
            let variables = [
                ("PMI_FD", theirs.as_raw_fd().to_string()),
                ("PMI_RANK", (here.first_task + index).to_string()),
                ("PMI_SIZE", size.to_string()),
                ("PMI_JOBID", id.clone()),
            ];
            let variables = variables.map(|(k, v)| (k.to_owned(), v.into_bytes()));
            pmi.given.push(Given {
                socket: Some(theirs),
                variables: variables.to_vec(),
            });
        }
        Ok(())
    }

    /// The tasks of a step are over. What its server still has to say, such as the abort of a
    /// rank that left right after it, is passed on before the server ends.
    pub(super) fn end_pmi(&mut self, serial: u32) {
        let Some(mut step) = self.steps.remove(&serial) else {
            return;
        };
        let mut said = Vec::new();
        if let Some(pmi) = &mut step.pmi {
            // A task may have written and left before its server was started.
            if pmi.server.is_none()
                && pmi.waiting.iter().any(|w| words(&w.2) == Some(true))
                && let Err(e) = self.hand_over(serial, pmi)
            {
                log(format!("cannot start the PMI server: {}", reason(&e)));
            }
            said = pmi.last_words();
        }
        self.steps.insert(serial, step);
        for up in said {
            self.pmi_up(serial, up);
        }
        if let Some(pmi) = self.steps.get_mut(&serial).and_then(|s| s.pmi.take()) {
            pmi.end(&mut self.watcher);
        }
    }

    /// A task has written to its socket for the first time, or closed it.
    pub(in crate::shepherd) fn pmi_task_ready(&mut self, serial: u32, index: u32) {
        let Some(mut step) = self.steps.remove(&serial) else {
            return;
        };
        if let Some(pmi) = &mut step.pmi {
            let at = pmi.waiting.iter().position(|w| w.0 == index);
            if let Some(at) = at {
                match words(&pmi.waiting[at].2) {
                    Some(true) => {
                        if let Err(e) = self.hand_over(serial, pmi) {
                            let why = format!("cannot start the PMI server: {}", reason(&e));
                            self.steps.insert(serial, step);
                            return self.pmi_failed(serial, &why);
                        }
                    }
                    Some(false) => {
                        // Gone without a word: there is nothing to serve.
                        let (_, token, socket) = pmi.waiting.swap_remove(at);
                        self.watcher.remove(token, &socket);
                    }
                    None => {}
                }
            }
        }
        self.steps.insert(serial, step);
    }

    /// What the server of a step says.
    pub(in crate::shepherd) fn pmi_ready(&mut self, serial: u32, event: Ready) {
        let Some(server) = self
            .steps
            .get_mut(&serial)
            .and_then(|s| s.pmi.as_mut())
            .and_then(|p| p.server.as_mut())
        else {
            return;
        };
        if event.writable {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort poller update on writable PMI server socket
            let _ = server.watch(&mut self.watcher);
        }
        if !event.readable {
            return;
        }
        let open = matches!(server.end.fill(), Ok(true));
        let mut said = Vec::new();
        let garbled = loop {
            match server.end.take::<FromServer>() {
                Ok(Some(message)) => said.push(message),
                Ok(None) => break server.end.buffered() > MOST,
                Err(_) => break true,
            }
        };
        // What it is given to hold is bounded: it runs as the user.
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=drop unexpected FDs from unprivileged PMI server
        let _ = server.end.take_fds();
        for message in said {
            match message {
                FromServer::Up(up) => self.pmi_up(serial, up),
                FromServer::Failed(why) => return self.pmi_failed(serial, &why),
                FromServer::Ready(_) => {}
            }
        }
        if garbled || !open {
            self.pmi_failed(serial, "the PMI server ended");
        }
    }

    /// Passes what the server says on to the client, after what the node does itself.
    fn pmi_up(&mut self, serial: u32, up: Up) {
        if let Up::Fence { group, .. } = &up {
            self.phases.fence(serial, group);
        }
        if let Up::Abort { .. } = up {
            self.kill_aborted(serial);
        }
        if let Some(step) = self.steps.get_mut(&serial) {
            step.send(&mut self.watcher, &FromStep::Mpi(up));
            let behind = step
                .client
                .as_ref()
                .is_some_and(|c| c.end.backlog() > BEHIND);
            if behind {
                self.pmi_failed(serial, "the client does not take what the PMI server says");
            }
        }
    }

    /// Ends the tasks of a step at once, as a rank asked, saying what Slurm says.
    fn kill_aborted(&mut self, serial: u32) {
        let Some(step) = self.steps.get(&serial) else {
            return;
        };
        let (Some(pmi), StepId::Num(number)) = (&step.pmi, step.plan.id) else {
            return;
        };
        if step.kill.is_some() {
            return;
        }
        let first = pmi.setup.nodes.first().map_or("", |n| n.0.as_str());
        let job = self.info.run.job;
        let text = format!(
            "slurmstepd: error: *** STEP {job}.{number} ON {first} CANCELLED AT {} DUE to SIGNAL \
             Killed ***\n",
            stamp(now())
        );
        self.tell(serial, &text);
        let now = Instant::now();
        let kill = Kill {
            again: now,
            give_up: now
                + Duration::from_millis(self.order.params.unkillable_after.0.max(0) as u64),
        };
        let signal = WarnSignal {
            signal: libc::SIGKILL,
            before: Span(0),
            batch_only: false,
        };
        self.stop_step_with(serial, JobState::Failed, kill, Some(signal));
    }

    /// The server is gone or cannot do its work: the step cannot go on.
    fn pmi_failed(&mut self, serial: u32, why: &str) {
        let Some(step) = self.steps.get_mut(&serial) else {
            return;
        };
        let Some(pmi) = step.pmi.take() else {
            return;
        };
        // Once its tasks are over, the server's end is of no consequence.
        let over = step.all_exited() || step.kill.is_some();
        let first = step.plan.here(self.rank).map_or(0, |n| n.first_task);
        pmi.end(&mut self.watcher);
        if over {
            return;
        }
        log(why);
        let peer = self.info.peers.get(self.rank);
        let name = peer.map_or("", |p| p.name.as_str());
        let text = format!("slurmstepd: error: {name}: {why}\n");
        self.tell(serial, &text);
        let up = Up::Abort {
            rank: first,
            code: None,
            why: why.to_owned(),
        };
        if let Some(step) = self.steps.get_mut(&serial) {
            step.send(&mut self.watcher, &FromStep::Mpi(up));
        }
        self.stop_step(serial, JobState::Failed);
    }

    /// What the client of a step has for its server.
    pub(in crate::shepherd) fn pmi_down(&mut self, serial: u32, down: Down) {
        if let Down::Fence {
            group, more: false, ..
        } = &down
        {
            self.phases.released(serial, group);
        }
        let Some(server) = self
            .steps
            .get_mut(&serial)
            .and_then(|s| s.pmi.as_mut())
            .and_then(|p| p.server.as_mut())
        else {
            return;
        };
        server.end.queue(&ToServer::Down(down));
        let sent = server.watch(&mut self.watcher);
        if server.end.backlog() > BEHIND {
            self.pmi_failed(serial, "the PMI server does not keep up");
        } else if let Err(e) = sent {
            self.pmi_failed(
                serial,
                &format!("cannot reach the PMI server: {}", reason(&e)),
            );
        }
    }
}

impl Process {
    /// Sends what is queued, and watches for room if not all of it went.
    fn watch(&mut self, watcher: &mut Watcher) -> io::Result<()> {
        let done = self.end.flush()?;
        watcher.poller.set_write(&self.end, self.token, !done)
    }
}
