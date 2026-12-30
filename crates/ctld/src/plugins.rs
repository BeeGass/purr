//! The plugins of the controller, which are asked about submissions and about changes of jobs;
//! see `docs/design/plugins.md`. Each is a program that the controller starts and keeps. One
//! question is open at a time, what arrives meanwhile waits, and the controller waits for none
//! of them: everything is read and written as it comes.

pub(crate) mod job;
mod process;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::os::fd::OwnedFd;
use std::process::Child;
use std::time::{Duration, Instant};

use purr_core::ids::JobId;
use purr_core::machine::Caller;
use purr_core::msg::{JobChange, JobSel};
use purr_core::plugin::{Hook, Plugin, queue_fits};
use purr_net::poll::{Poller, Ready};
use purr_plugin::answer::Answer;
use purr_plugin::policy::{self, Packet};
use purr_plugin::run::Failure;
use purr_plugin::trust;

use self::process::{Pipe, Process};

pub(crate) use job::Submission;

/// Tokens of plugins in the poller start here, below those of hooks.
pub(crate) const TOKENS: u64 = 1 << 61;

/// The longest that a plugin which keeps failing is left alone.
const PAUSE: Duration = Duration::from_secs(30);

/// What the plugins are asked about.
#[derive(Clone, Debug)]
pub(crate) enum Subject {
    /// A job that is submitted, or only checked.
    Submit {
        job: Submission,
        test: bool,
        strict: bool,
    },
    /// `scontrol update` of the jobs of `jobs`, of which the plugins are shown `job`.
    Modify {
        jobs: JobSel,
        changes: Vec<JobChange>,
        job: JobId,
    },
    /// A projection only. No client or job data waits for the sink.
    Account(Box<Packet>),
}

/// A submission policy must approve each component before admission.
#[derive(Debug)]
pub(crate) struct Components {
    pub(crate) pending: VecDeque<(Submission, usize)>,
    pub(crate) checked: Vec<Submission>,
    /// Includes both already checked and still pending components.
    pub(crate) sibling_bytes: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Pass {
    All,
    BeforeSizing,
    AfterSizing,
}

/// A request that waits for the plugins to have their say.
#[derive(Debug)]
pub(crate) struct Waiting {
    pub(crate) conn: u64,
    pub(crate) caller: Caller,
    pub(crate) subject: Subject,
    pub(crate) group: Option<Box<Components>>,
    /// The plugins still to be asked, in order.
    todo: VecDeque<String>,
    /// What it keeps in memory.
    pub(crate) bytes: usize,
    pub(crate) pass: Pass,
    /// It was asked once of a program that ended without answering.
    retried: bool,
    /// The exact projection all of this request's policy decisions cover.
    pub(crate) checked: Option<Box<Packet>>,
    /// Time in the isolated policy's queue counts against its deadline.
    due: Option<Instant>,
}

impl Waiting {
    pub(crate) fn new(conn: u64, caller: Caller, subject: Subject, bytes: usize) -> Self {
        let pass = match &subject {
            Subject::Submit { job, .. }
                if job
                    .spec
                    .labels
                    .iter()
                    .any(|l| l.0 == purr_core::sizing::REQUEST) =>
            {
                Pass::BeforeSizing
            }
            _ => Pass::All,
        };
        Self {
            conn,
            caller,
            subject,
            group: None,
            todo: VecDeque::new(),
            bytes,
            pass,
            retried: false,
            checked: None,
            due: None,
        }
    }

    /// A plugin may change the current component. Account for the whole
    /// request until the last component has cleared its last policy.
    pub(crate) fn resized(&mut self, bytes: usize) {
        self.bytes = bytes + self.group.as_ref().map_or(0, |g| g.sibling_bytes);
    }
}

/// What became of a request that was handed on to the plugins.
#[derive(Debug)]
pub(crate) enum Handed {
    /// It waits for one of them.
    Queued,
    /// There is none left to ask.
    Through(Waiting),
    /// Too many wait already.
    Full(Waiting),
}

/// A plugin's answer to what was asked about `waiting`, or why there is none.
#[derive(Debug)]
pub(crate) struct Answered {
    pub(crate) plugin: String,
    pub(crate) allow_failure: bool,
    pub(crate) waiting: Waiting,
    pub(crate) result: Result<Answer, Failure>,
}

/// Delivery counters for an independent accounting observer plugin.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct AccountingStats {
    pub(crate) delivered: u64,
    pub(crate) retried: u64,
    pub(crate) failed: u64,
    pub(crate) dropped: u64,
}

