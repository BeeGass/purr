//! `salloc`: an allocation that lasts as long as a command on the submitting host.

use std::io::Write;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use purr_core::ids::JobId;
use purr_core::job::{Exit, Reason};
use purr_core::jobenv::job_env;
use purr_core::msg::{ErrorCode, JobEvent, JobSel, Reply, Request, RunInfo, SignalScope};
use purr_core::spec::JobKind;
use purr_net::{Conn, ServerMsg};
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

struct Allocation<'s> {
    set: &'s Settings,
    job: JobId,
    /// The cluster of the job.
    home: Target,
    signals: Signals,
    ctl: Option<Controller>,
    /// Stands for the controller after it was upgraded beyond what this command speaks.
    holder: Option<Conn>,
    /// The command is about to run or running, so a lost controller does not end the job.
    running: bool,
    /// The job is over although the command did not give it back.
    revoked: bool,
}

impl Allocation<'_> {
    fn adopt(&mut self, ctl: Controller) {
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort nonblocking setup on adopted controller socket
        let _ = ctl.conn().stream().set_nonblocking(true);
        self.ctl = Some(ctl);
    }

    /// Looks for the controller again.
    fn reconnect(&mut self, replies: &mut Vec<Reply>) -> Result<(), Halt> {
        let again = self.home.try_connect().and_then(|mut ctl| {
            ctl.conn().stream().set_read_timeout(Some(PATIENCE))?;
            let reply = ctl.request(Request::Reattach(self.job))?;
            Ok((ctl, reply))
        });
        match again {
            Ok((ctl, reply)) => {
                replies.push(reply);
                self.adopt(ctl);
            }
            Err(CtlError::Version(_)) if self.running => {
                let holder = self.home.hold(self.job).ok();
                self.holder = holder.filter(|h| h.stream().set_nonblocking(true).is_ok());
            }
            Err(e @ CtlError::Version(_)) => return Err(CMD.fail(&e.to_string())),
            Err(_) => {}
        }
        Ok(())
    }

    /// The events of the job that have arrived, and whether its holder says that it is over.
    fn news(&mut self) -> Result<(Vec<JobEvent>, bool), Halt> {
        let mut replies = Vec::new();
        let mut over = false;
        if self.ctl.is_none() && self.holder.is_none() {
            self.reconnect(&mut replies)?;
        }
        while let Some(holder) = &mut self.holder {
            match holder.recv::<bool>() {
                Ok(Some(true)) => {}
                Ok(Some(false)) => {
                    over = true;
                    self.holder = None;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                _ => self.holder = None, // exhaustive-ok: Result<Option<bool>, io::Error> handles EOF, closed, and non-WouldBlock errors
            }
        }
        while let Some(ctl) = &mut self.ctl {
            match ctl.receive() {
                Ok(ServerMsg::Reply(reply)) => replies.push(reply),
                Ok(_) => {}
                Err(CtlError::Unreachable(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    break;
                }
                Err(_) => self.ctl = None,
            }
        }
        let mut events = Vec::new();
        for reply in replies {
            match reply {
                Reply::Event(event) => events.push(event),
                Reply::Refused(e) => return Err(CMD.fail(e.code.text())),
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
        if !self.revoked {
            let ctl = self.ctl.as_ref().map(|c| c.conn().stream());
            let holder = self.holder.as_ref().map(Conn::stream);
            let streams = ctl.into_iter().chain(holder);
            fds.extend(streams.map(|s| PollFd::new(s, PollFlags::IN)));
        }
        let lost = !self.revoked && fds.len() == 1;
        let retry = lost.then(|| Instant::now() + RETRY);
        let until = until.into_iter().chain(retry).min();
        let left = until.map(|u| u.saturating_duration_since(Instant::now()));
        let timeout = left.and_then(|l| Timespec::try_from(l).ok());
        // An interrupted wait is as good as a finished one: the caller looks again.
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=interrupted poll wait retries on next loop iteration
        let _ = poll(&mut fds, timeout.as_ref());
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

    fn revoke(&mut self) -> Halt {
        self.revoked = true;
        self.say(&format!("Job allocation {} has been revoked.", self.job));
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
        CMD.complain(&format!("Job submit/allocate failed: {why}"));
        Halt(launch::exit_immediate())
    }

    fn say(&self, message: &str) {
        if !self.set.quiet {
            CMD.say(message);
        }
    }

    /// Waits until the job has its resources.
    fn wait(&mut self) -> Result<Arc<RunInfo>, Halt> {
        let asked = Instant::now();
        let mut waited = false;
        let mut deadline = None;
        loop {
            for event in self.news()?.0 {
                match event {
                    JobEvent::Waiting(why) if !waited => {
                        let away = why == Reason::ReqNodeNotAvail;
                        if let Some(secs) = self.set.immediate {
                            if secs <= 1 {
                                return Err(self.not_at_once(away));
                            }
                            deadline = Some(asked + Duration::from_secs(secs));
                        }
                        waited = true;
                        if away {
                            self.say(launch::NODES_AWAY);
                        }
                        self.say(&format!("Pending job allocation {}", self.job));
                        self.say(&format!(
                            "job {} queued and waiting for resources",
                            self.job
                        ));
                    }
                    JobEvent::Started(info) => {
                        if waited {
                            self.say(&format!("job {} has been allocated resources", self.job));
                        }
                        self.say(&format!("Granted job allocation {}", self.job));
                        let nodes: Vec<&str> = info.peers.iter().map(|p| p.name.as_str()).collect();
                        let nodes = text::node_list(&nodes);
                        self.say(&format!("Nodes {nodes} are ready for job"));
                        self.ring(asked.elapsed());
                        self.running = true;
                        return Ok(info);
                    }
                    JobEvent::Finished(_) => {
                        self.say("Job has been cancelled");
                        let halt = self.revoke();
                        CMD.complain(&format!(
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
                return Err(self.revoke());
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Err(self.not_at_once(false));
            }
            self.sleep(deadline);
        }
    }

    /// The bell, after a long wait or on `--bell`.
    fn ring(&self, waited: Duration) {
        let wanted = self.set.bell.unwrap_or(waited > Duration::from_secs(10));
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
                CMD.complain(&format!("Unable to exec command \"{program}\": {e}"));
                return Ok(Exit { code: 1, signal: 0 });
            }
        };
        let Some(pid) = Pid::from_raw(child.id() as i32) else {
            return Err(CMD.fail("Unable to follow the command"));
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
            if !self.revoked {
                let (events, over) = self.news()?;
                if over || events.iter().any(|e| matches!(e, JobEvent::Finished(_))) {
                    self.revoke();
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
        if let Some(signal) = self.set.kill_command {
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

    /// Gives the allocation back and waits until that is on record.
    fn relinquish(&mut self, exit: Exit) {
        if self.revoked {
            return;
        }
        self.say(&format!("Relinquishing job allocation {}", self.job));
        let until = Instant::now() + PATIENCE;
        let job = self.job;
        let mut open = self.ctl.take();
        let mut ctl = loop {
            let open = open.take().map_or_else(|| self.home.connect(), Ok);
            let given = open.and_then(|mut ctl| {
                ctl.conn().stream().set_nonblocking(false)?;
                ctl.conn().stream().set_read_timeout(Some(PATIENCE))?;
                ctl.request(Request::Relinquish { job, exit })?;
                Ok(ctl)
            });
            match given {
                Ok(ctl) => break ctl,
                // A controller that cannot hear it ends the job when this command is gone.
                Err(e) if matches!(e, CtlError::Version(_)) || Instant::now() > until => {
                    CMD.complain(&e.to_string());
                    return;
                }
                Err(_) => std::thread::sleep(RETRY),
            }
        };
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
    let mut allocation = Allocation {
        set: &set,
        job,
        home,
        signals,
        ctl: None,
        holder: None,
        running: false,
        revoked: false,
    };
    allocation.adopt(ctl);
    let info = allocation.wait()?;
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
