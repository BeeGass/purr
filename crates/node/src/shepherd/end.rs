//! How a run ends: the job is told to leave, its processes are signalled and then killed, and
//! the report is written.

use std::io;
use std::time::{Duration, Instant};

use purr_core::job::{JobState, NodeEnd, StepId};
use purr_core::msg::{Report, SignalScope};
use purr_core::spec::{JobKind, WarnSignal};

use super::{GRACE, Kill, Shepherd, log, now, span, stamp, tail};
use crate::proto::{self, FromShepherd};
use crate::{procfs, spool};

impl Shepherd {
    fn kill_after(&self, grace: Duration) -> Kill {
        let again = Instant::now() + grace;
        Kill {
            again,
            give_up: again + span(self.order.params.unkillable_after),
        }
    }

    pub(super) fn grace(&self) -> Kill {
        self.kill_after(span(self.order.params.kill_wait).max(GRACE))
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
            let _ = purr_sys::process::kill(*pid as i32, libc::SIGKILL);
        }
        for serial in std::mem::take(&mut self.queue) {
            self.refuse_step(serial, "Job/step already completing or completed");
        }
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
        let mut usage = self.used;
        if let Some(group) = &self.group {
            (usage.user_us, usage.sys_us) = group.cpu_us();
            usage.mem_peak_kb = group.peak_kb();
        }
        let io = procfs::io_bytes(std::process::id());
        usage.read_bytes = io.0.saturating_sub(self.io_before.0);
        usage.write_bytes = io.1.saturating_sub(self.io_before.1);
        usage.gpu_us = self.measured.gpu_us;
        usage.gpu_mem_mb = self.measured.peak_mb;
        usage.gpu_slowed_us = self.measured.slowed_us;
        usage.gpu_mhz = self.measured.mhz();
        // With it goes what a throwaway job wrote, before its cgroup, which it is charged to.
        self.view = None;
        // Read now that no process of the job is left to write, and before the epilog, which
        // may clear files away.
        let want = self.info.spec.tail;
        let tail = self.output.take().and_then(|file| {
            let read = tail::read(file, want);
            read.inspect_err(|e| log(format!("cannot read the end of the output: {e}")))
                .ok()
        });
        // Kept in the spool: the daemon may be away just now.
        if !self.run_epilog()
            && let Err(e) = spool::write(&self.dir.join(spool::UNFIT), b"Epilog error")
        {
            log(format!("cannot note that the epilog failed: {e}"));
        }
        if let Some(group) = &self.group
            && let Err(e) = group.remove()
        {
            log(format!("cannot remove {}: {e}", group.0.display()));
        }
        self.records.sort_by_key(|r| r.id);
        let report = Report {
            run: self.info.run,
            end: self.end,
            exit: self.exit,
            note: self.note.clone(),
            usage,
            steps: std::mem::take(&mut self.records),
            tail,
        };
        let path = self.dir.join(spool::REPORT);
        let report = proto::encode_report(&report);
        // A run without a report counts as lost, and a job that counts as lost may be run
        // again, over what it has done. So room on the disk is waited for.
        let mut said = false;
        while let Err(e) = spool::write(&path, &report) {
            if !std::mem::replace(&mut said, true) {
                log(format!("cannot write the report: {e}"));
            }
            let full = [io::ErrorKind::StorageFull, io::ErrorKind::QuotaExceeded];
            if !full.contains(&e.kind()) {
                break;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        // Closing the connection tells the daemon to read the report.
        if let Some((token, end)) = self.daemon.take() {
            self.watcher.remove(token, &end);
        }
        self.flush_clients();
    }
}
