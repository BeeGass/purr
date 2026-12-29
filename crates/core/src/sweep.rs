//! A pull queue belongs to one allocation. Only its controller issues leases.
//! Every mutation is a small, replayable event. Deadlines are exclusive.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};

use crate::spec::ArraySpec;
use crate::time::{Span, Time};

/// Maximum number of input elements per allocation.
pub const MAX_TASKS: usize = 100_000;
/// Bound sparse arrays separately from their expanded size.
pub const MAX_RANGES: usize = 1024;
/// Bound both concurrent clients and the memory used to recognize duplicates.
pub const MAX_WORKERS: usize = 8192;

/// Random identity of one worker process. Each of its pulls has a sequence number.
pub type Worker = [u8; 16];

/// The immutable definition of a sweep.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    /// Array indices and optional concurrency limit.
    pub array: ArraySpec,
    /// Maximum duration of a claim, measured at the controller.
    pub lease: Span,
    /// Maximum number of grants of an element after losses, including the first.
    pub attempts: u16,
    /// Digest of the command, arguments and optional parameter file.
    pub command: [u8; 32],
}

impl Plan {
    /// Validate and expand once at creation. A malformed RPC cannot silently
    /// select a different range from the one the client intended.
    ///
    /// # Errors
    /// Returns an error if the lease, attempt count, array ranges, or concurrency limit are out of bounds or expand beyond `MAX_TASKS`.
    // GUARDRAIL-ALLOW(DESIGN-STRINGLY-ERR): owner=API-DESIGN reason=preserves cross-crate Result<_, &'static str> contract
    pub fn tasks(&self) -> Result<Vec<u32>, &'static str> {
        if !(1000..=86_400_000).contains(&self.lease.0) || !(1..=64).contains(&self.attempts) {
            return Err("sweep lease must be 1s to 24h and attempts 1 to 64");
        }
        if self.array.ranges.is_empty()
            || self.array.ranges.len() > MAX_RANGES
            || self
                .array
                .ranges
                .iter()
                .any(|r| r.step == 0 || r.first > r.last)
            || self
                .array
                .max_running
                .is_some_and(|n| n == 0 || n as usize > MAX_WORKERS)
        {
            return Err("invalid sweep array, range count or concurrency");
        }
        self.array
            .tasks(MAX_TASKS)
            .ok_or("a sweep takes at most 100000 elements")
    }
}

/// Fence for one element. The enclosing RPC also names the exact allocation attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ticket {
    /// Array task index.
    pub task: u32,
    /// Starts at one and increases on redistribution.
    pub generation: u16,
    /// Holder of this lease.
    pub worker: Worker,
    /// Pull sequence of the worker.
    pub sequence: u32,
}

impl Ticket {
    /// Exact worker and generation, with an exclusive expiry boundary.
    /// This is the predicate checked by `Purr.SweepLease.fresh`.
    #[must_use]
    pub fn accepts(self, sent: Self, now: Time, due: Time) -> bool {
        self == sent && now < due
    }
}

/// A worker request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Operation {
    /// Create the queue, or verify that an earlier open had the same definition.
    Open(Plan),
    /// One outstanding claim per worker. Repeat the same sequence after a lost reply.
    Pull {
        /// Worker process.
        worker: Worker,
        /// Starts at one.
        sequence: u32,
        /// Must agree with the opened queue.
        command: [u8; 32],
    },
    /// Publish this task's exit status exactly once.
    Complete(Ticket, u8),
    /// Inspect counts, without exposing worker handles.
    Status,
}

/// The queue's visible counters. A terminal allocation can leave unfinished tasks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    /// Input elements.
    pub total: u32,
    /// Eligible to claim.
    pub ready: u32,
    /// Live leases.
    pub active: u32,
    /// Successful commands.
    pub succeeded: u32,
    /// Commands that returned nonzero.
    pub failed: u32,
    /// Elements with no retries left.
    pub exhausted: u32,
    /// Leases lost or invalidated by requeue.
    pub expired: u32,
    /// Grants including retries.
    pub issued: u32,
    /// The allocation ended before these tasks could finish.
    pub unfinished: u32,
    /// The allocation is over.
    pub closed: bool,
}

