//! Job mail is a durable result of an opted-in job transition. The state
//! machine never invokes the provider, including while replaying the log.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::event::Event;
use crate::ids::{JobId, Run};
use crate::job::{Exit, Job, JobState};
use crate::state::{Inconsistent, JobTable};
use crate::time::{Span, Time};

/// Bound memory and the amount of work needed to find the next dispatch.
pub const CAPACITY: usize = 1024;
/// Each invocation first consumes a durable claim. Even repeated crashes are bounded.
pub const TRIES: u8 = 3;

/// The names accepted by the submission commands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Kind {
    /// The allocation started.
    Begin,
    /// Any terminal result.
    End,
    /// Unsuccessful completion.
    Fail,
    /// A new attempt was queued.
    Requeue,
    /// A dependency became impossible.
    InvalidDepend,
    /// Half of the granted active time elapsed.
    Half,
    /// Four fifths elapsed.
    Eighty,
    /// Nine tenths elapsed.
    Ninety,
    /// The full time limit elapsed.
    Limit,
    /// Modifier selecting per-task lifecycle reports.
    ArrayTasks,
}

use Kind::{ArrayTasks, Begin, Eighty, End, Fail, Half, InvalidDepend, Limit, Ninety, Requeue};

const NAMES: &[(Kind, &str)] = &[
    (Begin, "BEGIN"),
    (End, "END"),
    (Fail, "FAIL"),
    (Requeue, "REQUEUE"),
    (InvalidDepend, "INVALID_DEPEND"),
    (Half, "TIME_LIMIT_50"),
    (Eighty, "TIME_LIMIT_80"),
    (Ninety, "TIME_LIMIT_90"),
    (Limit, "TIME_LIMIT"),
    (ArrayTasks, "ARRAY_TASKS"),
];

impl Kind {
    /// Spelling shared by the CLI and the provider environment.
    #[must_use]
    pub fn name(self) -> &'static str {
        NAMES[self as usize].1
    }
}

/// Event choices and a normalized comma-separated recipient list.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Plan {
    /// Event choices, without duplicates.
    pub events: BTreeSet<Kind>,
    /// Resolved by the controller, never by the launcher.
    pub recipient: Option<String>,
}

impl Plan {
    /// A recipient alone does not enable notifications.
    ///
    /// # Errors
    /// Returns an error if `types` contains an unknown mail type or `user` fails recipient validation.
    // GUARDRAIL-ALLOW(DESIGN-STRINGLY-ERR): owner=API-DESIGN reason=preserves cross-crate Result<_, &'static str> contract
    pub fn parse(types: Option<&str>, user: Option<&str>) -> Result<Option<Self>, &'static str> {
        let mut events = BTreeSet::new();
        let mut none = false;
        for word in types.into_iter().flat_map(|s| s.split(',')) {
            if word.eq_ignore_ascii_case("all") {
                events.extend([Begin, End, Fail, InvalidDepend, Requeue]);
            } else if word.eq_ignore_ascii_case("none") {
                none = true;
            } else if let Some(&(kind, _)) = NAMES.iter().find(|x| word.eq_ignore_ascii_case(x.1)) {
                events.insert(kind);
            } else {
                return Err("invalid or unsupported --mail-type");
            }
        }
        let recipient = user.map(|s| recipients(s, None)).transpose()?;
        Ok(
            (!none && events.iter().any(|k| *k != ArrayTasks))
                .then_some(Self { events, recipient }),
        )
    }

    /// Revalidate untrusted wire input, resolve the default from the
    /// authenticated identity and freeze the domain for this job.
    pub(crate) fn resolve(
        &mut self,
        login: Option<&str>,
        domain: Option<&str>,
    ) -> Result<(), &'static str> {
        if self.events.iter().all(|k| *k == ArrayTasks) {
            return Err("empty job mail selection");
        }
        let raw = self
            .recipient
            .as_deref()
            .or(login)
            .ok_or("unknown login, use --mail-user")?;
        if self.recipient.is_none() && (raw.contains(',') || raw.contains('@')) {
            return Err("login cannot be used for mail, use --mail-user");
        }
        self.recipient = Some(recipients(raw, domain)?);
        Ok(())
    }
}

