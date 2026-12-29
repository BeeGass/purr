//! Taking a process into the job, for somebody who has logged in to one of its nodes: what it
//! does from then on has what the job has, no more, and ends with the job.

use purr_core::msg::ErrorCode;
use purr_core::step::FromStep;
use rustix::process::Pid;
use rustix::thread::CpuSet;

use super::Shepherd;
use super::client::Client;

impl Shepherd {
    /// Answers [`purr_core::step::Knock::Adopt`].
    pub(super) fn adopt(&mut self, mut client: Client, pid: u32) {
        match self.take_in(pid) {
            Ok(()) => {
                client.end.queue(&FromStep::Adopted);
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort flush of Adopted reply before removing watcher
                let _ = client.end.flush();
                self.watcher.remove(client.token, &client.end);
            }
            Err(why) => self.turn_away(client, &why),
        }
    }

    fn take_in(&mut self, pid: u32) -> Result<(), String> {
        // 0 would be this process itself, and ending the job must not end it.
        if pid < 2 {
            return Err(format!("process {pid} cannot be taken into a job"));
        }
        if self.ending.is_some() {
            return Err(ErrorCode::AlreadyDone.text().to_owned());
        }
        // A login that went into a frozen group would hang there.
        if self.suspended || self.paused {
            return Err("the job is suspended".to_owned());
        }
        let Some(group) = &self.group else {
            return Err("jobs have no cgroups on this node".to_owned());
        };
        // Beside the steps, under the limits of the job. It goes when the job does.
        let taken = group
            .child("extern")
            .and_then(|g| g.set("cgroup.procs", &pid.to_string()));
        taken.map_err(|e| format!("cannot take process {pid} into the job: {e}"))?;
        let pid = i32::try_from(pid).ok().and_then(Pid::from_raw);
        // Where no cpuset holds the job to its cores, the affinity does.
        if !self.affinity.is_empty() {
            let mut cpus = CpuSet::new();
            for &cpu in self.affinity.iter().filter(|c| **c < CpuSet::MAX_CPU) {
                cpus.set(cpu);
            }
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort CPU affinity on adopted external process; cgroup is already applied
            let _ = rustix::thread::sched_setaffinity(pid, &cpus);
        }
        if let Some(nice) = self.niceness {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort niceness adjustment on adopted external process
            let _ = rustix::process::setpriority_process(pid, nice);
        }
        Ok(())
    }
}
