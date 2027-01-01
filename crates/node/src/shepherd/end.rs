//! How a run ends: the job is told to leave, its processes are signalled and then killed, and
//! the report is written.

use std::io;
use std::time::{Duration, Instant};

use purr_core::job::{JobState, NodeEnd, StepId};
use purr_core::msg::{Report, SignalScope};
use purr_core::outcome;
use purr_core::spec::{JobKind, WarnSignal};

use super::{GRACE, Kill, Shepherd, log, now, span, stamp, tail};
use crate::proto::{self, FromShepherd};
use crate::{procfs, spool};

impl Shepherd {
    pub(super) fn quarantine_gpu(&self, reason: &str) {
        let marker = if !self.ready && self.info.alloc.nodes.len() == 1 && self.steps.is_empty() {
            crate::gpu_scrub::admission_failure(self.info.run)
        } else {
            "cleanup".to_owned()
        };
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort GPU failure marker write; missing evidence also fences node
        let _ = spool::write(&self.dir.join(crate::gpu_scrub::FAILED), marker.as_bytes());
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort UNFIT marker write; missing evidence also fences node
        let _ = spool::write(&self.dir.join(spool::UNFIT), reason.as_bytes());
    }

    fn kill_after(&self, grace: Duration) -> Kill {
        let again = Instant::now() + grace;
        Kill {
            again,
            give_up: again + span(self.order.params.unkillable_after),
        }
    }

    pub(super) fn grace(&self) -> Kill {
        self.kill_after(effective_grace(
            span(self.order.params.kill_wait),
            self.order.params.shepherd_grace_floor,
        ))
    }

    /// The notice Slurm writes into the output of what it ends.
    pub(super) fn notice(&self, step: StepId, why: &str) -> String {
        let job = self.info.run.job;
        let what = match step {
            StepId::Batch => format!("JOB {job}"),
            StepId::Num(n) => format!("STEP {job}.{n}"),
        };
        let node = &self.info.peers[self.rank].name;
        let at = stamp(now());
        format!("slurmstepd: error: *** {what} ON {node} CANCELLED AT {at} {why} ***\n")
    }

    /// Ends everything that runs here.
    pub(super) fn end_job(&mut self, why: Option<&str>) {
        self.end_with(why, self.grace(), None, JobState::Cancelled);
    }

    /// True if the batch script, or the tasks of `srun`, which speak for the job, are over.
    pub(super) fn job_step_over(&self) -> bool {
        let job_step = match self.info.spec.kind {
            JobKind::Batch => StepId::Batch,
            JobKind::Run => StepId::Num(0),
            JobKind::Alloc => return false,
        };
        self.records.iter().any(|r| r.id == job_step)
            || self
                .steps
                .values()
                .any(|s| s.plan.id == job_step && s.all_exited())
    }

    /// Tells a guest to make room, with the signal it asked for or SIGTERM, and kills it after
    /// the grace time of its partition. `here`: this node decided it, not the controller.
    pub(super) fn leave(&mut self, here: bool) {
        // What has ended by itself keeps its result, even if we have not heard of it yet.
        self.collect();
        if self.ending.is_some() {
            return;
        }
        // The script tells how a batch job ended. Other nodes of it only speak if they sent it
        // away themselves.
        let speaks = here || self.info.spec.kind != JobKind::Batch || self.rank == 0;
        if speaks && self.end == NodeEnd::Ended && !self.job_step_over() {
            self.end = NodeEnd::Yielded;
        }
        let kill = self.kill_after(span(self.info.sharing.grace));
        let warn = self.info.spec.warn;
        self.end_with(Some("DUE TO PREEMPTION"), kill, warn, JobState::Preempted);
    }

    fn end_with(
        &mut self,
        why: Option<&str>,
        kill: Kill,
        warn: Option<WarnSignal>,
        cause: JobState,
    ) {
        if self.ending.is_some() {
            return;
        }
        self.ending = Some(kill);
        if let Some(lease) = &mut self.tenant
            && let Err(e) = lease.revoke()
        {
            log(format!("tenant revocation failed: {e}"));
            self.kill_job();
        }
        self.note_watching();
        self.attach_by = None;
        self.ready = true;
        // Slurm kills a suspended job outright; anything else needs to run to take its leave.
        if self.suspended {
            self.kill_job();
        }
        (self.suspended, self.paused) = (false, false);
        self.stop_or_go();
        if let Some((pid, ..)) = &self.prolog {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort kill of running prolog during shutdown
            let _ = purr_sys::process::kill(*pid as i32, libc::SIGKILL);
        }
        let held = self.steps.iter().filter(|(_, s)| s.unstarted());
        let held: Vec<u32> = held.map(|(serial, _)| *serial).collect();
        for serial in std::mem::take(&mut self.queue).into_iter().chain(held) {
            self.refuse_step(serial, "Job/step already completing or completed");
        }
        self.stop_transfers();
        let serials: Vec<u32> = self.running_steps().map(|(s, _)| *s).collect();
        for serial in serials {
            let Some(id) = self.steps.get(&serial).map(|s| s.plan.id) else {
                continue;
            };
            if let Some(why) = why {
                let text = self.notice(id, why);
                self.tell(serial, &text);
            }
            self.stop_step_with(serial, cause, kill, warn);
        }
        for (message, fds) in std::mem::take(&mut self.early) {
            self.client_arrived(message, fds);
        }
    }