/// One plugin and what waits for it.
struct Resident {
    plugin: Plugin,
    process: Option<Process>,
    queue: VecDeque<Waiting>,
    queued: usize,
    /// The question that is open, and until when it may be.
    asked: Option<(Waiting, Instant)>,
    /// Failures in a row.
    failures: u32,
    /// Not before then is it started again.
    not_before: Instant,
    accounting: AccountingStats,
}

impl Subject {
    const fn hook(&self) -> Hook {
        match self {
            Self::Submit { .. } => Hook::Submit,
            Self::Modify { .. } => Hook::Modify,
            Self::Account(_) => Hook::Account,
        }
    }
}

/// Where the programs run and as whom.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Surroundings {
    /// Their whole environment.
    pub(crate) env: Vec<(OsString, OsString)>,
    /// Whom a root controller runs them as.
    pub(crate) user: Option<(u32, u32)>,
    /// Who besides root may write what is run, and in which groups.
    pub(crate) owners: Vec<u32>,
    pub(crate) groups: Vec<u32>,
}

/// All plugins of the controller.
#[derive(Default)]
pub(crate) struct Plugins {
    residents: Vec<Resident>,
    surroundings: Surroundings,
    /// Killed, and still to be collected.
    dying: Vec<(u64, Child, OwnedFd)>,
    next: u64,
    answered: Vec<Answered>,
    /// What the controller's log should say.
    pub(crate) complaints: Vec<String>,
}

impl Plugins {
    /// Takes in the plugins of a configuration: those that are asked here are started, and
    /// those that are not wanted any more are ended. What waited for one that is gone goes on
    /// to the next, as if it had agreed. An isolated policy boundary instead
    /// invalidates every outstanding request at reload.
    pub(crate) fn configure(
        &mut self,
        plugins: &[Plugin],
        surroundings: Surroundings,
        poller: &Poller,
    ) {
        let changed = self.surroundings != surroundings;
        self.surroundings = surroundings;
        // No stale approval or bypass through removal at a policy boundary.
        // Reloading a file at the same path also requires a fresh worker.
        if self.residents.iter().any(|r| r.plugin.confined())
            || plugins.iter().any(Plugin::confined)
        {
            let failure =
                || Failure::NotRun("policy configuration changed, retry the request".into());
            for answer in &mut self.answered {
                answer.result = Err(failure());
                answer.allow_failure = false;
            }
            for mut old in std::mem::take(&mut self.residents) {
                self.stop(old.process.take(), poller);
                for waiting in old.asked.map(|p| p.0).into_iter().chain(old.queue) {
                    self.answered.push(Answered {
                        plugin: old.plugin.name.clone(),
                        allow_failure: false,
                        waiting,
                        result: Err(failure()),
                    });
                }
            }
        }
        let mut old: Vec<Resident> = std::mem::take(&mut self.residents);
        let wanted = plugins
            .iter()
            .filter(|p| p.hooks.iter().any(|h| h.in_controller()));
        for plugin in wanted {
            let kept = old.iter().position(|r| r.plugin.name == plugin.name);
            let mut resident = match kept {
                Some(at) => old.swap_remove(at),
                None => Resident {
                    plugin: plugin.clone(),
                    process: None,
                    queue: VecDeque::new(),
                    queued: 0,
                    asked: None,
                    failures: 0,
                    not_before: Instant::now(),
                    accounting: AccountingStats::default(),
                },
            };
            if changed || resident.plugin.command != plugin.command {
                self.stop(resident.process.take(), poller);
                // The new program is asked again what the old one had not answered.
                if let Some((waiting, _)) = resident.asked.take() {
                    resident.queued += waiting.bytes;
                    resident.queue.push_front(waiting);
                }
                (resident.failures, resident.not_before) = (0, Instant::now());
            }
            resident.plugin = plugin.clone();
            self.residents.push(resident);
        }
        for mut gone in old {
            self.stop(gone.process.take(), poller);
            let waiting = gone.asked.map(|a| a.0).into_iter().chain(gone.queue);
            for waiting in waiting {
                self.answered.push(Answered {
                    plugin: gone.plugin.name.clone(),
                    allow_failure: gone.plugin.allow_failure,
                    waiting,
                    result: Ok(Answer::default()),
                });
            }
        }
        // Started now, so that what is wrong shows before anybody submits.
        for at in 0..self.residents.len() {
            if self.residents[at].process.is_none()
                && let Err(why) = self.start(at, poller)
            {
                self.failed(at, why, poller);
            }
        }
    }

