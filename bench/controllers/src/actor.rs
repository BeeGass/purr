//! Experimental asynchronous advice. Reads and submissions never wait for model fitting.
//! Logical timestamps are seconds from the controller. The benchmark clock is wall time.

use crate::advice::{Advisor, Bus, Interval, Policy, Request, Snapshot, View, valid_observation};
use crate::filter::Observation;
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const MAX_JOBS: usize = 16_384;
const TTL: u64 = 30;
const WAIT: Duration = Duration::from_secs(10);

struct Frame {
    epoch: u64,
    sequence: u64,
    now: u64,
    healthy: usize,
    pending: Vec<Request>,
    running: Vec<(Request, Observation)>,
    ended: Vec<(Request, Option<u64>)>,
    interval: Interval,
    slowdown: f64,
}

enum Message {
    Frame(Frame, Bus, SyncSender<bool>),
    // The benchmark can deterministically hold the worker while filling the mailbox.
    Pause(SyncSender<()>, Receiver<()>),
}

#[derive(Debug, PartialEq, Eq)]
enum Rejected {
    Sequence,
    Oversize,
    Full,
    Closed,
}

type Active = BTreeMap<usize, (Request, Option<f64>)>;

struct Model {
    advisor: Advisor,
    active: Active,
    highest: Option<usize>,
}

fn same(a: Request, b: Request) -> bool {
    a.id == b.id
        && a.submit == b.submit
        && a.nodes == b.nodes
        && a.limit == b.limit
        && a.signature == b.signature
}

fn ordered(mut ids: impl Iterator<Item = usize>) -> bool {
    let mut last = None;
    ids.all(|id| {
        let valid = last.is_none_or(|p| id > p);
        last = Some(id);
        valid
    })
}

impl Model {
    /// The receiver treats a frame as a complete active set plus explicit exits.
    /// Discard the entire generation after any invalid input, even halfway through a frame.
    fn process(&mut self, frame: Frame, capacity: usize) -> Option<Snapshot> {
        let interval = &frame.interval;
        if frame.healthy > capacity
            || interval.failures > capacity
            || interval.seconds <= 0.0
            || ![
                interval.seconds,
                interval.arrivals,
                interval.bursts,
                interval.service,
                frame.slowdown,
            ]
            .into_iter()
            .all(|v| (0.0..=1e24).contains(&v))
            || !ordered(frame.pending.iter().map(|j| j.id))
            || !ordered(frame.running.iter().map(|(j, _)| j.id))
            || !ordered(frame.ended.iter().map(|(j, _)| j.id))
        {
            return None;
        }
        let mut next = Active::new();
        let mut free = frame.healthy;
        let pending = frame.pending.iter().map(|&job| (job, None));
        let running = frame.running.iter().map(|&(job, obs)| (job, Some(obs)));
        for (job, obs) in pending.chain(running) {
            if job.submit > frame.now || job.nodes == 0 || job.nodes > capacity || job.limit == 0 {
                return None;
            }
            let elapsed = if let Some(obs) = obs {
                if !valid_observation(&obs)
                    || obs.throughput.is_some_and(|v| v >= 11.0)
                    || obs.elapsed > (frame.now - job.submit).min(job.limit) as f64
                {
                    return None;
                }
                free = free.checked_sub(job.nodes)?;
                Some(obs.elapsed)
            } else {
                None
            };
            if let Some((old, old_elapsed)) = self.active.remove(&job.id) {
                if !same(old, job) || (old_elapsed.is_some() && elapsed <= old_elapsed) {
                    return None;
                }
            } else if self.highest.is_some_and(|id| job.id <= id) {
                return None;
            }
            if next.insert(job.id, (job, elapsed)).is_some() {
                return None;
            }
        }
        for &(job, seconds) in &frame.ended {
            let (old, elapsed) = self.active.remove(&job.id)?;
            if !same(old, job)
                || seconds.is_some_and(|d| {
                    d == 0
                        || d > job.limit
                        || d > frame.now - job.submit
                        || (d as f64) < elapsed.unwrap_or(0.0)
                })
            {
                return None;
            }
        }
        if !self.active.is_empty() {
            return None;
        }
        self.highest = self.highest.max(next.keys().next_back().copied());
        self.active = next;
        for (job, seconds) in frame.ended {
            self.advisor.ended(job, seconds);
        }
        let before = self.advisor.rejected;
        let result = self.advisor.advise(View {
            now: frame.now,
            epoch: frame.epoch,
            healthy: frame.healthy,
            pending: &frame.pending,
            running: &frame.running,
            interval: frame.interval,
            slowdown: frame.slowdown,
        });
        (before == self.advisor.rejected).then_some(result)
    }
}