    pub(super) fn time_limit(&mut self) {
        if self.end == NodeEnd::Ended {
            self.end = NodeEnd::TimeLimit;
        }
        self.end_job(Some("DUE TO TIME LIMIT"));
    }

    /// Sends the signal of `--signal`.
    pub(super) fn warn(&mut self) {
        self.warned = true;
        let Some(warn) = self.info.spec.warn else {
            return;
        };
        if warn.batch_only {
            self.signal_script(libc::SIGCONT);
            self.signal_script(warn.signal);
        } else {
            self.signal(libc::SIGCONT, SignalScope::Steps);
            self.signal(warn.signal, SignalScope::Steps);
        }
    }

    pub(super) fn signal_job(&self, signal: i32) {
        match &self.group {
            Some(group) => group.signal(signal),
            None => {
                for pid in procfs::descendants(std::process::id()) {
                    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort signal to descendant; process may already have exited
                    let _ = purr_sys::process::kill(pid as i32, signal);
                }
            }
        }
    }

    pub(super) fn kill_job(&self) {
        match &self.group {
            Some(group) => group.kill(),
            None => self.signal_job(libc::SIGKILL),
        }
    }

    /// True while any process of the job is left.
    fn job_alive(&self) -> bool {
        match &self.group {
            Some(group) => group.populated(),
            // Whatever has lost its parent has become a child of the shepherd.
            None => purr_sys::process::exited_child().is_ok(),
        }
    }

    pub(super) fn give_up(&mut self) {
        if !self.unkillable {
            self.unkillable = true;
            log("processes survive SIGKILL");
            self.tell_daemon(FromShepherd::Unkillable);
        }
    }