    /// Takes a request in, to be asked of every plugin that wants to hear of it, in order. It
    /// comes straight back if none does.
    pub(crate) fn ask(&mut self, mut waiting: Waiting) -> Handed {
        let hook = waiting.subject.hook();
        let pass = waiting.pass;
        let wants = self.residents.iter().filter(|r| {
            r.plugin.asks(hook)
                && match pass {
                    Pass::All => true,
                    Pass::BeforeSizing => !r.plugin.confined(),
                    Pass::AfterSizing => r.plugin.confined(),
                }
        });
        // A validator sees the final request, after all trusted rewrites.
        waiting.todo = wants
            .clone()
            .filter(|r| !r.plugin.confined())
            .chain(wants.filter(|r| r.plugin.confined()))
            .chain(self.residents.iter().filter(|r| {
                pass != Pass::BeforeSizing && hook == Hook::Submit && r.plugin.asks(Hook::Filter)
            }))
            .map(|r| r.plugin.name.clone())
            .collect();
        self.advance(waiting)
    }

    /// Independent queues for committed records. A slow sink cannot keep
    /// another sink from hearing the event, or delay admission or release.
    pub(crate) fn observe(&mut self, packet: Packet) {
        for resident in self
            .residents
            .iter_mut()
            .filter(|r| r.plugin.asks(Hook::Account))
        {
            if !queue_fits(resident.queue.len(), resident.queued, policy::MAX_LINE) {
                resident.accounting.dropped = resident.accounting.dropped.saturating_add(1);
                self.complaints.push(format!(
                    "plugin {}: accounting queue full, dropped record (dropped={})",
                    resident.plugin.name, resident.accounting.dropped
                ));
                continue;
            }
            let subject = Subject::Account(Box::new(packet));
            let mut waiting = Waiting::new(
                u64::MAX,
                purr_core::spec::Cred::default().into(),
                subject,
                policy::MAX_LINE,
            );
            waiting.due = Some(
                Instant::now() + Duration::from_millis(resident.plugin.timeout.0.unsigned_abs()),
            );
            resident.queued += waiting.bytes;
            resident.queue.push_back(waiting);
        }
    }

    /// Records the outcome of an accounting observer delivery, retrying once when the
    /// bounded queue still has room, and returns a diagnostic log line on retry or failure.
    pub(crate) fn record_accounting(
        &mut self,
        plugin: &str,
        mut waiting: Waiting,
        ok: bool,
    ) -> Option<String> {
        let Some(resident) = self.residents.iter_mut().find(|r| r.plugin.name == plugin) else {
            return (!ok).then(|| {
                format!("plugin {plugin}: accounting record was not acknowledged (plugin removed)")
            });
        };
        if ok {
            resident.accounting.delivered = resident.accounting.delivered.saturating_add(1);
            return None;
        }
        if !waiting.retried && queue_fits(resident.queue.len(), resident.queued, waiting.bytes) {
            waiting.retried = true;
            waiting.due = Some(
                Instant::now() + Duration::from_millis(resident.plugin.timeout.0.unsigned_abs()),
            );
            resident.accounting.retried = resident.accounting.retried.saturating_add(1);
            resident.queued += waiting.bytes;
            resident.queue.push_back(waiting);
            return Some(format!(
                "plugin {plugin}: accounting record unacknowledged, retrying once (retried={})",
                resident.accounting.retried
            ));
        }
        resident.accounting.failed = resident.accounting.failed.saturating_add(1);
        if waiting.retried {
            Some(format!(
                "plugin {plugin}: accounting record failed after retry (failed={}, dropped={})",
                resident.accounting.failed, resident.accounting.dropped
            ))
        } else {
            resident.accounting.dropped = resident.accounting.dropped.saturating_add(1);
            Some(format!(
                "plugin {plugin}: accounting retry queue full, dropped record (failed={}, dropped={})",
                resident.accounting.failed, resident.accounting.dropped
            ))
        }
    }

    #[cfg(test)]
    pub(crate) fn accounting_stats(&self, plugin: &str) -> Option<AccountingStats> {
        self.residents
            .iter()
            .find(|r| r.plugin.name == plugin)
            .map(|r| r.accounting)
    }

