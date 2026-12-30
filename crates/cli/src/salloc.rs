//! `salloc`: an allocation that lasts as long as a command on the submitting host.

use std::io::Write;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use purr_core::hostlist;
use purr_core::ids::JobId;
use purr_core::job::{Exit, Reason};
use purr_core::jobenv::job_env;
use purr_core::msg::{ErrorCode, JobEvent, JobSel, Reply, Request, RunInfo, SignalScope};
use purr_core::spec::{Group, JobKind};
use purr_net::{ClientMsg, Component, Conn, ServerMsg};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::process::{Pid, Signal, WaitOptions, WaitStatus};
use rustix::termios::{self, OptionalActions};

use crate::ctl::{Controller, CtlError, Target};
use crate::launch::{
    self, Cmd, Environment, Halt, Settings, Signals, Source, plugins, read_args, read_env, sourced,
};
use crate::opts::Order;
use crate::text;

const CMD: Cmd = Cmd::Salloc;

#[rustfmt::skip]
const SIGNALS: [Signal; 5] = [
    Signal::INT, Signal::QUIT, Signal::TERM, Signal::HUP, Signal::CHILD,
];

/// How long the controller may take to answer, and to record that the allocation was given back.
const PATIENCE: Duration = Duration::from_secs(10);
/// The pause before looking for a lost controller again.
const RETRY: Duration = Duration::from_millis(500);

/// Runs the command and returns its exit status.
#[must_use]
pub fn run(args: Vec<String>) -> i32 {
    launch::status(allocate(&args))
}

/// The user's shell.
fn shell() -> String {
    let named = std::env::var("SHELL").ok().filter(|s| !s.is_empty());
    let known = || {
        let user = purr_sys::user::by_uid(rustix::process::getuid().as_raw())?;
        Some(user.shell).filter(|s| !s.is_empty())
    };
    named.or_else(known).unwrap_or_else(|| "/bin/sh".into())
}

/// The exit status of `salloc` when its command ended like this.
fn status(exit: Exit) -> i32 {
    match exit.signal {
        0 => exit.code.into(),
        // Hanging up, interrupting and killing the command are ways of being done.
        1 | 2 | 3 | 9 => 0,
        _ => 1,
    }
}

/// How the command ended, as the record of a job says it.
fn exit_of(status: WaitStatus) -> Option<Exit> {
    if let Some(code) = status.exit_status() {
        let code = code as u8;
        return Some(Exit { code, signal: 0 });
    }
    let signal = purr_sys::signal::to_linux(status.terminating_signal()?) as u8;
    Some(Exit { code: 0, signal })
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct AllocOpts {
    pub(crate) quiet: bool,
    pub(crate) immediate: Option<u64>,
    pub(crate) bell: Option<bool>,
    pub(crate) kill_command: Option<i32>,
}

impl AllocOpts {
    const fn from_settings(set: &Settings) -> Self {
        Self {
            quiet: set.quiet,
            immediate: set.immediate,
            bell: set.bell,
            kill_command: set.kill_command,
        }
    }
}

struct Member {
    job: JobId,
    ctl: Option<Controller>,
    /// Stands for the controller after it was upgraded beyond what this command speaks.
    holder: Option<Conn>,
    /// The job is over although the command did not give it back.
    revoked: bool,
}

impl Member {
    fn adopt(&mut self, ctl: Controller) {
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort nonblocking setup on adopted controller socket
        let _ = ctl.conn().stream().set_nonblocking(true);
        self.ctl = Some(ctl);
    }

    fn cancel(&mut self) {
        let Some(mut ctl) = self.ctl.take() else {
            return;
        };
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort blocking mode restore during cancel cleanup
        let _ = ctl.conn().stream().set_nonblocking(false);
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort read timeout setup during cancel cleanup
        let _ = ctl.conn().stream().set_read_timeout(Some(PATIENCE));
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort cancel request during abort or revoke teardown
        let _ = ctl.request(Request::Cancel {
            jobs: vec![JobSel::job(self.job)],
            signal: None,
            scope: SignalScope::Full,
        });
    }
}

struct Allocation {
    cmd: Cmd,
    opts: AllocOpts,
    /// The cluster of the job(s).
    home: Target,
    signals: Signals,
    members: Vec<Member>,
    /// The command is about to run or running, so a lost controller does not end the job.
    running: bool,
}

pub(crate) struct HetHandle {
    alloc: Allocation,
    first: JobId,
    infos: Vec<Arc<RunInfo>>,
}

impl HetHandle {
    pub(crate) const fn first(&self) -> JobId {
        self.first
    }

    pub(crate) fn infos(&self) -> &[Arc<RunInfo>] {
        &self.infos
    }

    pub(crate) fn relinquish(&mut self, exit: Exit) {
        self.alloc.relinquish(exit);
    }
}

/// Splits arguments on top-level standalone `:` separators before `--`.
pub(crate) fn split_components(args: &[String]) -> Vec<&[String]> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    for (idx, arg) in args.iter().enumerate() {
        if arg == "--" {
            break;
        }
        if arg == ":" {
            parts.push(&args[start..idx]);
            start = idx + 1;
        }
    }
    parts.push(&args[start..]);
    parts
}