    /// Clears away what is left, reports and waits for the clients to take their output.
    pub(super) fn finish(&mut self) {
        let give_up = self.ending.map_or_else(Instant::now, |k| k.give_up);
        loop {
            self.collect();
            if !self.job_alive() {
                break;
            }
            self.kill_job();
            if Instant::now() >= give_up {
                self.give_up();
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        self.collect();
        self.discard_sent();
        // The job cgroup is empty. Closing the authenticated stream
        // relinquishes the broker's reservation for this attempt.
        self.gpu_lease = None;
        let mut usage = self.used;
        usage.measurements.get_or_insert_default();
        if let Some(group) = &self.group {
            group.finish_usage(&mut usage);
        }
        let io = procfs::io_bytes(std::process::id());
        usage.read_bytes = io.0.saturating_sub(self.io_before.0);
        usage.write_bytes = io.1.saturating_sub(self.io_before.1);
        if let Some(start_snap) = self.rapl_start.take()
            && let Some(end_snap) = crate::energy::RaplSnapshot::capture()
        {
            let (alloc_cpus, node_cpus) = self.energy_cpu_share();
            if let Some(delta) = start_snap.delta_energy(&end_snap, alloc_cpus, node_cpus) {
                self.measured.add_energy(delta);
            }
        }
        self.measured.save(&mut usage);
        // With it goes what a throwaway job wrote, before its cgroup, which it is charged to.
        self.view = None;
        if let Some(lease) = self.tenant.take()
            && let Err(e) = lease.release()
        {
            let why = format!("tenant cleanup failed: {e}");
            log(&why);
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort UNFIT marker write; CleanupFailed is already logged and recorded
            let _ = spool::write(&self.dir.join(spool::UNFIT), why.as_bytes());
            self.end = NodeEnd::CleanupFailed;
            self.exit.code = 1;
            self.note = Some(super::shorten(why));
        }
        // Read now that no process of the job is left to write, and before the epilog, which
        // may clear files away.
        let want = self.info.spec.tail;
        let tail = self.output.take().and_then(|file| {
            let read = tail::read(file, want);
            read.inspect_err(|e| log(format!("cannot read the end of the output: {e}")))
                .ok()
        });
        let found = self.found();
        self.phases.end_prolog(false);
        let epilog = self.phases.mark();
        let mut failed = false;
        if !self.order.params.plugins.is_empty()
            && let Err(why) =
                self.site_hooks(purr_core::plugin::Hook::JobEnd, None, Some(self.exit))
        {
            log(&why);
            failed = true;
        }
        if self.ready
            && let Err(why) = self.spank_end_job()
        {
            log(&why);
            self.note
                .get_or_insert_with(|| super::shorten(why.to_string()));
            failed = true;
        }
        // Kept in the spool: the daemon may be away just now.
        let completed = self.run_epilog() && !failed;
        if !self.order.params.epilog.is_empty() || !self.order.params.plugins.is_empty() {
            self.phases
                .complete(epilog, purr_core::trace::Kind::Epilog, None, completed);
        }
        if !completed && let Err(e) = spool::write(&self.dir.join(spool::UNFIT), b"Epilog error") {
            log(format!("cannot note that the epilog failed: {e}"));
        }
        if let Some(claim) = self.equipment.take()
            && let Err(e) = claim.release()
        {
            let why = format!("hardware restoration failed: {e}");
            log(&why);
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort UNFIT marker write; CleanupFailed is already logged and recorded
            let _ = spool::write(&self.dir.join(spool::UNFIT), why.as_bytes());
            self.end = NodeEnd::CleanupFailed;
            self.exit.code = 1;
            self.note = Some(super::shorten(why));
        }
        if let Some(claim) = self.scrub.take()
            && let Err(e) = claim.release()
        {
            let why = format!("GPU cleanup failed: {e}");
            self.quarantine_gpu(&why);
            self.end = NodeEnd::CleanupFailed;
            self.exit.code = 1;
            self.note = Some(super::shorten(why));
        }
        if let Some(group) = &self.group
            && let Err(e) = group.remove()
        {
            log(format!("cannot remove {}: {e}", group.0.display()));
        }
        self.records.sort_by_key(|r| r.id);
        let report = Report {
            run: self.info.run,
            trace: self.phases.take(),
            end: self.end,
            exit: self.exit,
            note: outcome::attach(self.note.clone(), &found),
            usage,
            steps: std::mem::take(&mut self.records),
            tail,
        };
        let report = proto::encode_report(&report);
        // A lost completion can cause another execution over the first job's side effects.
        // Retry storage errors until both directory entries are durable. A refused
        // path before publication instead follows the daemon's lost-run handling.
        write_report_with(
            &self.dir,
            || spool::report(&self.dir, &report),
            || std::thread::sleep(Duration::from_secs(1)),
            |e| log(format!("cannot write the report: {e}")),
        );
        // Closing the connection tells the daemon to read the report.
        if let Some((token, end)) = self.daemon.take() {
            self.watcher.remove(token, &end);
        }
        self.flush_clients();
    }
}

fn effective_grace(kill_wait: Duration, floor: Option<purr_core::time::Span>) -> Duration {
    let min_grace = floor.map_or(GRACE, span);
    kill_wait.max(min_grace)
}

fn write_report_with(
    dir: &std::path::Path,
    mut write: impl FnMut() -> io::Result<()>,
    mut wait: impl FnMut(),
    mut on_first_error: impl FnMut(&io::Error),
) {
    let mut said = false;
    while let Err(e) = write() {
        if !std::mem::replace(&mut said, true) {
            on_first_error(&e);
        }
        // O_NOFOLLOW rejected the temporary file. Do not wait forever or
        // replace it. After rename, even a failed directory sync must retry.
        if e.raw_os_error() == Some(libc::ELOOP)
            && matches!(dir.join(spool::REPORT).try_exists(), Ok(false))
        {
            return;
        }
        wait();
    }
}

#[cfg(test)]
mod tests {
    use super::{effective_grace, spool, write_report_with};
    use purr_core::time::Span;
    use std::io;
    use std::time::Duration;

    #[test]
    fn shepherd_grace_floor_defaults_to_5s_and_respects_override() {
        assert_eq!(
            effective_grace(Duration::from_secs(1), None),
            Duration::from_secs(5)
        );
        assert_eq!(
            effective_grace(Duration::from_secs(10), None),
            Duration::from_secs(10)
        );
        assert_eq!(
            effective_grace(Duration::from_millis(100), Some(Span(250))),
            Duration::from_millis(250)
        );
        assert_eq!(
            effective_grace(Duration::from_secs(2), Some(Span(250))),
            Duration::from_secs(2)
        );
        assert_eq!(
            effective_grace(Duration::from_millis(0), Some(Span(0))),
            Duration::from_millis(0)
        );
    }

    #[test]
    fn write_report_waits_for_space_and_retries_io_failures_before_notifying() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut attempts = 0_usize;
        let mut waits = 0_usize;
        let mut logs = 0_usize;
        write_report_with(
            dir.path(),
            || {
                attempts += 1;
                match attempts {
                    1 => Err(io::Error::from(io::ErrorKind::StorageFull)),
                    2 => Err(io::Error::from(io::ErrorKind::QuotaExceeded)),
                    3 => Err(io::Error::from_raw_os_error(libc::EIO)),
                    4 => {
                        std::fs::write(dir.path().join(spool::REPORT), b"published")?;
                        Err(io::Error::from_raw_os_error(libc::ELOOP))
                    }
                    _ => Ok(()),
                }
            },
            || waits += 1,
            |_| logs += 1,
        );
        assert_eq!((attempts, waits, logs), (5, 4, 1));
        Ok(())
    }

    #[test]
    fn a_refused_temporary_report_never_waits_for_space() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut attempts = 0;
        let mut waits = 0;
        let mut logs = 0;
        write_report_with(
            dir.path(),
            || {
                attempts += 1;
                if attempts == 1 {
                    return Err(io::Error::from_raw_os_error(libc::ELOOP));
                }
                Ok(())
            },
            || waits += 1,
            |_| logs += 1,
        );
        assert_eq!((attempts, waits, logs), (1, 0, 1));
        Ok(())
    }
}