/// Domain labels accepted by MailDomain and qualified recipients.
#[must_use]
pub fn valid_domain(s: &str) -> bool {
    s.len() <= 253
        && s.split('.').all(|part| {
            !part.is_empty()
                && part.len() <= 63
                && !part.starts_with('-')
                && !part.ends_with('-')
                && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

/// Restrict each address to one ordinary mailbox. In particular, no options,
/// aliases starting with a pipe, file paths, control characters or display names.
///
/// # Errors
/// Returns an error if `raw` exceeds length or recipient limits, contains an invalid mailbox or domain, or lacks a valid address.
// GUARDRAIL-ALLOW(DESIGN-STRINGLY-ERR): owner=API-DESIGN reason=preserves cross-crate Result<_, &'static str> contract
pub fn recipients(raw: &str, domain: Option<&str>) -> Result<String, &'static str> {
    const BAD: &str = "invalid --mail-user address or too many recipients";
    if raw.len() > 2048 {
        return Err(BAD);
    }
    let mut valid = Vec::new();
    for addr in raw.split(',') {
        let (local, suffix) = addr
            .split_once('@')
            .map_or((addr, domain), |(l, d)| (l, Some(d)));
        if local.len() > 64
            || !local
                .as_bytes()
                .first()
                .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
            || !local
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
            || local.ends_with('.')
            || local.contains("..")
            || suffix.is_some_and(|s| !valid_domain(s))
        {
            return Err(BAD);
        }
        let address = match suffix {
            Some(d) => format!("{local}@{}", d.to_ascii_lowercase()),
            None => local.to_string(),
        };
        if address.len() > 254 {
            return Err(BAD);
        }
        if !valid.contains(&address) {
            valid.push(address);
        }
        if valid.len() > 8 {
            return Err(BAD);
        }
    }
    Ok(valid.join(","))
}

/// What the controller knows, independently of downstream delivery.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Outcome {
    /// MailProg exited with status zero.
    Accepted,
    /// The program could not be started or returned failure.
    Failed,
    /// Timeout, signal, worker loss or an interrupted unacknowledged invocation.
    Unknown,
}

/// A provider claim is unique within one cluster history.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claim {
    /// Original transition position, stable across retries.
    pub id: u64,
    /// Provider invocation, one-based.
    pub attempt: u8,
}

/// Facts beyond the ordinary job lifecycle.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Change {
    /// A timer fired or a dependency became impossible.
    Trigger(Run, Kind, Time),
    /// A single attempt was reserved before external I/O.
    Claim(Claim, Time),
    /// The provider's outcome for that attempt.
    Receipt(Claim, Outcome, Time),
}

/// A self-contained message. No script, environment, job name or output.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Delivery {
    /// Stable key within this controller history.
    pub id: u64,
    /// Owner of the workload.
    pub uid: u32,
    /// Source attempt, including for an aggregate report.
    pub run: Run,
    /// Array id if applicable.
    pub array: Option<JobId>,
    /// Task number for individual reports only.
    pub task: Option<u32>,
    /// Canonical recipient list.
    pub recipient: String,
    /// Notification type.
    pub kind: Kind,
    /// Result for the job, or the combined array state.
    pub state: JobState,
    /// Active time on this attempt.
    pub elapsed: Span,
    /// Time spent waiting.
    pub queued: Span,
    /// Smallest observed exit code.
    pub min_code: u8,
    /// Largest observed code and signal.
    pub exit: Exit,
    /// First permitted dispatch time.
    pub due: Time,
    tries: u8,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Aggregate {
    remaining: u32,
    resident: u32,
    began: bool,
    requeued: Option<u32>,
    failures: u32,
    // Counts make an undo or requeue of a completed task reversible even
    // after siblings have been purged. Exit codes and signals are bytes.
    codes: BTreeMap<u8, u32>,
    signals: BTreeMap<u8, u32>,
}

impl Aggregate {
    fn reopen(&mut self, job: &Job) {
        if job.end.is_none() {
            return;
        }
        if self.remaining == 0 {
            self.began = false;
        }
        self.remaining += 1;
        self.failures -= u32::from(job.state != JobState::Completed);
        for (counts, key) in [
            (&mut self.codes, job.exit.code),
            (&mut self.signals, job.exit.signal),
        ] {
            if let Some(n) = counts.get_mut(&key) {
                *n -= 1;
                if *n == 0 {
                    counts.remove(&key);
                }
            }
        }
    }
}