/// Populates standard Slurm HetJob metadata variables for all components in `infos`.
pub(crate) fn put_het_env(env: &mut Environment, first: JobId, infos: &[Arc<RunInfo>]) {
    launch::put(env, "SLURM_HET_JOB_ID", first.to_string());
    launch::put(env, "SLURM_HET_SIZE", infos.len().to_string());
    for (idx, info) in infos.iter().enumerate() {
        let names: Vec<&str> = info.peers.iter().map(|p| p.name.as_str()).collect();
        let nodelist = hostlist::compress(&names);
        launch::put(
            env,
            format!("SLURM_JOB_ID_HET_GROUP_{idx}"),
            info.run.job.to_string(),
        );
        launch::put(
            env,
            format!("SLURM_JOB_NUM_NODES_HET_GROUP_{idx}"),
            info.alloc.nodes.len().to_string(),
        );
        launch::put(env, format!("SLURM_JOB_NODELIST_HET_GROUP_{idx}"), nodelist);
    }
}

/// Submits a heterogeneous `JobKind::Alloc` group atomically and waits until every component
/// enters `Running`.
pub(crate) fn acquire_group(
    cmd: Cmd,
    home: Target,
    mut components: Vec<Component>,
    opts: AllocOpts,
    signals: Signals,
    warn_set: &Settings,
) -> Result<HetHandle, Halt> {
    let count = components.len() as u32;
    let refused = |f| launch::refused(cmd, &f, false);
    let mut ctl = home.connect().map_err(|e| refused(e.into()))?;
    cmd.warn_qos(warn_set, &mut ctl);
    for component in &mut components {
        ctl.resolve_submission(&mut component.spec)
            .map_err(|e| refused(e.into()))?;
    }
    let reply = ctl
        .reply(&ClientMsg::Group(components))
        .map_err(|e| refused(e.into()))?;
    launch::pass_on(cmd, &mut ctl);
    let first = match reply {
        Reply::Submitted { job, .. } => job,
        Reply::Refused(e) => return Err(refused(CtlError::Refused(e).into())),
        Reply::Estimate { .. }
        | Reply::Reserved(_)
        | Reply::Failed(_)
        | Reply::Event(_)
        | Reply::Accounted(_)
        | Reply::Undone { .. }
        | Reply::Service(_)
        | Reply::Sweep(_)
        | Reply::Dispatch(_)
        | Reply::Federation(_)
        | Reply::Artifact(_, _)
        | Reply::TriggerSet(_) => return Err(cmd.fail("Unexpected message received")),
    };
    for id in (Group { first, count }).jobs() {
        plugins::submitted(cmd, id, None);
    }

    // GUARDRAIL-ALLOW(DA-RS-UNTRUSTED-PREALLOC): owner=ALLOC-AUDIT reason=count bounded by 2..=Group::MAX (32)
    let mut members = Vec::with_capacity(count as usize);
    // GUARDRAIL-ALLOW(DA-RS-UNTRUSTED-PREALLOC): owner=ALLOC-AUDIT reason=count bounded by 2..=Group::MAX (32)
    let mut initial = Vec::with_capacity(count as usize);
    let mut primary = Some(ctl);
    for (idx, id) in (Group { first, count }).jobs().enumerate() {
        let conn = match primary.take() {
            Some(existing) => Ok(existing),
            None => home.connect(),
        };
        let mut member_ctl = match conn {
            Ok(c) => c,
            Err(e) => {
                cancel_ids(&home, &mut members, first, count);
                return Err(refused(e.into()));
            }
        };
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort read timeout setup before Reattach
        let _ = member_ctl.conn().stream().set_read_timeout(Some(PATIENCE));
        let event = match member_ctl.request(Request::Reattach(id)) {
            Ok(Reply::Event(ev)) => ev,
            Ok(Reply::Refused(e)) => {
                cancel_ids(&home, &mut members, first, count);
                return Err(refused(CtlError::Refused(e).into()));
            }
            Ok(_) => {
                cancel_ids(&home, &mut members, first, count);
                return Err(cmd.fail("Unexpected message received"));
            }
            Err(e) => {
                cancel_ids(&home, &mut members, first, count);
                return Err(refused(e.into()));
            }
        };
        initial.push((idx, event));
        let mut member = Member {
            job: id,
            ctl: None,
            holder: None,
            revoked: false,
        };
        member.adopt(member_ctl);
        members.push(member);
    }

    let mut alloc = Allocation {
        cmd,
        opts,
        home,
        signals,
        members,
        running: false,
    };
    let infos = alloc.wait(initial)?;
    Ok(HetHandle {
        alloc,
        first,
        infos,
    })
}

