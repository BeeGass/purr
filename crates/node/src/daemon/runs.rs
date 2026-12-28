//! The runs of the node: talking to their shepherds, ending those that their shepherds do not
//! end, and concluding them.

use std::io;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use purr_core::ids::Run;
use purr_core::job::{Exit, NodeEnd};
use purr_core::msg::{CtlMsg, NodeMsg, Report};
use purr_net::Endpoint;

use super::{Daemon, Dying, HEEDLESS, log, push};
use crate::cgroup::Group;
use crate::proto::{self, FromShepherd, ToShepherd, Watching};
use crate::spool;
use crate::tenants::Word;

/// How long processes that were just killed are waited for before their run is reported.
const LINGER: Duration = Duration::from_secs(1);

/// A lost supervisor can leave one transaction. Keep the node responsive
/// to the controller, but hold both the report and the hardware gate.
pub(super) struct Recovery {
    run: Run,
    report: Report,
    worker: std::thread::JoinHandle<io::Result<()>>,
}

/// The last things a shepherd wrote to its log, for a message about its end.
pub(super) fn said(dir: &Path) -> String {
    let text = std::fs::read_to_string(dir.join(spool::LOG)).unwrap_or_default();
    let mut lines: Vec<&str> = text.lines().rev().take(3).collect();
    lines.reverse();
    if lines.is_empty() {
        String::new()
    } else {
        format!("; {}", lines.join("; "))
    }
}

/// Concludes a run whose shepherd is gone without a report. What is left of it is killed.
fn lost(run: Run, dir: &Path) -> Report {
    let note = format!("the process that watched over the job died{}", said(dir));
    let report = Report {
        run,
        end: NodeEnd::Lost,
        exit: Exit {
            code: 0,
            signal: libc::SIGKILL as u8,
        },
        note: Some(note),
        ..Report::default()
    };
    keep(dir, &report);
    report
}

/// Stores a report in its run directory.
pub(super) fn keep(dir: &Path, report: &Report) {
    let path = dir.join(spool::REPORT);
    if let Err(e) = spool::write(&path, &proto::encode_report(report)) {
        log(format!(
            "cannot save the report of job {}: {e}",
            report.run.job
        ));
    }
}

pub(super) fn unfit(dir: &Path) -> Option<String> {
    std::fs::read_to_string(dir.join(spool::UNFIT)).ok()
}

pub(super) fn stored_report(dir: &Path) -> Option<Report> {
    proto::decode_report(&std::fs::read(dir.join(spool::REPORT)).ok()?)
}

pub(super) fn watching(dir: &Path) -> Watching {
    Watching::read(&std::fs::read_to_string(dir.join(spool::SHEPHERD)).unwrap_or_default())
}

/// True if the process is still the shepherd of the run in `dir`, and not a later one that
/// was given its pid.
fn is_shepherd(pid: u32, dir: &Path) -> bool {
    let command = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    let mut words = command.split(|&b| b == 0);
    words.any(|w| w == b"shepherd") && words.any(|w| w == dir.as_os_str().as_encoded_bytes())
}

impl Daemon {
    /// Connects to the shepherd of a run.
    pub(super) fn listen_to(&mut self, run: Run, dir: &Path) -> io::Result<(u64, Endpoint)> {
        let socket = spool::socket_path(&dir.join(spool::SOCKET))?;
        let end = Endpoint::new(UnixStream::connect(&socket.path)?)?;
        let token = self.token();
        self.poller.add(&end, token, false)?;
        self.shepherds.insert(token, run);
        Ok((token, end))
    }

    /// Passes an order on to the shepherd of a run.
    pub(super) fn order(&mut self, run: Run, message: CtlMsg) {
        self.tell(run, &ToShepherd::Control(message));
    }

    fn tell(&mut self, run: Run, message: &ToShepherd) {
        let Some((token, end)) = self.runs.get_mut(&run).and_then(|r| r.shepherd.as_mut()) else {
            return;
        };
        end.queue(&message.envelope(0));
        if push(&self.poller, end, *token).is_err() {
            self.shepherd_gone(run);
        }
    }

    /// Does what the GPUs' measurements ask for.
    pub(super) fn act(&mut self, words: Vec<Word>) {
        for word in words {
            match word {
                Word::Report(report) => self.send(&NodeMsg::Gpus(Box::new(report))),
                Word::Profiles(profiles) => self.send(&NodeMsg::GpuProfiles(profiles)),
                Word::Tell(run, message) => {
                    // A shepherd that cannot be told to leave must not keep what it borrowed.
                    if message == ToShepherd::Leave
                        && let Some(record) = self.runs.get_mut(&run)
                    {
                        record.enforce.get_or_insert((Instant::now() + HEEDLESS, 0));
                        if record.facts.guest && record.facts.cooperative {
                            self.send(&NodeMsg::Reclaim(run));
                        }
                    }
                    self.tell(run, &message);
                }
            }
        }
    }