fn worker(rx: Receiver<Message>, policy: Policy, capacity: usize) {
    let mut model = None;
    while let Ok(message) = rx.recv() {
        match message {
            Message::Pause(ready, resume) => {
                if ready.try_send(()).is_err() || resume.recv_timeout(WAIT).is_err() {
                    break;
                }
            }
            Message::Frame(frame, bus, reply) => {
                if frame.sequence == 1 {
                    model = Some(Model {
                        advisor: Advisor::new(policy, capacity),
                        active: Active::new(),
                        highest: None,
                    });
                }
                if let Some(snapshot) = model.as_mut().and_then(|m| m.process(frame, capacity)) {
                    bus.publish(snapshot);
                    let _delivered = reply.try_send(true);
                } else {
                    model = None;
                    bus.clear();
                    let _delivered = reply.try_send(false);
                }
            }
        }
    }
}

/// Only the single producer advances the cursor. A new epoch gets a distinct bus,
/// so an old in-flight computation cannot republish into the replacement generation.
struct Actor {
    sender: SyncSender<Message>,
    done: Receiver<()>,
    thread: JoinHandle<()>,
    epoch: u64,
    latest: Option<(u64, u64)>,
    bus: Bus,
}

impl Actor {
    fn start(policy: Policy, capacity: usize) -> io::Result<Self> {
        let (sender, rx) = mpsc::sync_channel(1);
        let (stopped, done) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("purr-advisor".into())
            .spawn(move || {
                worker(rx, policy, capacity);
                let _notified = stopped.try_send(());
            })?;
        Ok(Self {
            sender,
            done,
            thread,
            epoch: 0,
            latest: None,
            bus: Bus::default(),
        })
    }

    fn submit(&mut self, frame: Frame) -> Result<Receiver<bool>, Rejected> {
        let ordered = if frame.epoch > self.epoch {
            self.epoch = frame.epoch;
            self.bus = Bus::default();
            frame.sequence == 1
        } else {
            frame.epoch == self.epoch
                && self.latest.is_some_and(|(seq, at)| {
                    seq.checked_add(1) == Some(frame.sequence)
                        && frame.now > at
                        && frame.interval.seconds == (frame.now - at) as f64
                })
        };
        // Fence all earlier frames before attempting this send, including on overload.
        self.latest = None;
        if !ordered {
            return Err(Rejected::Sequence);
        }
        let size = frame
            .pending
            .len()
            .saturating_add(frame.running.len())
            .saturating_add(frame.ended.len());
        if size > MAX_JOBS {
            return Err(Rejected::Oversize);
        }
        let cursor = (frame.sequence, frame.now);
        let (reply, receipt) = mpsc::sync_channel(1);
        self.sender
            .try_send(Message::Frame(frame, self.bus.clone(), reply))
            .map_err(|e| match e {
                TrySendError::Full(_) => Rejected::Full,
                TrySendError::Disconnected(_) => Rejected::Closed,
            })?;
        self.latest = Some(cursor);
        Ok(receipt)
    }

    fn lookup(&self, now: u64, epoch: u64, id: usize) -> Option<u32> {
        let (_, at) = self.latest?;
        if self.thread.is_finished() {
            return None;
        }
        let guard = self.bus.read();
        let snapshot = guard.as_ref().as_ref()?;
        if snapshot.at != at || epoch != self.epoch {
            return None;
        }
        snapshot.lookup(now, epoch, TTL, id)
    }

    fn stop(self) -> io::Result<()> {
        drop(self.sender);
        self.done.recv_timeout(WAIT).map_err(io::Error::other)?;
        self.thread
            .join()
            .map_err(|_| io::Error::other("advisor stopped unexpectedly"))
    }
}

// The following driver waits for receipts to measure delivery. Placement only
// needs the non-blocking submit and lookup operations above.
fn fixture(epoch: u64, sequence: u64) -> Frame {
    let now = sequence * 30;
    let job = |id| Request {
        id,
        submit: 0,
        nodes: 1,
        limit: 7200,
        signature: (id % 32) as u64,
    };
    let obs = Observation {
        elapsed: now as f64,
        load: 0.3,
        progress: Some(now as f64 / 7200.0),
        throughput: Some(0.9),
    };
    Frame {
        epoch,
        sequence,
        now,
        healthy: 64,
        pending: (2..258).map(job).collect(),
        running: vec![(job(1), obs)],
        ended: Vec::new(),
        interval: Interval {
            seconds: 30.0,
            service: 30.0,
            ..Interval::default()
        },
        slowdown: 1.8,
    }
}

