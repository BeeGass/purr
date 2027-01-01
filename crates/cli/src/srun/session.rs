//! The client side of running tasks: the connections to the nodes that run them, the news of
//! the job from its controller, the standard streams and the signals of `srun`.
//!
//! Everything happens in one loop around `poll`, so that a full pipe, a silent node or a lost
//! controller never keeps a signal from being seen. Once the tasks run, the nodes say how they
//! end; the controller only confirms the record, so losing it never ends a job.

mod controller;
mod links;
mod pmi;
mod signals;
mod stdio;
mod step;

use std::io;
use std::os::fd::{AsFd, BorrowedFd};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use purr_core::ids::JobId;
use purr_core::job::{Job, JobState};
use purr_core::msg::{JobSel, Peer, RunInfo};
use purr_core::step::{Extras, Knock, StepRequest, ToStep};
use purr_net::{Conn, Endpoint, paths};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;
use rustix::process::Signal;
use rustix::termios::Termios;

use super::bcast::Bcast;
use super::streams::{Feed, Output, Tally, stream};
use super::x11_forward::{X11ClientMux, X11ForwardSession};
use crate::ctl::{Controller, Target};
use crate::launch::{self, Cmd, Halt, Settings, Signals, in_foreground};
use crate::plain;

/// The signals `srun` handles. `SIGTSTP` is among them to be ignored.
#[rustfmt::skip]
pub(super) const SIGNALS: [Signal; 9] = [
    Signal::INT, Signal::QUIT, Signal::TERM, Signal::HUP, Signal::USR1, Signal::USR2,
    Signal::WINCH, Signal::CONT, Signal::TSTP,
];

/// How long a forced termination may take: Slurm waits `KillWait` and two more seconds.
const FORCE_WAIT: Duration = Duration::from_secs(32);
/// How long the nodes may say nothing, while they are listened to, once the job is over and
/// they have not said their last word.
const DRAIN_WAIT: Duration = Duration::from_secs(10);
/// The pause before looking for a lost controller again.
const RETRY: Duration = Duration::from_millis(500);
/// Fast initial pause before retrying an interactive attach while a node daemon restarts.
const REKNOCK_FAST: Duration = Duration::from_millis(50);
/// Maximum wall time spent retrying an initial interactive attach before failing unreachable.
const REKNOCK_GIVE_UP: Duration = Duration::from_secs(10);
/// Buffered output or input beyond which nothing more is read.
const FULL: usize = 1 << 20;
/// How long to wait for more tasks that fail in the same way before it is said which did: of
/// hundreds that fail together, a line for each would hide everything else.
const GATHER: Duration = Duration::from_millis(50);
/// How long a controller that was lost has to confirm what the nodes have said.
const CONFIRM_WAIT: Duration = Duration::from_secs(10);
/// How long a controller that was lost has to answer when it is back.
const ANSWER_WAIT: Duration = Duration::from_secs(5);