    /// Ends a run that its shepherd does not end, whatever the two can say to each other:
    /// first its processes and SIGTERM to the shepherd, later SIGKILL to the shepherd.
    pub(super) fn enforce(&mut self, run: Run) {
        let Some(record) = self.runs.get_mut(&run) else {
            return;
        };
        let watching = watching(&record.dir);
        let Some((_, tries)) = record.enforce.take() else {
            return;
        };
        if watching.ending || record.report.is_some() {
            return;
        }
        log(format!(
            "job {}: its shepherd does not end it, so the daemon does",
            run.job
        ));
        let group = watching.group.map(Group);
        if let Some(group) = &group {
            group.kill();
        }
        let grace = Duration::from_millis(u64::try_from(self.params.kill_wait.0).unwrap_or(0));
        record.enforce = Some((Instant::now() + grace + HEEDLESS, tries.saturating_add(1)));
        if is_shepherd(watching.pid, &record.dir) {
            let signal = if tries == 0 {
                libc::SIGTERM
            } else if group.is_some_and(|g| g.populated()) {
                // It reports processes that cannot die; leave that to it.
                return;
            } else {
                libc::SIGKILL
            };
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort signal to shepherd; process may already have exited
            let _ = purr_sys::process::kill(watching.pid as i32, signal);
        }
    }

    pub(super) fn shepherd_ready(&mut self, token: u64) {
        let Some(&run) = self.shepherds.get(&token) else {
            return;
        };
        let Some((_, end)) = self.runs.get_mut(&run).and_then(|r| r.shepherd.as_mut()) else {
            return;
        };
        let open = matches!(end.fill(), Ok(true));
        let mut unkillable = false;
        let mut task_failed = false;
        let mut delays = Vec::new();
        // What a newer shepherd says that we do not understand stays unread.
        let mut totals = None;
        while let Ok(Some(message)) = end.take() {
            match message {
                FromShepherd::Unkillable => unkillable = true,
                FromShepherd::TaskFailed => task_failed = true,
                FromShepherd::Delayed(symptom) => {
                    if delays.len() < 64 {
                        delays.push(symptom);
                    }
                }
                FromShepherd::Gpus(said) => totals = Some(said),
            }
        }
        if let Some(totals) = totals {
            self.tenants.totals(run, totals);
        }
        let flushed = push(&self.poller, end, token).is_ok();
        for delay in delays {
            self.send(&NodeMsg::Delayed(run, delay));
        }
        if task_failed {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=check_health already logs, records fault, and reports to controller
            let _ = self.check_health(purr_core::soak::Trigger::Failure(run));
        }
        if unkillable {
            self.send(&NodeMsg::Unkillable(run));
        }
        if !open || !flushed {
            self.shepherd_gone(run);
        }
    }

    pub(super) fn shepherd_gone(&mut self, run: Run) {
        let Some(record) = self.runs.get_mut(&run) else {
            return;
        };
        if let Some((token, end)) = record.shepherd.take() {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort poller deregister on shepherd exit
            let _ = self.poller.remove(&end);
            self.shepherds.remove(&token);
        }
        self.exiting.extend(record.process.take());
        record.enforce = None;
        match stored_report(&record.dir) {
            Some(report) => self.conclude(run, report),
            None => self.abandon(run),
        }
    }

    /// Kills what is left of a run whose shepherd is gone without a report. It is reported
    /// lost once that is done, without the daemon waiting for it.
    pub(super) fn abandon(&mut self, run: Run) {
        let Some(record) = self.runs.get(&run) else {
            return;
        };
        let group = watching(&record.dir).group.map(Group);
        if let Some(group) = &group {
            group.kill();
        }
        let until = Instant::now() + LINGER;
        self.dying.push(Dying { run, group, until });
    }

    /// Reports the abandoned runs whose processes are gone, or have been waited for enough.
    pub(super) fn bury(&mut self) {
        let now = Instant::now();
        let gone = self.dying.extract_if(.., |d| {
            d.until <= now || d.group.as_ref().is_none_or(|g| !g.populated())
        });
        for dead in gone.collect::<Vec<_>>() {
            if let Some(group) = &dead.group {
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort cgroup removal during bury
                let _ = group.remove();
            }
            if let Some(record) = self.runs.get(&dead.run) {
                // Its shepherd may have finished while an earlier daemon was being replaced.
                let report = stored_report(&record.dir);
                let report = report.unwrap_or_else(|| lost(dead.run, &record.dir));
                self.conclude(dead.run, report);
            }
        }
    }