    /// Hands a request on to the next plugin.
    pub(crate) fn advance(&mut self, mut waiting: Waiting) -> Handed {
        while let Some(name) = waiting.todo.pop_front() {
            let Some(resident) = self.residents.iter_mut().find(|r| r.plugin.name == name) else {
                continue;
            };
            if !queue_fits(resident.queue.len(), resident.queued, waiting.bytes) {
                return Handed::Full(waiting);
            }
            waiting.due = resident.plugin.confined().then(|| {
                Instant::now() + Duration::from_millis(resident.plugin.timeout.0.unsigned_abs())
            });
            resident.queued += waiting.bytes;
            resident.queue.push_back(waiting);
            return Handed::Queued;
        }
        Handed::Through(waiting)
    }

    /// Drops what waits for a connection that is closed. What is being asked about is
    /// answered, and then thrown away.
    pub(crate) fn forget(&mut self, conn: u64) {
        for resident in &mut self.residents {
            resident.queue.retain(|w| {
                let keep = w.conn != conn;
                if !keep {
                    resident.queued -= w.bytes;
                }
                keep
            });
        }
    }

    /// Puts the next question to every plugin that has none open. `question` words it.
    pub(crate) fn pump(
        &mut self,
        poller: &Poller,
        mut question: impl FnMut(&Plugin, &mut Waiting) -> String,
    ) {
        for at in 0..self.residents.len() {
            while self.residents[at].asked.is_none() {
                let Some(mut waiting) = self.residents[at].queue.pop_front() else {
                    break;
                };
                self.residents[at].queued -= waiting.bytes;
                let line = question(&self.residents[at].plugin, &mut waiting);
                self.send(at, waiting, &line, poller);
            }
        }
    }

    fn send(&mut self, at: usize, waiting: Waiting, line: &str, poller: &Poller) {
        let now = Instant::now();
        let resident = &mut self.residents[at];
        let timeout = Duration::from_millis(resident.plugin.timeout.0.max(0) as u64);
        let due = waiting.due.unwrap_or(now + timeout);
        resident.asked = Some((waiting, due));
        if now >= due {
            return self.give_up(at, Failure::Late(timeout));
        }
        if resident.plugin.confined() && line.is_empty() {
            if resident.plugin.asks(Hook::Filter) {
                return self.give_up(
                    at,
                    Failure::NotRun(format!(
                        "expected 1 to {} configured candidates and a current submission",
                        purr_core::plugin::MAX_CANDIDATES
                    )),
                );
            }
            return self.give_up(
                at,
                Failure::NotRun("policy subject changed or is unavailable".into()),
            );
        }
        if resident.process.is_none() {
            if now < resident.not_before {
                let why = Failure::NotRun("it keeps failing, and is left alone for now".into());
                return self.give_up(at, why);
            }
            if let Err(why) = self.start(at, poller) {
                return self.failed(at, why, poller);
            }
        }
        if let Some(process) = &mut self.residents[at].process
            && let Err(e) = process.tell(line, poller)
        {
            // It may have left without reading; its end says so.
            self.complaints.push(format!(
                "plugin {}: cannot be told: {e}",
                self.residents[at].plugin.name
            ));
        }
    }

    fn start(&mut self, at: usize, poller: &Poller) -> Result<(), Failure> {
        let resident = &mut self.residents[at];
        let surroundings = &self.surroundings;
        trust::check_command(
            &resident.plugin.command,
            &surroundings.owners,
            &surroundings.groups,
        )
        .map_err(Failure::NotRun)?;
        let first = TOKENS + self.next;
        self.next += 4;
        let process = Process::start(
            &resident.plugin.command,
            if resident.plugin.confined() {
                &[]
            } else {
                &surroundings.env
            },
            surroundings.user,
            first,
            poller,
        )
        .map_err(|e| Failure::NotRun(e.to_string()))?;
        resident.process = Some(process);
        Ok(())
    }

    /// Kills a program and keeps what is left of it to be collected.
    fn stop(&mut self, process: Option<Process>, poller: &Poller) {
        let Some(mut process) = process else {
            return;
        };
        process.kill();
        process.unwatch(poller);
        let token = TOKENS + self.next;
        self.next += 1;
        let (mut child, pidfd) = process.leftover();
        if child.try_wait().ok().flatten().is_some() {
            return;
        }
        if poller.add(&pidfd, token, false).is_ok() {
            self.dying.push((token, child, pidfd));
        } else {
            let _ = child.wait();
        }
    }