enum Mode {
    /// `srun` has a job of its own and hears about it from the controller.
    Job,
    /// A step of an allocation.
    Step {
        request: Box<StepRequest>,
        /// The controller has been asked where the job runs.
        located: bool,
        /// Why the daemon of this host turned the step down, if it did.
        refusal: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Timer {
    /// `--immediate=N` ran out.
    Immediate,
    /// `--wait=N` after the first task ended.
    FirstExit,
    /// Forced termination did not work yet: kill.
    Force,
    /// Not even that: give up.
    Kill,
    /// The job is over and a node has not said all it had to say.
    Drain,
    /// Look for the controller again.
    Reconnect,
    /// Attach again to nodes whose connection broke before their tasks started.
    Reknock,
    /// Stop waiting for what a controller that was lost still has to confirm.
    Unconfirmed,
    /// Say which tasks failed.
    Report,
}

/// The connection to one node.
// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal per-node link flags (fed, started, holder, told)
struct Link {
    /// Gone once the node said its last word.
    end: Option<Endpoint>,
    node: String,
    /// The node gets standard input in messages rather than as a descriptor.
    fed: bool,
    /// The node said that its tasks are running.
    started: bool,
    /// It only keeps a step that has no tasks on it, and says nothing about one.
    holder: bool,
    /// The node has said all it was going to say.
    told: bool,
    /// Bytes of standard input that went to it in messages, and how many of them its tasks
    /// have taken, which it tells for steps with PMI.
    sent: u64,
    taken: Option<u64>,
}

impl Link {
    pub(super) fn disconnected(node: &str) -> Self {
        Self {
            end: None,
            node: node.to_owned(),
            fed: false,
            started: false,
            holder: false,
            told: false,
            sent: 0,
            taken: None,
        }
    }
}

/// What goes with a job or a step beside what asks for it.
pub(super) struct Beside {
    pub(super) extras: Extras,
    pub(super) bcast: Option<Bcast>,
    pub(super) x11: Option<X11ForwardSession>,
}

// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal session flags (over, lost, running, waited, quiet_deaths, capture_failed)
pub(super) struct Session<'s> {
    cmd: Cmd,
    set: &'s Settings,
    job: JobId,
    /// The cluster of the job.
    home: Target,
    mode: Mode,
    signals: Signals,
    run_dir: PathBuf,
    ctl: Option<Controller>,
    /// Stands for the controller after it was upgraded beyond what this command speaks.
    holder: Option<Conn>,
    links: Vec<Link>,
    /// Nodes that are told to take their part only once the first says that it has started:
    /// it empties the files that they write to as well.
    held: Vec<(Peer, Knock)>,
    /// What the first node was told meanwhile, for the others to hear.
    said: Vec<ToStep>,
    /// Where the tasks of a job of our own run, once it has started.
    info: Option<Arc<RunInfo>>,
    /// The final record of a job of our own.
    record: Option<Box<Job>>,
    /// There is nothing more to hear about the job: its holder said that it is over, or it
    /// is not waited for any longer.
    over: bool,
    /// The connection to the controller broke at some time.
    lost: bool,
    /// The tasks were started, so signals go to them.
    running: bool,
    /// The job or the step is queued and `srun` said so.
    waited: bool,
    step: u32,
    tasks: u32,
    tally: Tally,
    out: Output,
    feed: Option<Feed>,
    /// Terminal modes to put back after `--pty`.
    terminal: Option<Termios>,
    interrupted: Option<Instant>,
    /// What a node said that had nothing left to start.
    too_late: Option<String>,
    /// What goes to the nodes beside the request.
    extras: Extras,
    /// The link to the first node of the step, which empties the files that several write to.
    lead: usize,
    /// What `--bcast` sends to the nodes before their tasks start.
    bcast: Option<Bcast>,
    /// `srun` ended the tasks itself; their deaths by signal are no news.
    quiet_deaths: bool,
    /// Deadline until which transient connection failures on initial job attach retry.
    reknock_until: Option<Instant>,
    timers: Vec<(Instant, Timer)>,
    /// What the nodes of an MPI step have to tell each other.
    pmi: pmi::Pmi,
    /// Only allocated when indexed logs were requested.
    capture: Option<Box<crate::indexed::Capture>>,
    capture_failed: bool,
    /// Client-side X11 tunnel multiplexer when `--x11` is active.
    x11: Option<Box<X11ClientMux>>,
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        self.restore_terminal();
    }
}

/// Which of the descriptors in the poll set is ready.
#[derive(Clone, Copy)]
enum Ready {
    Signals,
    Ctl,
    Holder,
    Node(usize),
    Input,
    Pipe,
    Output,
    X11(usize, u32),
}

fn unreachable(cmd: Cmd, node: &str) -> impl Fn(io::Error) -> Halt {
    move |e| cmd.fail(&format!("Unable to reach node {node}: {e}"))
}

fn unconfirmed(cmd: Cmd, job: JobId, why: &str) -> Halt {
    cmd.complain(&format!(
        "Unable to confirm allocation for job {job}: {why}"
    ));
    cmd.say(&format!(
        "Check SLURM_JOB_ID environment variable. Expired or invalid job {job}"
    ));
    Halt(launch::exit_error())
}

impl<'s> Session<'s> {
    fn new(
        cmd: Cmd,
        set: &'s Settings,
        job: JobId,
        home: Target,
        mode: Mode,
        signals: Signals,
    ) -> Self {
        Self {
            cmd,
            set,
            job,
            home,
            mode,
            signals,
            run_dir: paths::find_run_dir(),
            ctl: None,
            holder: None,
            links: Vec::new(),
            held: Vec::new(),
            said: Vec::new(),
            info: None,
            record: None,
            over: false,
            lost: false,
            running: false,
            waited: false,
            step: 0,
            tasks: 0,
            tally: Tally::default(),
            out: Output::default(),
            feed: None,
            terminal: None,
            interrupted: None,
            too_late: None,
            extras: Extras::default(),
            lead: 0,
            bcast: None,
            quiet_deaths: false,
            reknock_until: None,
            timers: Vec::new(),
            pmi: pmi::Pmi::new(set.mpi.unwrap_or_default()),
            capture: None,
            capture_failed: false,
            x11: None,
        }
    }