    fn conclude(&mut self, run: Run, report: Report) {
        if let Some(record) = self.runs.get(&run).filter(|r| r.scrub) {
            let spool = self.options.spool_dir.clone();
            let node = self.options.name.clone();
            let recovery = || -> io::Result<Option<std::thread::JoinHandle<io::Result<()>>>> {
                if record.dir.join(crate::gpu_scrub::FAILED).try_exists()? {
                    return Err(io::Error::other("scrub or independent verification failed"));
                }
                if let Some(owner) = crate::gpu_scrub::pending(&spool)? {
                    if owner != run
                        || self.scrub_recovery.is_some()
                        || self.hardware_owner != Some(run)
                    {
                        return Err(io::Error::other("ambiguous owner at GPU recovery"));
                    }
                    let worker = std::thread::Builder::new()
                        .name("gpu-cleanup".into())
                        .spawn(move || crate::gpu_scrub::recover(&spool, &node, run))?;
                    return Ok(Some(worker));
                }
                Ok(None)
            };
            return match recovery() {
                Ok(Some(worker)) => {
                    self.scrub_recovery = Some(Recovery {
                        run,
                        report,
                        worker,
                    });
                }
                Ok(None) => self.publish(run, report, None),
                Err(e) => self.publish(run, report, Some(e)),
            };
        }
        self.publish(run, report, None);
    }

    pub(super) fn poll_scrub(&mut self) {
        if self
            .scrub_recovery
            .as_ref()
            .is_some_and(|r| r.worker.is_finished())
            && let Some(Recovery {
                run,
                report,
                worker,
            }) = self.scrub_recovery.take()
        {
            let result = worker
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("GPU recovery worker failed")));
            self.publish(run, report, result.err());
        }
    }

    fn publish(&mut self, run: Run, mut report: Report, failure: Option<io::Error>) {
        let Some(record) = self.runs.get_mut(&run) else {
            return;
        };
        let mut unfit = unfit(&record.dir);
        if record.scrub {
            let failed = failure.or_else(|| {
                crate::gpu_scrub::confirmed(
                    &self.options.spool_dir,
                    &record.dir,
                    run,
                    report.exit.success(),
                )
                .err()
            });
            if let Some(e) = failed {
                let why = format!("GPU quarantine pending verified clearance: {e}");
                self.hardware_fault = Some(why.clone());
                unfit = Some(why.clone());
                // Missing, legacy or inconsistent evidence must not turn
                // a completed job into a retryable launch failure.
                if report.end != NodeEnd::BadNode
                    || report.run != run
                    || !report.steps.is_empty()
                    || !crate::gpu_scrub::never_started(&record.dir, run)
                {
                    report.end = NodeEnd::CleanupFailed;
                }
                report.exit.code = 1;
                report.note = Some(why.clone());
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort UNFIT marker persistence; CleanupFailed and hardware_fault are already set
                let _ = spool::write(&record.dir.join(spool::UNFIT), why.as_bytes());
                keep(&record.dir, &report);
            }
        }
        if record.managed && self.hardware_owner == Some(run) {
            self.hardware_owner = None;
        }
        if record.managed && !record.scrub {
            let dir = &self.options.spool_dir;
            let cleanup = crate::equipment::pending(dir).and_then(|owner| {
                if owner.is_some() {
                    crate::equipment::recover(dir, run)?;
                }
                crate::equipment::clearance::confirmed(dir, run, report.end == NodeEnd::Ended)
            });
            if let Err(error) = cleanup {
                let why = format!("hardware recovery required: {error}");
                self.hardware_fault = Some(why.clone());
                unfit = Some(why.clone());
                report.end = NodeEnd::CleanupFailed;
                report.exit.code = 1;
                report.note = Some(why.clone());
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort UNFIT marker persistence; CleanupFailed and hardware_fault are already set
                let _ = spool::write(&record.dir.join(spool::UNFIT), why.as_bytes());
                keep(&record.dir, &report);
            }
        }
        if record.tenant {
            if self.tenant_owner == Some(run) {
                self.tenant_owner = None;
            }
            if let Err(e) = crate::tenant::recover(&self.options.spool_dir, run) {
                let why = format!("tenant recovery required: {e}");
                self.tenant_fault = Some(why.clone());
                report.end = NodeEnd::CleanupFailed;
                report.exit.code = 1;
                report.note = Some(why.clone());
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort UNFIT marker persistence; CleanupFailed and tenant_fault are already set
                let _ = spool::write(&record.dir.join(spool::UNFIT), why.as_bytes());
                keep(&record.dir, &report);
                unfit = Some(why);
            }
        }
        record.report = Some(report.clone());
        self.tenants.gone(run);
        // Before the report, which frees the node for the next job.
        if !report.exit.success() || report.end != NodeEnd::Ended {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=check_health already logs, records fault, and reports to controller
            let _ = self.check_health(purr_core::soak::Trigger::Failure(run));
        }
        if let Some(why) = unfit {
            self.send(&NodeMsg::Unfit(why));
        }
        self.send(&NodeMsg::Report(Box::new(report)));
        self.serve_callers();
    }

    /// The controller has the report: forget the run.
    pub(super) fn forget(&mut self, run: Run) {
        if self.runs.get(&run).is_none_or(|r| r.report.is_none()) {
            return;
        }
        let Some(record) = self.runs.remove(&run) else {
            return;
        };
        // One that a stopping daemon leaves behind is reported and confirmed again.
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort async dir cleanup; stopping daemon re-reports on restart
        let _ = self.bin.send(record.dir);
    }
}