/// At most one provider process is claimed at a time, including across restarts.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Outbox {
    /// Outstanding messages, indexed by originating journal position.
    pub pending: BTreeMap<u64, Delivery>,
    /// A recovered claim must be settled as unknown before any retry.
    pub claimed: Option<Claim>,
    /// Number of messages accepted by the configured program.
    pub accepted: u64,
    /// Messages exhausted after failed or uncertain attempts.
    pub failed: u64,
    /// Invocations for which the controller cannot know the outcome.
    pub uncertain: u64,
    /// Messages refused because the bounded outbox was full.
    pub dropped: u64,
    fired: BTreeMap<Run, BTreeSet<Kind>>,
    arrays: BTreeMap<JobId, Aggregate>,
}

/// Lifetime provider statistics. The job journal owns these independently of sdiag resets.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    /// Waiting for a provider result or a retry.
    pub pending: u64,
    /// Messages the local program accepted.
    pub accepted: u64,
    /// Messages that exhausted their attempts.
    pub failed: u64,
    /// Attempts whose external outcome was unknown.
    pub uncertain: u64,
    /// Overflowed messages.
    pub dropped: u64,
}

impl Outbox {
    /// Statistics safe to publish without message contents.
    #[must_use]
    pub fn summary(&self) -> Summary {
        Summary {
            pending: self.pending.len() as u64,
            accepted: self.accepted,
            failed: self.failed,
            uncertain: self.uncertain,
            dropped: self.dropped,
        }
    }

    /// Next due message, skipping delayed retries.
    #[must_use]
    pub fn next(&self) -> Option<(Time, Claim)> {
        if self.claimed.is_some() {
            return None;
        }
        let d = self.pending.values().min_by_key(|d| (d.due, d.id))?;
        Some((
            d.due,
            Claim {
                id: d.id,
                attempt: d.tries + 1,
            },
        ))
    }

    pub(crate) fn fired(&self, run: Run, kind: Kind) -> bool {
        self.fired
            .get(&run)
            .is_some_and(|marks| marks.contains(&kind))
    }

    fn receipt(&mut self, claim: Claim, outcome: Outcome, at: Time) -> Result<(), Inconsistent> {
        if self.claimed != Some(claim) {
            return Err(Inconsistent("stale job mail receipt".into()));
        }
        self.claimed = None;
        if outcome == Outcome::Unknown {
            self.uncertain += 1;
        }
        if outcome == Outcome::Accepted {
            self.accepted += 1;
        } else if claim.attempt == TRIES {
            self.failed += 1;
        } else {
            self.pending
                .get_mut(&claim.id)
                .ok_or_else(|| Inconsistent("missing job mail".into()))?
                .due = at + Span::from_secs(if claim.attempt == 1 { 1 } else { 5 });
            return Ok(());
        }
        self.pending.remove(&claim.id);
        Ok(())
    }
}