    /// Follows a job that was just submitted on `ctl`.
    pub(super) fn job(
        cmd: Cmd,
        set: &'s Settings,
        signals: Signals,
        home: Target,
        ctl: Controller,
        job: JobId,
        beside: Beside,
    ) -> Result<i32, Halt> {
        let mut session = Self::new(cmd, set, job, home, Mode::Job, signals);
        session.extras = beside.extras;
        if let Some(x11) = beside.x11 {
            session.extras.x11 = Some(x11.step_spec());
            session.x11 = Some(Box::new(X11ClientMux::from_env(x11)));
        }
        session.send_along(beside.bcast);
        session.adopt(ctl);
        // What came along with the answer to the submission.
        session.hear_ctl()?;
        session.run()
    }

    /// Runs a step of an existing job.
    pub(super) fn step(
        cmd: Cmd,
        set: &'s Settings,
        signals: Signals,
        home: Target,
        request: StepRequest,
        beside: Beside,
    ) -> Result<i32, Halt> {
        let job = request.job;
        let request = Box::new(request);
        let mode = Mode::Step {
            request,
            located: false,
            refusal: None,
        };
        let mut session = Self::new(cmd, set, job, home, mode, signals);
        session.extras = beside.extras;
        if let Some(x11) = beside.x11 {
            session.extras.x11 = Some(x11.step_spec());
            session.x11 = Some(Box::new(X11ClientMux::from_env(x11)));
        }
        // A step waits with its tasks until the program is there.
        session.extras.held = beside.bcast.is_some();
        session.send_along(beside.bcast);
        if !session.knock_here()? {
            session.locate(None)?;
        }
        session.run()
    }

    fn run(mut self) -> Result<i32, Halt> {
        loop {
            if let Some(code) = self.done() {
                if let Some(capture) = self.capture.take() {
                    if self.links.iter().any(|l| !l.holder && !l.told) {
                        self.cmd
                            .complain("indexed log incomplete after losing a node");
                        self.capture_failed = true;
                    } else if let Err(e) = capture.finish() {
                        self.cmd
                            .complain(&format!("cannot finish indexed log: {e}"));
                        self.capture_failed = true;
                    }
                }
                return match &self.too_late {
                    // No node says how a task ended: for this command none ever ran.
                    Some(why) if self.tally.exited.is_empty() => {
                        Err(self.cmd.fail(&format!("Application launch failed: {why}")))
                    }
                    _ => {
                        let status = self.explained(code);
                        if status == 0 && self.capture_failed {
                            Err(Halt(launch::exit_error()))
                        } else if !self.tally.exited.is_empty() {
                            Ok(crate::agent::structured::application_exit(status))
                        } else {
                            Ok(status)
                        }
                    }
                };
            }
            self.turn()?;
        }
    }

    /// The exit status to return. `purr run` says why a job was ended that did not end by
    /// itself, and what would help.
    fn explained(&self, code: i32) -> i32 {
        let Some(record) = self.record.as_deref().filter(|_| self.cmd == Cmd::Run) else {
            return code;
        };
        // What failed by itself has said so, and whoever ended it here knows.
        let by_itself = matches!(record.state, JobState::Completed | JobState::Failed);
        if by_itself || self.quiet_deaths {
            return code;
        }
        eprint!("{}", plain::said(&self.home, &JobSel::job(self.job)));
        plain::exit_status(record)
    }

    /// The exit status, once everything has been heard and written.
    fn done(&self) -> Option<i32> {
        if self.out.next().is_some() || !self.quiet_links() {
            return None;
        }
        let over = match self.mode {
            // The record says that accounting has the job's final state.
            Mode::Job => self.record.is_some() || self.over,
            Mode::Step { .. } => self.running,
        };
        over.then(|| self.status())
    }

    fn quiet_links(&self) -> bool {
        self.links.iter().all(|l| l.end.is_none() || l.holder)
    }