fn require(valid: bool, why: &'static str) -> io::Result<()> {
    if !valid {
        return Err(io::Error::other(why));
    }
    Ok(())
}

fn submit(actor: &mut Actor, frame: Frame) -> io::Result<Receiver<bool>> {
    actor
        .submit(frame)
        .map_err(|e| io::Error::other(format!("frame rejected: {e:?}")))
}

fn delivered(receipt: Receiver<bool>) -> io::Result<()> {
    require(
        receipt.recv_timeout(WAIT).map_err(io::Error::other)?,
        "worker rejected frame",
    )
}

fn publish(actor: &mut Actor, frame: Frame) -> io::Result<()> {
    let (now, epoch) = (frame.now, frame.epoch);
    delivered(submit(actor, frame)?)?;
    require(
        actor.lookup(now, epoch, 2).is_some(),
        "missing current snapshot",
    )
}

fn saturation(actor: &mut Actor, sequence: u64) -> io::Result<u128> {
    let (ready, paused) = mpsc::sync_channel(1);
    let (resume, wait) = mpsc::sync_channel(1);
    actor
        .sender
        .try_send(Message::Pause(ready, wait))
        .map_err(|_| io::Error::other("could not pause worker"))?;
    paused.recv_timeout(WAIT).map_err(io::Error::other)?;
    let queued = submit(actor, fixture(1, sequence))?;
    require(
        actor.lookup(sequence * 30, 1, 2).is_none(),
        "pending frame reused old advice",
    )?;
    let next = fixture(1, sequence + 1);
    let started = Instant::now();
    let rejected = actor.submit(next).err();
    let advice = actor.lookup((sequence + 1) * 30, 1, 2);
    let ns = started.elapsed().as_nanos();
    require(
        rejected == Some(Rejected::Full) && advice.is_none(),
        "lost frame was not fenced",
    )?;
    resume
        .try_send(())
        .map_err(|_| io::Error::other("worker stopped"))?;
    delivered(queued)?;
    // The earlier accepted computation has now published. It must still be invisible.
    require(
        actor.lookup((sequence + 1) * 30, 1, 2).is_none(),
        "old advice resurfaced after loss",
    )?;
    Ok(ns)
}

fn report(
    out: &mut dyn Write,
    event: &str,
    ns: &mut [u128],
    available: Option<bool>,
) -> io::Result<()> {
    ns.sort_unstable();
    let available = available.map_or("", |v| if v { "true" } else { "false" });
    let n = ns.len();
    let mean = ns.iter().sum::<u128>() as f64 / n as f64;
    writeln!(
        out,
        "{event},{n},{mean:.2},{},{},{},{available}",
        ns[n.div_ceil(2) - 1],
        ns[(99 * n).div_ceil(100) - 1],
        ns[n - 1]
    )
}