/// Called on the pre-transition state. One lifecycle transition contributes
/// at most one delivery, so its journal position is a unique message key.
pub(crate) fn observe(
    mail: &mut Arc<Outbox>,
    jobs: &JobTable,
    position: u64,
    event: &Event,
) -> Result<(), Inconsistent> {
    let (run, at) = match *event {
        Event::Submitted {
            first,
            ref tasks,
            ref spec,
            ..
        } => {
            if !tasks.is_empty()
                && spec
                    .mail
                    .as_ref()
                    .is_some_and(|p| !p.events.contains(&ArrayTasks))
            {
                let count = tasks.len() as u32;
                Arc::make_mut(mail).arrays.insert(
                    first,
                    Aggregate {
                        remaining: count,
                        resident: count,
                        ..Aggregate::default()
                    },
                );
            }
            return Ok(());
        }
        Event::Purged(ref ids) if !mail.arrays.is_empty() => {
            let arrays = &mut Arc::make_mut(mail).arrays;
            for id in ids {
                if let Some(slot) = jobs.get(*id).and_then(|j| j.array)
                    && let Some(a) = arrays.get_mut(&slot.base)
                {
                    a.resident -= 1;
                    if a.resident == 0 {
                        arrays.remove(&slot.base);
                    }
                }
            }
            return Ok(());
        }
        Event::Mail(Change::Claim(claim, at)) => {
            if !mail
                .next()
                .is_some_and(|(due, next)| at >= due && claim == next)
            {
                return Err(Inconsistent("invalid job mail claim".into()));
            }
            let out = Arc::make_mut(mail);
            out.claimed = Some(claim);
            out.pending
                .get_mut(&claim.id)
                .ok_or_else(|| Inconsistent("missing job mail claim".into()))?
                .tries = claim.attempt;
            return Ok(());
        }
        Event::Mail(Change::Receipt(claim, result, at)) => {
            return Arc::make_mut(mail).receipt(claim, result, at);
        }
        Event::Started { run, at, .. }
        | Event::Finished { run, at, .. }
        | Event::Undone { run, at }
        | Event::Requeued { run, at, .. }
        | Event::Mail(Change::Trigger(run, _, at)) => (run, at),
        _ => return Ok(()),
    };
    let Some((job, plan)) = jobs
        .get(run.job)
        .filter(|j| j.run() == run)
        .and_then(|job| job.spec.mail.as_ref().map(|plan| (job, plan)))
    else {
        return if matches!(event, Event::Mail(_)) {
            Err(Inconsistent("unrequested job mail".into()))
        } else {
            Ok(())
        };
    };
    let out = Arc::make_mut(mail);
    let array = job.array.map(|a| a.base);
    let mut aggregate = array.and_then(|base| out.arrays.get_mut(&base));
    let mut task = job.array.map(|a| a.task);
    let mut status = job.state;
    let mut min_code = 0;
    let mut exit = Exit::default();
    if aggregate.is_some() && !matches!(event, Event::Mail(_)) {
        task = None;
    }
    let kind = match *event {
        Event::Started { .. } => {
            if let Some(a) = aggregate
                && std::mem::replace(&mut a.began, true)
            {
                return Ok(());
            }
            status = JobState::Running;
            Begin
        }
        Event::Finished {
            state,
            exit: result,
            ..
        } => {
            out.fired.remove(&run);
            status = state;
            exit = result;
            min_code = exit.code;
            if let Some(a) = aggregate {
                if a.remaining == 0 {
                    return Err(Inconsistent("array already finished".into()));
                }
                a.remaining -= 1;
                a.failures += u32::from(state != JobState::Completed);
                *a.codes.entry(exit.code).or_default() += 1;
                *a.signals.entry(exit.signal).or_default() += 1;
                if a.remaining != 0 {
                    return Ok(());
                }
                if a.failures != 0 {
                    status = JobState::Failed;
                }
                min_code = a
                    .codes
                    .first_key_value()
                    .map_or(exit.code, |(code, _)| *code);
                exit.code = a
                    .codes
                    .last_key_value()
                    .map_or(exit.code, |(code, _)| *code);
                exit.signal = a
                    .signals
                    .last_key_value()
                    .map_or(exit.signal, |(signal, _)| *signal);
            }
            if status != JobState::Completed && plan.events.contains(&Fail) {
                Fail
            } else {
                End
            }
        }
        Event::Undone { .. } | Event::Requeued { .. } => {
            if matches!(event, Event::Undone { .. }) && job.end.is_none() {
                return Ok(());
            }
            out.fired.remove(&run);
            if let Some(a) = aggregate.as_mut() {
                a.reopen(job);
            }
            if matches!(event, Event::Undone { .. }) && job.alloc.is_none() {
                return Ok(());
            }
            if let Some(a) = aggregate {
                if a.requeued.is_some_and(|n| n >= run.attempt) {
                    return Ok(());
                }
                a.requeued = Some(run.attempt);
            }
            status = JobState::Pending;
            Requeue
        }
        Event::Mail(Change::Trigger(_, kind, _)) => {
            if !matches!(kind, Half | Eighty | Ninety | Limit | InvalidDepend)
                || !plan.events.contains(&kind)
                || job.end.is_some()
                || !out.fired.entry(run).or_default().insert(kind)
            {
                return Err(Inconsistent("duplicate or invalid job mail trigger".into()));
            }
            kind
        }
        _ => unreachable!(),
    };
    if !plan.events.contains(&kind) {
        return Ok(());
    }
    if out.pending.len() >= CAPACITY {
        out.dropped += 1;
        return Ok(());
    }
    let recipient = plan
        .recipient
        .clone()
        .ok_or_else(|| Inconsistent("unresolved mail recipient".into()))?;
    let queued = (job.start.unwrap_or(at) - job.submit).max(Span(0));
    out.pending.insert(
        position,
        Delivery {
            id: position,
            uid: job.spec.cred.uid,
            run,
            array,
            task,
            recipient,
            kind,
            state: status,
            elapsed: job.elapsed(at),
            queued,
            min_code,
            exit,
            due: at,
            tries: 0,
        },
    );
    Ok(())
}