fn cancel_ids(home: &Target, members: &mut [Member], first: JobId, count: u32) {
    for member in members.iter_mut() {
        member.cancel();
    }
    let remaining: Vec<JobSel> = (Group { first, count })
        .jobs()
        .skip(members.len())
        .map(JobSel::job)
        .collect();
    if !remaining.is_empty()
        && let Ok(mut ctl) = home.connect()
    {
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort cancel of unattached components during abort cleanup
        let _ = ctl.request(Request::Cancel {
            jobs: remaining,
            signal: None,
            scope: SignalScope::Full,
        });
    }
}

impl Allocation {
    fn first_job(&self) -> JobId {
        self.members.first().map_or(JobId(0), |m| m.job)
    }

    /// Looks for the controller again for any disconnected member.
    fn reconnect(&mut self, replies: &mut Vec<(usize, Reply)>) -> Result<(), Halt> {
        for (idx, member) in self.members.iter_mut().enumerate() {
            if member.revoked || member.ctl.is_some() || member.holder.is_some() {
                continue;
            }
            let again = self.home.try_connect().and_then(|mut ctl| {
                ctl.conn().stream().set_read_timeout(Some(PATIENCE))?;
                let reply = ctl.request(Request::Reattach(member.job))?;
                Ok((ctl, reply))
            });
            match again {
                Ok((ctl, reply)) => {
                    replies.push((idx, reply));
                    member.adopt(ctl);
                }
                Err(CtlError::Version(_)) if self.running => {
                    let holder = self.home.hold(member.job).ok();
                    member.holder = holder.filter(|h| h.stream().set_nonblocking(true).is_ok());
                }
                Err(e @ CtlError::Version(_)) => return Err(self.cmd.fail(&e.to_string())),
                Err(_) => {}
            }
        }
        Ok(())
    }