pub(crate) fn run(out: &mut dyn Write, policy: Policy) -> io::Result<()> {
    writeln!(
        out,
        "event,samples,mean_ns,p50_ns,p99_ns,max_ns,advice_available"
    )?;
    let first = fixture(1, 1);
    let started = Instant::now();
    let mut actor = Actor::start(policy, 64)?;
    publish(&mut actor, first)?;
    report(
        out,
        "startup_to_publish",
        &mut [started.elapsed().as_nanos()],
        Some(true),
    )?;

    let mut enqueue = Vec::with_capacity(128);
    let mut response = Vec::with_capacity(128);
    for sequence in 2..=129 {
        let frame = fixture(1, sequence);
        let now = frame.now;
        let started = Instant::now();
        let receipt = submit(&mut actor, frame)?;
        enqueue.push(started.elapsed().as_nanos());
        delivered(receipt)?;
        require(actor.lookup(now, 1, 2).is_some(), "missing normal advice")?;
        response.push(started.elapsed().as_nanos());
    }
    // Sending and reading are different timing boundaries. Publication may
    // race the return from try_send, so that timing has no availability claim.
    report(out, "try_send", &mut enqueue, None)?;
    report(out, "submit_to_read", &mut response, Some(true))?;

    let now = 129 * 30;
    require(actor.lookup(now + TTL, 1, 2).is_some(), "early expiration")?;
    let started = Instant::now();
    require(actor.lookup(now + TTL + 1, 1, 2).is_none(), "stale lookup")?;
    report(
        out,
        "expired_lookup",
        &mut [started.elapsed().as_nanos()],
        Some(false),
    )?;
    report(
        out,
        "full_mailbox_to_fallback",
        &mut [saturation(&mut actor, 130)?],
        Some(false),
    )?;

    let next = fixture(2, 1);
    let started = Instant::now();
    publish(&mut actor, next)?;
    require(actor.lookup(30, 1, 2).is_none(), "obsolete epoch")?;
    report(
        out,
        "new_epoch_to_publish",
        &mut [started.elapsed().as_nanos()],
        Some(true),
    )?;

    let gap = fixture(2, 3);
    let started = Instant::now();
    require(
        actor.submit(gap).err() == Some(Rejected::Sequence) && actor.lookup(30, 2, 2).is_none(),
        "missing frame accepted",
    )?;
    report(
        out,
        "sequence_gap_to_fallback",
        &mut [started.elapsed().as_nanos()],
        Some(false),
    )?;

    actor.stop()?;
    let first = fixture(3, 1);
    let started = Instant::now();
    let mut actor = Actor::start(policy, 64)?;
    publish(&mut actor, first)?;
    report(
        out,
        "fresh_worker_to_publish",
        &mut [started.elapsed().as_nanos()],
        Some(true),
    )?;
    actor.stop()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mailbox_loss_fences_even_a_late_publication() -> io::Result<()> {
        let mut actor = Actor::start(Policy::GuardedEkf, 64)?;
        publish(&mut actor, fixture(1, 1))?;
        saturation(&mut actor, 2)?;
        assert_eq!(actor.submit(fixture(1, 4)).err(), Some(Rejected::Sequence));
        publish(&mut actor, fixture(2, 1))?;
        assert_eq!(actor.lookup(30, 1, 2), None);
        assert_eq!(actor.lookup(29, 2, 2), None);
        assert!(actor.lookup(30 + TTL, 2, 2).is_some());
        assert_eq!(actor.lookup(31 + TTL, 2, 2), None);
        actor.stop()
    }

    #[test]
    fn a_bad_frame_requires_a_clean_generation() -> io::Result<()> {
        let mut actor = Actor::start(Policy::GuardedEkf, 64)?;
        for epoch in 1..=6 {
            publish(&mut actor, fixture(epoch, 1))?;
            let mut bad = fixture(epoch, 2);
            match epoch {
                1 => bad.running[0].1.progress = Some(f64::NAN),
                2 => bad.interval.bursts = f64::INFINITY,
                3 => bad.pending.swap(0, 1),
                4 => bad.running[0].0.nodes = 65,
                5 => bad.running[0].1.elapsed = 30.0,
                _ => bad.pending[0].signature += 1,
            }
            assert!(
                !submit(&mut actor, bad)?
                    .recv_timeout(WAIT)
                    .map_err(io::Error::other)?
            );
            assert_eq!(actor.lookup(60, epoch, 2), None);
            assert!(
                !submit(&mut actor, fixture(epoch, 3))?
                    .recv_timeout(WAIT)
                    .map_err(io::Error::other)?
            );
        }
        actor.stop()
    }

    #[test]
    fn oversized_and_missing_frames_retire_previous_advice() -> io::Result<()> {
        let mut actor = Actor::start(Policy::GuardedEkf, 64)?;
        publish(&mut actor, fixture(1, 1))?;
        let mut huge = fixture(1, 2);
        let job = huge.pending[0];
        huge.pending.resize(MAX_JOBS + 1, job);
        assert_eq!(actor.submit(huge).err(), Some(Rejected::Oversize));
        assert_eq!(actor.lookup(30, 1, 2), None);
        publish(&mut actor, fixture(2, 1))?;
        assert_eq!(actor.submit(fixture(2, 3)).err(), Some(Rejected::Sequence));
        assert_eq!(actor.lookup(30, 2, 2), None);
        actor.stop()
    }

    #[test]
    fn completion_can_be_learned_only_once() -> io::Result<()> {
        let mut actor = Actor::start(Policy::GuardedEkf, 64)?;
        publish(&mut actor, fixture(1, 1))?;
        let mut done = fixture(1, 2);
        let job = done.running.remove(0).0;
        done.ended.push((job, Some(50)));
        publish(&mut actor, done)?;
        let receipt = submit(&mut actor, fixture(1, 3))?;
        assert!(!receipt.recv_timeout(WAIT).map_err(io::Error::other)?);
        assert_eq!(actor.lookup(90, 1, 2), None);
        actor.stop()
    }
}