impl Status {
    /// Whether every input has a terminal result.
    #[must_use]
    pub fn done(self) -> bool {
        self.succeeded + self.failed + self.exhausted == self.total
    }
}

/// The answer to a sweep request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Answer {
    /// Opening, inspection or no tasks left.
    Status(Status),
    /// A task and how much of its lease remains.
    Granted(Ticket, Span),
    /// No free task right now. Retry the same sequence after this interval.
    Wait(Span),
    /// The completion was accepted, including an exact duplicate.
    Accepted,
    /// This ticket has expired, belongs to another holder, or was superseded.
    Stale,
}

/// Changes committed with the ordinary controller log. Time is on the envelope.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Change {
    /// The queue was created.
    Opened(Plan),
    /// One ready element acquired its next holder.
    Granted(Ticket),
    /// The lease reached its deadline without an accepted result.
    Expired(Ticket),
    /// The worker reported the command's exit code.
    Completed(Ticket, u8),
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Session {
    last: u32,
    active: Option<(Ticket, Time)>,
}

/// Retained while its job remains visible. A finished job keeps only the totals.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Queue {
    status: Status,
    live: Option<Box<Live>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Live {
    plan: Plan,
    ready: VecDeque<(u32, u16)>,
    workers: BTreeMap<Worker, Session>,
    deadlines: BTreeSet<(Time, Worker)>,
    receipts: BTreeMap<u32, (Ticket, u8)>,
}