    fn status(&self) -> i32 {
        let code = self.pmi.status().unwrap_or_else(|| self.tally.status());
        match self.record.as_ref().map(|r| r.state) {
            Some(JobState::OutOfMemory) => 1,
            Some(JobState::Completed) | None => code,
            Some(state) if code == 0 => {
                let never_ran = self.tally.exited.is_empty();
                let node_lost = matches!(state, JobState::NodeFail | JobState::BootFail);
                i32::from(never_ran || node_lost)
            }
            Some(_) => code,
        }
    }

    fn send_along(&mut self, bcast: Option<Bcast>) {
        self.extras.program = bcast.as_ref().map(|b| b.program(self.job));
        self.bcast = bcast;
    }

    fn after(&mut self, timer: Timer, wait: Duration) {
        self.timers.retain(|t| t.1 != timer);
        self.timers.push((Instant::now() + wait, timer));
    }

    /// True if standard input should be read now. For a job of our own that is once the
    /// tasks run: what was read before could be lost with a knock that has to be repeated.
    fn wants_input(&self) -> bool {
        // No more goes to a node that says how much is taken than it has room for.
        let room = |l: &Link| {
            l.taken
                .is_none_or(|taken| l.sent.saturating_sub(taken) < FULL as u64)
        };
        let fed = |l: &Link| {
            l.end
                .as_ref()
                .is_none_or(|e| !l.fed || e.backlog() < FULL && room(l))
        };
        let ready = |l: &Link| l.started || l.end.is_none();
        let settled = matches!(self.mode, Mode::Step { .. })
            || self.links.iter().all(ready) && self.timers.iter().all(|t| t.1 != Timer::Reknock);
        self.feed
            .as_ref()
            .is_some_and(|f| !f.over && f.buffered.is_empty())
            && self.running
            && settled
            && self.held.is_empty()
            && !self.quiet_links()
            && self.links.iter().all(fed)
    }