    /// The events of the job(s) that have arrived, and whether any holder says it is over.
    fn news(&mut self) -> Result<(Vec<(usize, JobEvent)>, bool), Halt> {
        let mut replies = Vec::new();
        let mut over = false;
        if self
            .members
            .iter()
            .any(|m| !m.revoked && m.ctl.is_none() && m.holder.is_none())
        {
            self.reconnect(&mut replies)?;
        }
        for member in &mut self.members {
            if member.revoked {
                continue;
            }
            while let Some(holder) = &mut member.holder {
                match holder.recv::<bool>() {
                    Ok(Some(true)) => {}
                    Ok(Some(false)) => {
                        over = true;
                        member.holder = None;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    _ => member.holder = None, // exhaustive-ok: Result<Option<bool>, io::Error> handles EOF, closed, and non-WouldBlock errors
                }
            }
        }
        for (idx, member) in self.members.iter_mut().enumerate() {
            if member.revoked {
                continue;
            }
            while let Some(ctl) = &mut member.ctl {
                match ctl.receive() {
                    Ok(ServerMsg::Reply(reply)) => replies.push((idx, reply)),
                    Ok(_) => {}
                    Err(CtlError::Unreachable(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        break;
                    }
                    Err(_) => member.ctl = None,
                }
            }
        }
        let mut events = Vec::new();
        for (idx, reply) in replies {
            match reply {
                Reply::Event(event) => events.push((idx, event)),
                Reply::Refused(e) => return Err(self.cmd.fail(e.code.text())),
                Reply::Submitted { .. }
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
        }
        Ok((events, over))
    }

    /// Waits for the controller or a signal.
    fn sleep(&self, until: Option<Instant>) {
        let mut fds = vec![PollFd::new(&self.signals, PollFlags::IN)];
        for member in &self.members {
            if !member.revoked {
                let ctl = member.ctl.as_ref().map(|c| c.conn().stream());
                let holder = member.holder.as_ref().map(Conn::stream);
                let streams = ctl.into_iter().chain(holder);
                fds.extend(streams.map(|s| PollFd::new(s, PollFlags::IN)));
            }
        }
        let lost = self
            .members
            .iter()
            .any(|m| !m.revoked && m.ctl.is_none() && m.holder.is_none());
        let retry = lost.then(|| Instant::now() + RETRY);
        let until = until.into_iter().chain(retry).min();
        let left = until.map(|u| u.saturating_duration_since(Instant::now()));
        let timeout = left.and_then(|l| Timespec::try_from(l).ok());
        // An interrupted wait is as good as a finished one: the caller looks again.
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=interrupted poll wait retries on next loop iteration
        let _ = poll(&mut fds, timeout.as_ref());
    }

    fn cancel(&mut self) {
        for member in &mut self.members {
            if !member.revoked {
                member.cancel();
            }
        }
    }

    fn revoke(&mut self, idx: usize) -> Halt {
        let job = self.members.get(idx).map_or(JobId(0), |m| m.job);
        if let Some(member) = self.members.get_mut(idx) {
            member.revoked = true;
        }
        self.say(&format!("Job allocation {job} has been revoked."));
        Halt(launch::exit_error())
    }

    fn revoke_all(&mut self) -> Halt {
        for member in &mut self.members {
            if !member.revoked {
                member.revoked = true;
                let job = member.job;
                if !self.opts.quiet {
                    self.cmd
                        .say(&format!("Job allocation {job} has been revoked."));
                }
            }
        }
        Halt(launch::exit_error())
    }

    /// `--immediate` cannot be met.
    fn not_at_once(&mut self, away: bool) -> Halt {
        self.cancel();
        let why = if away {
            launch::NODES_AWAY
        } else {
            "Requested nodes are busy"
        };
        self.cmd
            .complain(&format!("Job submit/allocate failed: {why}"));
        Halt(launch::exit_immediate())
    }

    fn say(&self, message: &str) {
        if !self.opts.quiet {
            self.cmd.say(message);
        }
    }

    /// Waits until every component job has its resources.
    fn wait(&mut self, mut pending: Vec<(usize, JobEvent)>) -> Result<Vec<Arc<RunInfo>>, Halt> {
        let asked = Instant::now();
        let mut waited = false;
        let mut deadline = None;
        let first = self.first_job();
        let mut infos: Vec<Option<Arc<RunInfo>>> = vec![None; self.members.len()];
        loop {
            let events = if pending.is_empty() {
                self.news()?.0
            } else {
                std::mem::take(&mut pending)
            };
            for (idx, event) in events {
                let job = self.members.get(idx).map_or(first, |m| m.job);
                match event {
                    JobEvent::Waiting(why) if !waited => {
                        let away = why == Reason::ReqNodeNotAvail;
                        if let Some(secs) = self.opts.immediate {
                            if secs <= 1 {
                                return Err(self.not_at_once(away));
                            }
                            deadline = Some(asked + Duration::from_secs(secs));
                        }
                        waited = true;
                        if away {
                            self.say(launch::NODES_AWAY);
                        }
                        self.say(&format!("Pending job allocation {first}"));
                        self.say(&format!("job {job} queued and waiting for resources"));
                    }
                    JobEvent::Started(info) => {
                        if let Some(slot) = infos.get_mut(idx) {
                            *slot = Some(info);
                        }
                        if infos.iter().all(Option::is_some) {
                            let resolved: Vec<Arc<RunInfo>> = infos
                                .into_iter()
                                .collect::<Option<Vec<_>>>()
                                .ok_or_else(|| {
                                    self.cmd.fail("Missing component allocation info")
                                })?;
                            if waited {
                                self.say(&format!("job {first} has been allocated resources"));
                            }
                            self.say(&format!("Granted job allocation {first}"));
                            let nodes: Vec<&str> = resolved
                                .iter()
                                .flat_map(|r| r.peers.iter().map(|p| p.name.as_str()))
                                .collect();
                            let nodes = text::node_list(&nodes);
                            self.say(&format!("Nodes {nodes} are ready for job"));
                            self.ring(asked.elapsed());
                            self.running = true;
                            return Ok(resolved);
                        }
                    }
                    JobEvent::Finished(_) => {
                        self.say("Job has been cancelled");
                        let halt = self.revoke(idx);
                        self.cancel();
                        self.cmd.complain(&format!(
                            "Job submit/allocate failed: {}",
                            ErrorCode::AlreadyDone.text()
                        ));
                        return Err(halt);
                    }
                    _ => {}
                }
            }
            let got = self.signals.take();
            if [Signal::INT, Signal::QUIT, Signal::TERM, Signal::HUP]
                .into_iter()
                .any(got)
            {
                self.cancel();
                self.say("Job aborted due to signal");
                return Err(self.revoke_all());
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Err(self.not_at_once(false));
            }
            self.sleep(deadline);
        }
    }

    /// The bell, after a long wait or on `--bell`.
    fn ring(&self, waited: Duration) {
        let wanted = self.opts.bell.unwrap_or(waited > Duration::from_secs(10));
        let mut out = std::io::stdout();
        if wanted && termios::isatty(rustix::stdio::stdout()) {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort terminal bell notification
            let _ = out.write_all(b"\x07").and_then(|()| out.flush());
        }
    }

    /// Runs the command and returns how it ended.
    fn execute(&mut self, command: &[String], env: Environment, dir: &str) -> Result<Exit, Halt> {
        let stdin = rustix::stdio::stdin();
        // As a shell does: the command gets the terminal, so that Ctrl-C reaches it.
        let job_control = termios::isatty(stdin) && launch::in_foreground(stdin);
        let saved = job_control
            .then(|| termios::tcgetattr(stdin).ok())
            .flatten();
        let mut child = Command::new(&command[0]);
        child
            .args(&command[1..])
            .env_clear()
            .envs(env)
            .current_dir(dir);
        if job_control {
            purr_sys::terminal::in_foreground(&mut child);
        }
        let child = match child.spawn() {
            Ok(child) => child,
            Err(e) => {
                let program = &command[0];
                self.cmd
                    .complain(&format!("Unable to exec command \"{program}\": {e}"));
                return Ok(Exit { code: 1, signal: 0 });
            }
        };
        let Some(pid) = Pid::from_raw(child.id() as i32) else {
            return Err(self.cmd.fail("Unable to follow the command"));
        };
        let exit = self.follow(pid, job_control);
        if job_control {
            let own = rustix::process::getpgrp().as_raw_nonzero().get();
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort terminal foreground restore after child exits
            let _ = purr_sys::terminal::give(stdin, own);
            if let Some(saved) = saved {
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort termios restore after child exits
                let _ = termios::tcsetattr(stdin, OptionalActions::Drain, &saved);
            }
        }
        exit
    }

    /// Looks after the command until it ends.
    fn follow(&mut self, pid: Pid, job_control: bool) -> Result<Exit, Halt> {
        loop {
            // Taken before the child is looked at: the `SIGCHLD` of one that ends after the
            // look must still wake the sleep below.
            let got = self.signals.take();
            let options = WaitOptions::NOHANG | WaitOptions::UNTRACED;
            match rustix::process::waitpid(Some(pid), options) {
                Ok(Some((_, state))) if state.stopped() && job_control => suspend(pid),
                Ok(Some((_, state))) => {
                    if let Some(exit) = exit_of(state) {
                        return Ok(exit);
                    }
                }
                Ok(None) => {}
                Err(_) => return Ok(Exit { code: 1, signal: 0 }),
            }
            if self.members.iter().any(|m| !m.revoked) {
                let (events, over) = self.news()?;
                let finished_idx = events
                    .iter()
                    .find_map(|(idx, e)| matches!(e, JobEvent::Finished(_)).then_some(*idx));
                if over || finished_idx.is_some() {
                    if let Some(idx) = finished_idx {
                        self.revoke(idx);
                    } else {
                        self.revoke_all();
                    }
                    self.signal_revocation(pid, job_control);
                }
            }
            if got(Signal::HUP) {
                // The terminal is gone: give the allocation back without waiting.
                return Ok(Exit { code: 0, signal: 1 });
            }
            if got(Signal::TERM) {
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort SIGTERM forward; child may have already exited
                let _ = rustix::process::kill_process(pid, Signal::TERM);
            }
            self.sleep(None);
        }
    }

    /// `--kill-command`: the command is told that its allocation is gone.
    fn signal_revocation(&self, command: Pid, interactive: bool) {
        if let Some(signal) = self.opts.kill_command {
            let default = if interactive {
                Signal::HUP
            } else {
                Signal::TERM
            };
            // The option is read as a number of Linux, and the command is here.
            let signal = purr_sys::signal::from_linux(signal).and_then(Signal::from_named_raw);
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort revocation signal; command may have already exited
            let _ = rustix::process::kill_process(command, signal.unwrap_or(default));
        }
    }

    /// Gives every non-revoked allocation back and waits until that is on record.
    fn relinquish(&mut self, exit: Exit) {
        if self.members.iter().all(|m| m.revoked) {
            return;
        }
        let first = self.first_job();
        self.say(&format!("Relinquishing job allocation {first}"));
        let until = Instant::now() + PATIENCE;
        let mut waiting = Vec::new();
        for member in &mut self.members {
            if member.revoked {
                continue;
            }
            let job = member.job;
            let mut open = member.ctl.take();
            let ctl = loop {
                let open = open.take().map_or_else(|| self.home.connect(), Ok);
                let given = open.and_then(|mut ctl| {
                    ctl.conn().stream().set_nonblocking(false)?;
                    ctl.conn().stream().set_read_timeout(Some(PATIENCE))?;
                    ctl.request(Request::Relinquish { job, exit })?;
                    Ok(ctl)
                });
                match given {
                    Ok(ctl) => break Some(ctl),
                    // A controller that cannot hear it ends the job when this command is gone.
                    Err(e) if matches!(e, CtlError::Version(_)) || Instant::now() > until => {
                        self.cmd.complain(&e.to_string());
                        break None;
                    }
                    Err(_) => std::thread::sleep(RETRY),
                }
            };
            if let Some(ctl) = ctl {
                waiting.push(ctl);
            }
        }
        for mut ctl in waiting {
            while let Ok(message) = ctl.receive() {
                if matches!(
                    message,
                    ServerMsg::Reply(Reply::Event(JobEvent::Finished(_)))
                ) {
                    break;
                }
            }
        }
    }
}

/// The command was stopped: stop as well, so that the shell above takes over, and continue
/// both when it brings us back.
fn suspend(child: Pid) {
    let stdin = rustix::stdio::stdin();
    let own = rustix::process::getpgrp();
    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort terminal handover on child suspend
    let _ = purr_sys::terminal::give(stdin, own.as_raw_nonzero().get());
    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort self-stop so parent shell regains control
    let _ = rustix::process::kill_process_group(own, Signal::STOP);
    if launch::in_foreground(stdin) {
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort terminal return to resumed child
        let _ = purr_sys::terminal::give(stdin, child.as_raw_nonzero().get());
    }
    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort SIGCONT resume to child process group
    let _ = rustix::process::kill_process_group(child, Signal::CONT);
}

fn allocate(args: &[String]) -> Result<i32, Halt> {
    plugins::load(CMD);
    let members = split_components(args);
    if members.len() > 1 {
        return allocate_group(&members, args);
    }
    let (typed, mut command) = read_args(CMD, Order::OptionsFirst, args.iter().cloned())?;
    let var = |name: &str| std::env::var(name).ok();
    let options = sourced(Source::Env, read_env(CMD, var))
        .chain(sourced(Source::Cli, typed))
        .collect();
    let mut set = launch::add_up(CMD, options, &command)?;
    set.gpu_counts(CMD)?;
    set.place();
    launch::check_values(CMD, &set)?;
    CMD.warn_ignored(&set);
    if command.is_empty() {
        if set.oci(CMD)?.is_some() {
            return Err(CMD.usage("interactive OCI shells require an interactive step, use salloc --container=PATH srun COMMAND"));
        }
        command.push(shell());
    }
    let (_, dir) = set.directories(CMD)?;
    launch::find_locally(&mut command, &dir);

    let mut caller: Environment = std::env::vars_os().collect();
    launch::drop_cluster_vars(&mut caller);
    // The command is read like a job script: it sees what Slurm prints.
    launch::drop_agent(&mut caller);
    launch::put_scope(&mut caller, set.scope.as_deref());
    if launch::lookup(&caller, "SLURM_JOB_ID").is_some() {
        launch::drop_outer_job(&mut caller);
    }
    let mut env = caller.clone();
    set.describe(CMD, &mut env)?;
    let env = launch::blob(&env);
    let name = set.name.clone().unwrap_or_else(|| "interactive".into());
    let spec = set.job_spec(CMD, JobKind::Alloc, name, command.clone(), args)?;
    // Without its directory the command cannot start, and what is said then names the command.
    let program = command
        .first()
        .filter(|_| set.preflight)
        .map(String::as_str);
    launch::foresee(CMD, &set, &dir, None, program)?;
    let signals = Signals::watch(&SIGNALS)
        .map_err(|e| CMD.fail(&format!("Unable to watch for signals: {e}")))?;
    let refused = |f| launch::refused(CMD, &f, false);
    let choose = |list| {
        launch::choose_cluster(CMD, list, |ctl| {
            launch::checked_submit(CMD, ctl, &spec, None, &env, (true, set.preflight))
        })
    };
    let home = set.clusters.as_deref().map(choose).transpose()?;
    let home = home.unwrap_or_else(Target::own);
    let mut ctl = home.connect().map_err(|e| refused(e.into()))?;
    CMD.warn_qos(&set, &mut ctl);
    let reply = launch::checked_submit(CMD, &mut ctl, &spec, None, &env, (false, set.preflight))
        .map_err(refused)?;
    launch::pass_on(CMD, &mut ctl);
    let Reply::Submitted { job, .. } = reply else {
        return Err(CMD.fail("Unexpected message received"));
    };
    plugins::submitted(CMD, job, None);
    let mut member = Member {
        job,
        ctl: None,
        holder: None,
        revoked: false,
    };
    member.adopt(ctl);
    let mut allocation = Allocation {
        cmd: CMD,
        opts: AllocOpts::from_settings(&set),
        home,
        signals,
        members: vec![member],
        running: false,
    };
    let mut infos = allocation.wait(Vec::new())?;
    let info = infos
        .pop()
        .ok_or_else(|| CMD.fail("Missing allocation info"))?;
    // The command sees the job as it was granted, with the request described on top.
    for (name, value) in job_env(&info, None) {
        launch::put(&mut caller, name, value);
    }
    if let Some(bundle) = &info.spec.oci {
        caller.retain(|(name, _)| name != "SRUN_CONTAINER_ID");
        launch::put(&mut caller, "SRUN_CONTAINER", bundle.path.clone());
        if let Some(id) = &bundle.id {
            launch::put(&mut caller, "SRUN_CONTAINER_ID", id.clone());
        }
    }
    set.describe(CMD, &mut caller)?;
    // A job elsewhere: the commands typed here are to mean that cluster.
    if !allocation.home.is_own() {
        launch::put(&mut caller, "SLURM_CLUSTERS", allocation.home.name.clone());
    }
    let exit = allocation.execute(&command, caller, &dir)?;
    allocation.relinquish(exit);
    Ok(status(exit))
}

fn allocate_group(members: &[&[String]], args: &[String]) -> Result<i32, Halt> {
    if members.len() > Group::MAX {
        return Err(CMD.fail("Heterogeneous job cannot have more than 32 components"));
    }
    if members.iter().any(|m| m.is_empty()) {
        return Err(CMD.fail("Empty heterogeneous job component specification"));
    }
    let var = |name: &str| std::env::var(name).ok();
    let count = members.len();
    // GUARDRAIL-ALLOW(DA-RS-UNTRUSTED-PREALLOC): owner=ALLOC-AUDIT reason=checked bound 2..=Group::MAX (32)
    let mut parsed = Vec::with_capacity(count);
    for (idx, slice) in members.iter().enumerate() {
        let (typed, operands) = read_args(CMD, Order::OptionsFirst, slice.iter().cloned())?;
        if idx + 1 < count && !operands.is_empty() {
            return Err(CMD.fail("Only the last salloc hetjob component may specify a command"));
        }
        parsed.push((typed, operands));
    }
    let mut command = parsed
        .last_mut()
        .map(|(_, operands)| std::mem::take(operands))
        .unwrap_or_default();

    // GUARDRAIL-ALLOW(DA-RS-UNTRUSTED-PREALLOC): owner=ALLOC-AUDIT reason=count bounded by 2..=Group::MAX (32)
    let mut sets = Vec::with_capacity(count);
    for (idx, (typed, _)) in parsed.into_iter().enumerate() {
        let options = sourced(Source::Env, read_env(CMD, var))
            .chain(sourced(Source::Cli, typed))
            .collect();
        let operands = if idx + 1 == count { &command[..] } else { &[] };
        let mut set = launch::add_up(CMD, options, operands)?;
        set.gpu_counts(CMD)?;
        set.place();
        launch::check_values(CMD, &set)?;
        CMD.warn_ignored(&set);
        sets.push(set);
    }
    if command.is_empty() {
        if sets[0].oci(CMD)?.is_some() {
            return Err(CMD.usage("interactive OCI shells require an interactive step, use salloc --container=PATH srun COMMAND"));
        }
        command.push(shell());
    }
    let first_set = &sets[0];
    let requested_cluster = first_set.clusters.clone();
    for set in &sets {
        if set.clusters != requested_cluster {
            return Err(CMD.fail("heterogeneous group components must target the same cluster"));
        }
        if set.race_group.is_some() {
            return Err(CMD.fail("heterogeneous group components cannot use --race-group"));
        }
    }
    let (_, dir) = first_set.directories(CMD)?;
    launch::find_locally(&mut command, &dir);

    let mut caller: Environment = std::env::vars_os().collect();
    launch::drop_cluster_vars(&mut caller);
    launch::drop_agent(&mut caller);
    launch::put_scope(&mut caller, first_set.scope.as_deref());
    if launch::lookup(&caller, "SLURM_JOB_ID").is_some() {
        launch::drop_outer_job(&mut caller);
    }

    // GUARDRAIL-ALLOW(DA-RS-UNTRUSTED-PREALLOC): owner=ALLOC-AUDIT reason=count bounded by 2..=Group::MAX (32)
    let mut components = Vec::with_capacity(count);
    for (idx, set) in sets.iter().enumerate() {
        let mut env = caller.clone();
        set.describe(CMD, &mut env)?;
        launch::put(&mut env, "SLURM_HET_SIZE", count.to_string());
        launch::put(&mut env, "SLURM_HET_GROUP", idx.to_string());
        let env = launch::blob(&env);
        let name = set.name.clone().unwrap_or_else(|| "interactive".into());
        let spec = set.job_spec(CMD, JobKind::Alloc, name, command.clone(), args)?;
        components.push(Component {
            spec: Box::new(spec),
            script: Vec::new(),
            env,
        });
    }

    let program = command
        .first()
        .filter(|_| first_set.preflight)
        .map(String::as_str);
    launch::foresee(CMD, first_set, &dir, None, program)?;
    let signals = Signals::watch(&SIGNALS)
        .map_err(|e| CMD.fail(&format!("Unable to watch for signals: {e}")))?;
    let home = requested_cluster
        .as_deref()
        .map(|list| crate::multi::single(CMD.name(), Some(list)).map_err(Halt))
        .transpose()?
        .unwrap_or_else(Target::own);

    let mut handle = acquire_group(
        CMD,
        home,
        components,
        AllocOpts::from_settings(first_set),
        signals,
        first_set,
    )?;
    for (name, value) in job_env(&handle.infos[0], None) {
        launch::put(&mut caller, name, value);
    }
    launch::put(&mut caller, "SLURM_JOB_ID", handle.first.to_string());
    launch::put(&mut caller, "SLURM_JOBID", handle.first.to_string());
    put_het_env(&mut caller, handle.first, &handle.infos);
    if let Some(bundle) = &handle.infos[0].spec.oci {
        caller.retain(|(name, _)| name != "SRUN_CONTAINER_ID");
        launch::put(&mut caller, "SRUN_CONTAINER", bundle.path.clone());
        if let Some(id) = &bundle.id {
            launch::put(&mut caller, "SRUN_CONTAINER_ID", id.clone());
        }
    }
    first_set.describe(CMD, &mut caller)?;
    if !handle.alloc.home.is_own() {
        launch::put(
            &mut caller,
            "SLURM_CLUSTERS",
            handle.alloc.home.name.clone(),
        );
    }
    let exit = handle.alloc.execute(&command, caller, &dir)?;
    handle.relinquish(exit);
    Ok(status(exit))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vecs(words: &[&str]) -> Vec<String> {
        words.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn split_components_stops_at_double_dash() {
        let args = vecs(&[
            "-N1",
            "-c1",
            ":",
            "-N1",
            "-c2",
            "--",
            "sh",
            "-c",
            "echo a : b",
        ]);
        let parts = split_components(&args);
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0], ["-N1", "-c1"]);
        assert_eq!(parts[1], ["-N1", "-c2", "--", "sh", "-c", "echo a : b"]);

        let single = vecs(&["-N1", "--", "echo", "a", ":", "b"]);
        let parts = split_components(&single);
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0], single.as_slice());
    }
}
