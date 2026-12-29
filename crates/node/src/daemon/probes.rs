//! Native health samples and bounded synthetic work. Keep the daemon's poller
//! responsive during memory scans and CPU stress. A superseded worker must
//! retire before a new stage can start, and its answers are discarded.

use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use purr_core::msg::NodeMsg;
use purr_core::soak::{
    Evidence, Fault, Policy, Probe, Reply, Sample, Stage, Trigger, contribution, expected,
};
use purr_core::time::Span;

use super::{Daemon, log};
use crate::hardware;

const POLL: Duration = Duration::from_millis(20);

/// Only small numeric values from ordinary files (including sysfs) are accepted.
fn value(path: &str) -> Option<i32> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut s = String::new();
    file.take(33).read_to_string(&mut s).ok()?;
    if s.len() > 32 {
        return None;
    }
    s.trim().parse().ok()
}

fn sample(policy: &Policy) -> Result<Sample, Fault> {
    if !policy.valid() {
        return Err(Fault::Policy);
    }
    let link = format!("/sys/class/net/{}/carrier", policy.fabric);
    let values = Sample {
        milli_c: value(&policy.sensor).ok_or(Fault::Sensor)?,
        free_mib: hardware::meminfo("MemAvailable"),
        carrier: value(&link) == Some(1),
    };
    policy.assess(values)?;
    Ok(values)
}

fn memory(mib: u32, stop: &AtomicBool) -> Result<Evidence, Fault> {
    let words = usize::try_from(mib)
        .ok()
        .and_then(|m| m.checked_shl(17))
        .ok_or(Fault::Memory)?;
    let mut ram = Vec::new();
    ram.try_reserve_exact(words).map_err(|_| Fault::Memory)?;
    ram.resize(words, 0_u64);
    for pattern in [0x5555_5555_5555_5555, 0xaaaa_aaaa_aaaa_aaaa] {
        for (index, word) in ram.iter_mut().enumerate() {
            *word = pattern ^ index as u64;
        }
        // Keep actual memory traffic even with whole-program optimization.
        let ram = std::hint::black_box(&ram);
        for (index, word) in ram.iter().enumerate() {
            if *word != pattern ^ index as u64 {
                return Err(Fault::Memory);
            }
        }
        if stop.load(Ordering::Relaxed) {
            return Err(Fault::Busy);
        }
    }
    Ok(Evidence::Memory(mib))
}

fn thermal(policy: &Policy, stop: &AtomicBool) -> Result<Evidence, Fault> {
    let start = Instant::now();
    let mut peak = sample(policy)?.milli_c;
    let mut x = std::hint::black_box(17_u64);
    let heat = Duration::from_millis(policy.heat.0 as u64);
    while start.elapsed() < heat {
        if stop.load(Ordering::Relaxed) {
            return Err(Fault::Busy);
        }
        let slice = Instant::now();
        while slice.elapsed() < POLL {
            for _ in 0..4096 {
                x = x.rotate_left(19).wrapping_mul(0x9e37_79b1).wrapping_add(7);
            }
            std::hint::black_box(x);
        }
        peak = peak.max(sample(policy)?.milli_c);
    }
    Ok(Evidence::Thermal(
        peak,
        Span(start.elapsed().as_millis() as i64),
    ))
}

fn perform(policy: &Policy, order: Probe, stop: &AtomicBool) -> Result<(Sample, Evidence), Fault> {
    let start = Instant::now();
    let first = sample(policy)?;
    if order.rank >= policy.peers {
        return Err(Fault::Policy);
    }
    let evidence = match order.stage {
        Stage::Memory => {
            if first.free_mib.saturating_sub(u64::from(policy.memory_mib)) < policy.free_mib {
                return Err(Fault::MemoryLow(first.free_mib));
            }
            memory(policy.memory_mib, stop)?
        }
        Stage::Reduce => Evidence::Reduced(contribution(order.rank)),
        Stage::Broadcast(lanes) if lanes == expected(policy.peers) => Evidence::Verified,
        Stage::Broadcast(_) => return Err(Fault::Collective),
        Stage::Thermal => thermal(policy, stop)?,
    };
    let last = sample(policy)?;
    if start.elapsed() >= Duration::from_millis(policy.timeout.0 as u64) {
        return Err(Fault::Timeout);
    }
    Ok((last, evidence))
}

struct Worker {
    stop: Arc<AtomicBool>,
    ticket: u64,
    handle: JoinHandle<Result<(Sample, Evidence), Fault>>,
}