    /// The open question of a plugin ends without an answer.
    fn give_up(&mut self, at: usize, why: Failure) {
        let resident = &mut self.residents[at];
        if let Some((waiting, _)) = resident.asked.take() {
            self.answered.push(Answered {
                plugin: resident.plugin.name.clone(),
                allow_failure: resident.plugin.allow_failure,
                waiting,
                result: Err(why),
            });
        }
    }

    /// A plugin has failed: it is ended, to be started again, and its open question ends.
    fn failed(&mut self, at: usize, why: Failure, poller: &Poller) {
        let process = self.residents[at].process.take();
        self.stop(process, poller);
        let resident = &mut self.residents[at];
        resident.failures = resident.failures.saturating_add(1);
        // At once the first time, then after ever longer pauses.
        let pause = match resident.failures {
            0 | 1 => Duration::ZERO,
            n => Duration::from_secs(1 << (n - 2).min(5)).min(PAUSE),
        };
        resident.not_before = Instant::now() + pause;
        if resident.asked.is_none() {
            self.complaints
                .push(format!("plugin {}: {why}", resident.plugin.name));
        }
        self.give_up(at, why);
    }

    /// Acts on what has happened to a descriptor of a plugin.
    pub(crate) fn ready(&mut self, ready: Ready, poller: &Poller) {
        if let Some(at) = self.dying.iter().position(|d| d.0 == ready.token) {
            let (_, child, pidfd) = &mut self.dying[at];
            if child.try_wait().ok().flatten().is_some() {
                let _ = poller.remove(&*pidfd);
                self.dying.swap_remove(at);
            }
            return;
        }
        let found = self.residents.iter().enumerate().find_map(|(at, r)| {
            let tokens = r.process.as_ref()?.tokens;
            let pipe = [Pipe::Input, Pipe::Output, Pipe::Errors, Pipe::Ended];
            let which = tokens.iter().position(|&t| t == ready.token)?;
            Some((at, pipe[which]))
        });
        let Some((at, pipe)) = found else {
            return;
        };
        match pipe {
            Pipe::Input => {
                if let Some(process) = &mut self.residents[at].process
                    && process.write(poller).is_err()
                {
                    process.close_input(poller);
                }
            }
            Pipe::Output => {
                let open = self.residents[at]
                    .process
                    .as_mut()
                    .is_none_or(Process::read);
                self.take_lines(at, poller);
                if !open && let Some(process) = &mut self.residents[at].process {
                    // Its end says the rest.
                    process.forget_output(poller);
                }
            }
            Pipe::Errors => self.take_complaints(at),
            Pipe::Ended => self.ended(at, poller),
        }
    }

    /// Takes the answers that have come.
    fn take_lines(&mut self, at: usize, poller: &Poller) {
        loop {
            let resident = &mut self.residents[at];
            let Some(process) = &mut resident.process else {
                return;
            };
            let line = match process.line() {
                Ok(Some(line)) => line,
                Ok(None) => return,
                Err(why) => return self.failed(at, Failure::Rubbish(why.into()), poller),
            };
            let Some((mut waiting, due)) = resident.asked.take() else {
                let why = Failure::Rubbish("it answered what was not asked".into());
                return self.failed(at, why, poller);
            };
            if resident.plugin.confined() && Instant::now() >= due {
                resident.asked = Some((waiting, due));
                let timeout = Duration::from_millis(resident.plugin.timeout.0.unsigned_abs());
                return self.failed(at, Failure::Late(timeout), poller);
            }
            let answer = if resident.plugin.asks(Hook::Filter) {
                placement(&mut waiting, &line)
            } else if resident.plugin.confined()
                && !matches!(line.as_str(), policy::ALLOW | policy::REFUSE)
            {
                Err("expected a policy decision".into())
            } else {
                Answer::read(&line, waiting.subject.hook())
            };
            if process.has_unasked() {
                resident.asked = Some((waiting, Instant::now()));
                let why = Failure::Rubbish("more than one line".into());
                return self.failed(at, why, poller);
            }
            match answer {
                Ok(answer) => {
                    resident.failures = 0;
                    self.answered.push(Answered {
                        plugin: resident.plugin.name.clone(),
                        allow_failure: resident.plugin.allow_failure,
                        waiting,
                        result: Ok(answer),
                    });
                }
                Err(why) => {
                    resident.asked = Some((waiting, Instant::now()));
                    return self.failed(at, Failure::Rubbish(why), poller);
                }
            }
        }
    }