impl Queue {
    pub(crate) fn new(plan: Plan) -> Result<Self, &'static str> {
        let tasks = plan.tasks()?;
        let total = tasks.len() as u32;
        let ready = tasks.into_iter().map(|task| (task, 1)).collect();
        Ok(Self {
            status: Status {
                total,
                ready: total,
                ..Status::default()
            },
            live: Some(Box::new(Live {
                plan,
                ready,
                workers: BTreeMap::new(),
                deadlines: BTreeSet::new(),
                receipts: BTreeMap::new(),
            })),
        })
    }

    pub(crate) const fn status(&self) -> Status {
        self.status
    }

    pub(crate) fn matches(&self, plan: &Plan) -> bool {
        self.live.as_ref().is_some_and(|q| q.plan == *plan)
    }

    pub(crate) fn expired(&self, now: Time) -> Option<Ticket> {
        let queue = self.live.as_ref()?;
        let (deadline, worker) = queue.deadlines.first()?;
        if now < *deadline {
            return None;
        }
        Some(queue.workers.get(worker)?.active?.0)
    }

    pub(crate) fn pull(
        &self,
        now: Time,
        worker: Worker,
        sequence: u32,
        command: [u8; 32],
    ) -> Result<Answer, &'static str> {
        let live = self.live.as_ref().ok_or("the sweep is closed")?;
        if command != live.plan.command {
            return Err("the command or parameter file differs from the sweep");
        }
        if sequence == 0 || worker == [0; 16] {
            return Err("invalid worker or pull sequence");
        }
        match live.workers.get(&worker) {
            Some(session) => {
                if let Some((ticket, due)) = session.active {
                    return Ok(if sequence == session.last && now < due {
                        Answer::Granted(ticket, due - now)
                    } else {
                        Answer::Stale
                    });
                }
                if session.last.checked_add(1) != Some(sequence) {
                    return Ok(Answer::Stale);
                }
            }
            None if sequence != 1 => return Ok(Answer::Stale),
            None if live.workers.len() >= MAX_WORKERS => return Err("too many sweep workers"),
            None => {}
        }
        if self.status.done() {
            return Ok(Answer::Status(self.status));
        }
        let limit = live.plan.array.max_running.unwrap_or(MAX_WORKERS as u32);
        if let Some(&(task, generation)) = live.ready.front()
            && self.status.active < limit
        {
            let ticket = Ticket {
                task,
                generation,
                worker,
                sequence,
            };
            return Ok(Answer::Granted(ticket, live.plan.lease));
        }
        let (due, _) = live.deadlines.first().ok_or("inconsistent sweep queue")?;
        Ok(Answer::Wait(Span((*due - now).0.clamp(5, 100))))
    }

    pub(crate) fn completion(
        &self,
        ticket: Ticket,
        code: u8,
        now: Time,
    ) -> Result<(Answer, bool), &'static str> {
        let live = self.live.as_ref().ok_or("the sweep is closed")?;
        if let Some((old, result)) = live.receipts.get(&ticket.task)
            && *old == ticket
        {
            return if *result == code {
                Ok((Answer::Accepted, false))
            } else {
                Err("a completed sweep task has a different result")
            };
        }
        let active = live.workers.get(&ticket.worker).and_then(|s| s.active);
        if active.is_some_and(|(held, due)| held.accepts(ticket, now, due)) {
            Ok((Answer::Accepted, true))
        } else {
            Ok((Answer::Stale, false))
        }
    }

    /// A retransmitted pull returns the same ticket without a second event.
    pub(crate) fn owns(&self, ticket: Ticket) -> bool {
        self.live
            .as_ref()
            .and_then(|q| q.workers.get(&ticket.worker))
            .and_then(|s| s.active)
            .is_some_and(|(held, _)| held == ticket)
    }

    pub(crate) fn apply(&mut self, change: &Change, now: Time) -> Result<(), &'static str> {
        let live = self.live.as_mut().ok_or("the sweep is closed")?;
        match *change {
            Change::Opened(_) => return Err("sweep already open"),
            Change::Granted(ticket) => {
                let deadline = now + live.plan.lease;
                let session = live.workers.entry(ticket.worker).or_default();
                if session.active.is_some()
                    || session.last.checked_add(1) != Some(ticket.sequence)
                    || live.ready.front() != Some(&(ticket.task, ticket.generation))
                    || self.status.active
                        >= live.plan.array.max_running.unwrap_or(MAX_WORKERS as u32)
                    || deadline <= now
                {
                    return Err("invalid sweep grant");
                }
                live.ready.pop_front();
                session.last = ticket.sequence;
                session.active = Some((ticket, deadline));
                live.deadlines.insert((deadline, ticket.worker));
                self.status.ready -= 1;
                self.status.active += 1;
                self.status.issued += 1;
            }
            Change::Expired(ticket) | Change::Completed(ticket, _) => {
                let session = live
                    .workers
                    .get_mut(&ticket.worker)
                    .ok_or("unknown worker")?;
                let (held, due) = session.active.ok_or("no outstanding lease")?;
                let expired = matches!(change, Change::Expired(_));
                if ticket != held || expired != (now >= due) {
                    return Err("a stale sweep transition cannot be replayed");
                }
                session.active = None;
                live.deadlines.remove(&(due, ticket.worker));
                self.status.active -= 1;
                if let Change::Completed(_, code) = *change {
                    live.receipts.insert(ticket.task, (ticket, code));
                    self.status.succeeded += u32::from(code == 0);
                    self.status.failed += u32::from(code != 0);
                } else {
                    live.retry(ticket, &mut self.status);
                }
            }
        }
        Ok(())
    }

    pub(crate) fn requeue(&mut self) {
        if let Some(live) = &mut self.live {
            for (_, session) in std::mem::take(&mut live.workers) {
                if let Some((ticket, _)) = session.active {
                    self.status.active -= 1;
                    live.retry(ticket, &mut self.status);
                }
            }
            live.deadlines.clear();
            // A completion from the old allocation cannot acknowledge a new
            // attempt. Completed indices remain absent from the ready queue.
            live.receipts.clear();
        }
    }

    pub(crate) fn close(&mut self) {
        self.live = None;
        self.status.closed = true;
        self.status.unfinished = self.status.ready + self.status.active;
        self.status.ready = 0;
        self.status.active = 0;
    }
}

impl Live {
    fn retry(&mut self, ticket: Ticket, status: &mut Status) {
        status.expired += 1;
        if ticket.generation == self.plan.attempts {
            status.exhausted += 1;
        } else {
            self.ready.push_front((ticket.task, ticket.generation + 1));
            status.ready += 1;
        }
    }
}

#[cfg(test)]
mod tests;