    /// Waits for something to happen and deals with it.
    fn turn(&mut self) -> Result<(), Halt> {
        let stdin = rustix::stdio::stdin();
        let mut wanted: Vec<(BorrowedFd<'_>, PollFlags, Ready)> =
            vec![(self.signals.as_fd(), PollFlags::IN, Ready::Signals)];
        if let Some(ctl) = &self.ctl {
            wanted.push((ctl.conn().stream().as_fd(), PollFlags::IN, Ready::Ctl));
        }
        if let Some(holder) = &self.holder {
            wanted.push((holder.stream().as_fd(), PollFlags::IN, Ready::Holder));
        }
        for (i, link) in self.links.iter().enumerate() {
            let Some(end) = &link.end else {
                continue;
            };
            let mut flags = PollFlags::empty();
            flags.set(PollFlags::IN, self.out.bytes < FULL);
            flags.set(PollFlags::OUT, end.backlog() > 0);
            if !flags.is_empty() {
                wanted.push((end.as_fd(), flags, Ready::Node(i)));
            }
        }
        // A terminal is only read while `srun` is in the foreground.
        let mut look_again = false;
        if self.wants_input() {
            if self.feed.as_ref().is_some_and(|f| f.terminal) && !in_foreground(stdin) {
                look_again = true;
            } else {
                wanted.push((stdin, PollFlags::IN, Ready::Input));
            }
        }
        if let Some(Feed {
            pipe: Some(pipe),
            buffered,
            ..
        }) = &self.feed
            && !buffered.is_empty()
        {
            wanted.push((pipe.as_fd(), PollFlags::OUT, Ready::Pipe));
        }
        if let Some(err) = self.out.next() {
            wanted.push((stream(err), PollFlags::OUT, Ready::Output));
        }
        if let Some(x11) = &self.x11 {
            let backlog_of = |i: usize| {
                self.links
                    .get(i)
                    .and_then(|l| l.end.as_ref())
                    .map_or(usize::MAX, Endpoint::backlog)
            };
            for (link, channel, fd, want_read, want_write) in x11.poll_fds(backlog_of) {
                let mut flags = PollFlags::empty();
                flags.set(PollFlags::IN, want_read);
                flags.set(PollFlags::OUT, want_write);
                if !flags.is_empty() {
                    wanted.push((fd, flags, Ready::X11(link, channel)));
                }
            }
        }

        let now = Instant::now();
        let soon = look_again.then(|| now + Duration::from_secs(1));
        let wait = self.timers.iter().map(|t| t.0).chain(soon).min();
        let timeout = wait.and_then(|w| Timespec::try_from(w.saturating_duration_since(now)).ok());
        let mut fds: Vec<PollFd<'_>> = wanted
            .iter()
            .map(|(fd, flags, _)| PollFd::from_borrowed_fd(*fd, *flags))
            .collect();
        match poll(&mut fds, timeout.as_ref()) {
            Ok(_) | Err(Errno::INTR) => {}
            Err(e) => return Err(self.cmd.fail(&format!("poll: {e}"))),
        }
        let ready: Vec<(Ready, PollFlags)> = fds
            .iter()
            .zip(&wanted)
            .filter(|(fd, _)| !fd.revents().is_empty())
            .map(|(fd, w)| (w.2, fd.revents()))
            .collect();

        for (who, events) in ready {
            match who {
                Ready::Signals => self.hear_signals()?,
                Ready::Ctl => self.hear_ctl()?,
                Ready::Holder => self.hear_holder(),
                Ready::Node(i) => self.hear_node(i, events)?,
                Ready::Input => self.read_input(),
                Ready::Pipe => self.feed.iter_mut().for_each(Feed::write_pipe),
                Ready::Output => {
                    self.write_output();
                }
                Ready::X11(link, channel) => self.x11_ready(link, channel, events),
            }
        }
        self.pmi_send();
        self.bound_the_wait();
        self.fire()
    }

    /// Once every node has said how its tasks ended, a controller that was lost is not
    /// waited for long: all that is missing is its word that it knows.
    fn bound_the_wait(&mut self) {
        let told = !self.links.is_empty() && self.links.iter().all(|l| l.told || l.holder);
        if told && self.lost && self.timers.iter().all(|t| t.1 != Timer::Unconfirmed) {
            self.after(Timer::Unconfirmed, CONFIRM_WAIT);
        }
    }

    fn fire(&mut self) -> Result<(), Halt> {
        let now = Instant::now();
        let (due, later): (Vec<_>, Vec<_>) = self.timers.drain(..).partition(|t| t.0 <= now);
        self.timers = later;
        for (_, timer) in due {
            match timer {
                Timer::Immediate => return Err(self.not_at_once(false)),
                Timer::FirstExit => {
                    if self.tally.exited.len() < self.tasks as usize {
                        let wait = self.set.wait_time.unwrap_or_default();
                        self.cmd.say(&format!("First task exited {wait}s ago"));
                        self.terminate();
                    }
                }
                Timer::Force => {
                    self.forward(Signal::KILL);
                    self.after(Timer::Kill, Duration::from_secs(2));
                }
                Timer::Kill => return Err(self.abort()),
                // What waits for our own reader keeps us from listening to the nodes.
                Timer::Drain if self.out.next().is_some() => self.after(Timer::Drain, DRAIN_WAIT),
                Timer::Drain => self.give_up_on_nodes(),
                Timer::Reconnect => self.reconnect()?,
                Timer::Reknock => self.knock_again()?,
                Timer::Report => self.report(None),
                Timer::Unconfirmed => {
                    self.over = true;
                    self.ctl = None;
                    self.holder = None;
                    self.timers.retain(|t| t.1 != Timer::Reconnect);
                }
            }
        }
        Ok(())
    }

    /// A node that says something is waited for again, unless the controller has lost it: it
    /// may then go on running what it was told to end.
    fn heard_one(&mut self) {
        let lost = self
            .record
            .as_ref()
            .is_some_and(|r| r.state == JobState::NodeFail);
        if !lost && self.timers.iter().any(|t| t.1 == Timer::Drain) {
            self.after(Timer::Drain, DRAIN_WAIT);
        }
    }

    /// Stops waiting for the nodes that stayed silent. What one of them had still to say is
    /// missing, unless nothing had started there and the job did not go well anyway.
    fn give_up_on_nodes(&mut self) {
        let well = self
            .record
            .as_ref()
            .is_none_or(|r| r.state == JobState::Completed);
        for link in &mut self.links {
            if link.end.take().is_some() && (link.started || well) {
                self.cmd
                    .complain(&format!("Lost connection to node {}", link.node));
                self.tally.failed = true;
            }
        }
    }
}