    fn take_complaints(&mut self, at: usize) {
        let resident = &mut self.residents[at];
        let Some(process) = &mut resident.process else {
            return;
        };
        let name = &resident.plugin.name;
        let lines = process.complaints();
        let lines = lines.into_iter().map(|l| format!("plugin {name}: {l}"));
        self.complaints.extend(lines);
    }

    /// The program has ended by itself.
    fn ended(&mut self, at: usize, poller: &Poller) {
        let Some(process) = &mut self.residents[at].process else {
            return;
        };
        let Some(status) = process.status() else {
            return;
        };
        process.read();
        self.take_lines(at, poller);
        self.take_complaints(at);
        let resident = &mut self.residents[at];
        let Some(mut process) = resident.process.take() else {
            return;
        };
        if let Some(line) = process.last_complaint() {
            self.complaints
                .push(format!("plugin {}: {line}", resident.plugin.name));
        }
        process.unwatch(poller);
        let how = (!status.success()).then(|| status.to_string());
        match (how, resident.asked.take()) {
            // A program that answers once and leaves has not failed, and is started anew
            // for a question that it did not see.
            (None, Some((mut waiting, _))) if !waiting.retried && !resident.plugin.confined() => {
                waiting.retried = true;
                resident.queued += waiting.bytes;
                resident.queue.push_front(waiting);
            }
            (None, None) => {}
            (how, asked) => {
                resident.asked = asked;
                let how = how.unwrap_or_else(|| "it ended without answering".into());
                self.failed(at, Failure::Ended(how), poller);
            }
        }
    }

    /// When an open question will have had its time.
    pub(crate) fn deadline(&self) -> Option<Instant> {
        let open = self.residents.iter().filter_map(|r| r.asked.as_ref());
        open.map(|a| a.1).min()
    }

    /// Ends the plugins that have had their time.
    pub(crate) fn expire(&mut self, poller: &Poller) {
        let now = Instant::now();
        for at in 0..self.residents.len() {
            let resident = &self.residents[at];
            if resident.asked.as_ref().is_some_and(|a| a.1 <= now) {
                let timeout = resident.plugin.timeout.0.max(0) as u64;
                let why = Failure::Late(Duration::from_millis(timeout));
                self.failed(at, why, poller);
            }
        }
    }

    /// What has been answered since the last call.
    pub(crate) fn take_answers(&mut self) -> Vec<Answered> {
        std::mem::take(&mut self.answered)
    }

    /// True if something has been answered and not been taken.
    pub(crate) fn has_answers(&self) -> bool {
        !self.answered.is_empty()
    }

    /// True if nothing waits for a plugin.
    pub(crate) fn idle(&self) -> bool {
        let busy = |r: &Resident| r.asked.is_some() || !r.queue.is_empty();
        self.answered.is_empty() && !self.residents.iter().any(busy)
    }
}

/// A filter can discard candidates only. Consume the mask privately so it
/// cannot be interpreted as a diagnostic, a rewrite, or a new list of IDs.
fn placement(waiting: &mut Waiting, line: &str) -> Result<Answer, String> {
    let Subject::Submit { job, .. } = &mut waiting.subject else {
        return Err("not a submission".into());
    };
    let roster = job
        .spec
        .res
        .extras
        .as_mut()
        .and_then(|e| e.policy_nodes.as_mut())
        .ok_or("no candidate roster")?;
    policy::filter::select(line, roster)?;
    let refusal = roster
        .is_empty()
        .then(|| "no nodes remain after site filtering".to_owned());
    Ok(Answer {
        refuse: refusal,
        ..Answer::default()
    })
}

impl Drop for Plugins {
    fn drop(&mut self) {
        for resident in &mut self.residents {
            if let Some(process) = resident.process.take() {
                process.kill();
                let (mut child, _) = process.leftover();
                let _ = child.wait();
            }
        }
        for (_, child, _) in &mut self.dying {
            let _ = child.wait();
        }
    }
}

/// The names of users, which are looked up once each: a slow directory service must not be
/// asked for every submission.
#[derive(Default)]
pub(crate) struct Users(HashMap<u32, String>);

impl Users {
    pub(crate) fn name(&mut self, uid: u32) -> String {
        let look = || purr_sys::user::by_uid(uid).map_or_else(|| uid.to_string(), |u| u.name);
        self.0.entry(uid).or_insert_with(look).clone()
    }
}