#[derive(Default)]
pub(super) struct Probes {
    due: Option<Instant>,
    worker: Option<Worker>,
    pending: Option<Probe>,
    failed: Option<Fault>,
}

impl Probes {
    pub(super) fn abort(&mut self, ticket: u64) {
        if self.pending.is_some_and(|p| p.ticket == ticket) {
            self.pending = None;
        }
        if let Some(worker) = &self.worker
            && worker.ticket == ticket
        {
            worker.stop.store(true, Ordering::Relaxed);
        }
    }

    pub(super) fn cancel(&mut self) {
        self.due = None;
        self.pending = None;
        if let Some(worker) = &self.worker {
            worker.stop.store(true, Ordering::Relaxed);
        }
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        if self.worker.is_some() || self.pending.is_some() {
            Some(Instant::now() + POLL)
        } else {
            self.due
        }
    }
}

impl Daemon {
    pub(super) fn start_checks(&mut self) {
        self.probes.cancel();
        if let Some(policy) = self.params.soak.as_deref().filter(|p| p.valid()) {
            self.probes.due =
                Some(Instant::now() + Duration::from_millis(policy.interval.0 as u64));
        }
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=check_health already logs, records fault, and reports to controller
        let _ = self.check_health(Trigger::Registration);
    }

    pub(super) fn check_health(&mut self, trigger: Trigger) -> Result<(), Fault> {
        let Some(policy) = self.params.soak.as_deref() else {
            return Ok(());
        };
        let mut result = sample(policy);
        if matches!(trigger, Trigger::Launch(_)) {
            if let Some(fault) = self.probes.failed {
                result = Err(fault);
            } else if self.probes.worker.is_some() || self.probes.pending.is_some() {
                result = Err(Fault::Busy);
            }
        }
        if let Err(fault) = result {
            self.probes.failed = Some(fault);
            log(format!("health {trigger:?} failed: {fault:?}"));
        }
        self.send(&NodeMsg::Health(trigger, result));
        result.map(|_| ())
    }

    pub(super) fn probe(&mut self, order: Probe) {
        if let Some(worker) = &self.probes.worker {
            worker.stop.store(true, Ordering::Relaxed);
        }
        self.probes.pending = Some(order);
        self.poll_probes(Instant::now());
    }

    fn reply_probe(&mut self, ticket: u64, result: Result<(Sample, Evidence), Fault>) {
        if let Err(fault) = result {
            self.probes.failed = Some(fault);
        }
        self.send(&NodeMsg::Probe(Reply { ticket, result }));
    }

    pub(super) fn poll_probes(&mut self, now: Instant) {
        if self.probes.due.is_some_and(|due| now >= due)
            && let Some(policy) = self.params.soak.as_deref()
        {
            self.probes.due = Some(now + Duration::from_millis(policy.interval.0 as u64));
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=check_health already logs, records fault, and reports to controller
            let _ = self.check_health(Trigger::Periodic);
        }
        if self
            .probes
            .worker
            .as_ref()
            .is_some_and(|w| !w.handle.is_finished())
        {
            return;
        }
        if let Some(worker) = self.probes.worker.take() {
            let result = worker.handle.join().unwrap_or(Err(Fault::Busy));
            if !worker.stop.load(Ordering::Relaxed) && self.welcomed {
                self.reply_probe(worker.ticket, result);
            }
        }
        let Some(order) = self.probes.pending.take() else {
            return;
        };
        let Some(policy) = self.params.soak.clone().filter(|p| p.valid()) else {
            return self.reply_probe(order.ticket, Err(Fault::Policy));
        };
        if !self.welcomed || self.runs.values().any(|r| r.report.is_none()) {
            return self.reply_probe(order.ticket, Err(Fault::Busy));
        }
        if matches!(order.stage, Stage::Memory) {
            self.probes.failed = None;
        }
        if let Some(fault) = self.probes.failed {
            return self.reply_probe(order.ticket, Err(fault));
        }
        let stop = Arc::new(AtomicBool::new(false));
        let cancel = Arc::clone(&stop);
        let work = move || perform(&policy, order, &cancel);
        match std::thread::Builder::new().name("soak".into()).spawn(work) {
            Ok(handle) => {
                self.probes.worker = Some(Worker {
                    stop,
                    ticket: order.ticket,
                    handle,
                });
            }
            Err(_) => self.reply_probe(order.ticket, Err(Fault::Busy)),
        }
    }
}
