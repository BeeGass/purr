//! Clients that have connected and are not yet with their run: how many may wait, for how
//! long, and where they are passed on to.

use std::os::fd::OwnedFd;
use std::time::Instant;

use purr_core::ids::{JobId, Run};
use purr_core::job::NodeEnd;
use purr_core::msg::Report;
use purr_core::spec::Cred;
use purr_core::step::{FromStep, Knock, RunUsage};

use super::runs::watching;
use super::{Caller, Daemon, log, push};
use crate::cgroup::Group;
use crate::proto::ToShepherd;

/// Most connections that have not been passed on yet, which bounds all but root.
const CALLERS: usize = 256;
/// Most of those from one user, so that others still get through.
const CALLERS_OF_ONE: usize = 64;
/// How far a client may be ahead of being passed on. More waits in its socket.
const AHEAD: usize = 1 << 20;
/// Far more than any command and environment a client could ask to have run.
const LONGEST_KNOCK: usize = 8 << 20;

impl Daemon {
    pub(super) fn accept(&mut self) {
        loop {
            match self.listener.accept() {
                Ok(Some(end)) => {
                    let uid = end.cred().uid;
                    let theirs = self.callers.values().filter(|c| c.end.cred().uid == uid);
                    // Root is let in however many wait: a login waits for its answer.
                    let full = self.callers.len() >= CALLERS || theirs.count() >= CALLERS_OF_ONE;
                    if uid != 0 && full {
                        continue;
                    }
                    let token = self.token();
                    if self.poller.add(&end, token, false).is_ok() {
                        let caller = Caller {
                            end,
                            knock: None,
                            since: Instant::now(),
                        };
                        self.callers.insert(token, caller);
                    }
                }
                Ok(None) => return,
                Err(e) => return log(format!("cannot accept a client: {e}")),
            }
        }
    }

    pub(super) fn caller_ready(&mut self, token: u64) {
        let Some(caller) = self.callers.get_mut(&token) else {
            return;
        };
        let open = matches!(caller.end.fill(), Ok(true));
        if caller.knock.is_none() {
            match caller.end.take::<Knock>() {
                Ok(Some(knock)) => {
                    caller.knock = Some(knock);
                    caller.since = Instant::now();
                }
                Ok(None) if caller.end.buffered() <= LONGEST_KNOCK => {}
                Ok(None) | Err(_) => return self.drop_caller(token),
            }
        }
        self.route(token);
        if !open {
            self.drop_caller(token);
        } else if let Some(caller) = self.callers.get(&token)
            && caller.knock.is_some()
            && caller.end.buffered() > AHEAD
        {
            // The shepherd that takes the connection over reads the rest.
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort poller deregister before shepherd handover
            let _ = self.poller.remove(&caller.end);
        }
    }

    fn drop_caller(&mut self, token: u64) {
        if let Some(caller) = self.callers.remove(&token) {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort poller deregister when dropping caller
            let _ = self.poller.remove(&caller.end);
        }
    }

    pub(super) fn refuse(&mut self, token: u64, why: &str) {
        self.answer(token, &FromStep::Refused(why.to_owned()));
    }

    /// Says the last thing to a caller and lets it go.
    pub(super) fn answer(&mut self, token: u64, message: &FromStep) {
        if let Some(mut caller) = self.callers.remove(&token) {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort poller deregister on final reply
            let _ = self.poller.remove(&caller.end);
            caller.end.queue(message);
            // A short message on a quiet socket; a client that does not take it loses it.
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort flush of final reply to disconnecting caller
            let _ = caller.end.flush();
        }
    }

    pub(super) fn latest_run(&self, job: JobId) -> Option<Run> {
        let all = Run { job, attempt: 0 }..=Run {
            job,
            attempt: u32::MAX,
        };
        self.runs.range(all).next_back().map(|(run, _)| *run)
    }

    /// The run a knock is about, if this node knows its job.
    fn run_of(&self, knock: &Knock) -> Option<Run> {
        match knock {
            Knock::Attach(run)
            | Knock::AttachWith(run, _)
            | Knock::X11Attach(run, _, _)
            | Knock::Ready(run)
            | Knock::Processes(run)
            | Knock::Notify(run, _)
            | Knock::Layer { run, .. } => Some(*run),
            Knock::Join(part)
            | Knock::JoinWith(part, _)
            | Knock::HcaJoin(part, _)
            | Knock::OciJoin(part, _, _)
            | Knock::X11Join(part, _, _) => Some(part.run),
            Knock::Step(request)
            | Knock::StepWith(request, _)
            | Knock::HcaStep(request, _)
            | Knock::OciStep(request, _, _)
            | Knock::X11Step(request, _, _) => self.latest_run(request.job),
            Knock::RankSlots(run, _) => self.latest_run(run.job),
            Knock::RankShell(_, _, slot)
            | Knock::JoinRankShell(_, _, slot)
            | Knock::DebugPin(slot)
            | Knock::DebugRank(_, _, slot, _)
            | Knock::JoinDebugRank(_, _, slot, _) => self.latest_run(slot.run.job),
            Knock::StepUsage { job, .. }
            | Knock::MeasuredSteps(job)
            | Knock::Watch { job, .. }
            | Knock::Adopt { job, .. } => self.latest_run(*job),
            Knock::File(file) => self.latest_run(file.job),
            Knock::FileRelay(relay) => self.latest_run(relay.spec.job),
            // The daemon answers these itself.
            Knock::Usage
            | Knock::Residents(_)
            | Knock::Holder { .. }
            | Knock::Material(..)
            | Knock::CancelRelay(..) => None,
        }
    }

    /// Passes a client on, if the run it wants is here. Otherwise it waits.
    fn route(&mut self, token: u64) {
        if self.login(token) {
            return;
        }
        let Some(caller) = self.callers.get(&token) else {
            return;
        };
        let Some(knock) = &caller.knock else {
            return;
        };
        if matches!(
            knock,
            Knock::DebugPin(..) | Knock::DebugRank(..) | Knock::JoinDebugRank(..)
        ) && caller.end.is_guest()
        {
            return self.refuse(token, "guest sessions cannot debug a rank");
        }
        if matches!(knock, Knock::OciStep(..) | Knock::OciJoin(..))
            && (self.params.oci_runtime.is_none()
                || !self.params.constrain_cores
                || !self.params.constrain_ram)
        {
            return self.refuse(token, "OCI execution disabled on this node");
        }
        if matches!(knock, Knock::Material(..) | Knock::CancelRelay(..)) {
            let local = caller.end.cred().uid;
            if (local != 0 && local != self.uid) || caller.end.is_guest() {
                return self.refuse(token, "untrusted relay");
            }
            if matches!(knock, Knock::CancelRelay(..)) && !caller.end.is_vouched() {
                return self.refuse(token, "cancellation relays require the cluster tunnel");
            }
            if let Some(mut caller) = self.callers.remove(&token) {
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort poller deregister on relay message
                let _ = self.poller.remove(&caller.end);
                match caller.knock.take() {
                    Some(Knock::Material(run, bytes)) => self.accept_material(run, &bytes),
                    Some(Knock::CancelRelay(run, opening)) => {
                        self.cancel_relay(run, opening, false);
                    }
                    _ => {}
                }
            }
            return;
        }
        if matches!(knock, Knock::Usage) {
            return self.usage(token);
        }
        let Some(run) = self.run_of(knock) else {
            return;
        };
        let Some(record) = self.runs.get(&run) else {
            return;
        };
        let cred = caller.end.cred();
        if cred.uid != record.facts.owner && cred.uid != 0 {
            return self.refuse(token, "Access/permission denied");
        }
        match &record.report {
            None => self.hand_over(token, run),
            // It never ran here, and the client should hear why.
            Some(Report {
                end: NodeEnd::BadNode | NodeEnd::BadJob,
                note: Some(why),
                ..
            }) => {
                let why = why.clone();
                self.refuse(token, &why);
            }
            Some(_) => self.refuse(token, "Job/step already completing or completed"),
        }
    }

    /// Answers what the runs of this node use, from their control groups. Those without one
    /// are left out. Whoever can reach the socket may ask: it is what any process list shows.
    fn usage(&mut self, token: u64) {
        let running = self.runs.iter().filter(|(_, r)| r.report.is_none());
        let used = running.filter_map(|(run, record)| {
            let group = Group(watching(&record.dir).group?);
            let (user, system) = group.cpu_us();
            Some(RunUsage {
                run: *run,
                cpu_us: user.saturating_add(system),
                mem_kb: group.resident_kb(),
            })
        });
        let used = used.collect();
        if let Some(mut caller) = self.callers.remove(&token) {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort poller deregister on usage reply
            let _ = self.poller.remove(&caller.end);
            caller.end.queue(&FromStep::Usage(used));
            // It is short, so it fits into the socket at once.
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort flush of short usage reply
            let _ = caller.end.flush();
        }
    }

    pub(super) fn serve_callers(&mut self) {
        let waiting: Vec<u64> = self.callers.keys().copied().collect();
        for token in waiting {
            self.route(token);
        }
    }

    /// Gives a client's connection to the shepherd of its run.
    fn hand_over(&mut self, token: u64, run: Run) {
        if self.runs.get(&run).is_none_or(|r| r.shepherd.is_none()) {
            return self.refuse(token, "Job/step already completing or completed");
        }
        let Some(mut caller) = self.callers.remove(&token) else {
            return;
        };
        // Before the descriptor goes elsewhere: the watch would outlive our copy.
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort poller deregister before fd handoff to shepherd
        let _ = self.poller.remove(&caller.end);
        let Some(knock) = caller.knock.take() else {
            return;
        };
        let knock = match knock {
            Knock::MeasuredSteps(job)
                if self
                    .runs
                    .get(&run)
                    .is_none_or(|r| !watching(&r.dir).measured) =>
            {
                Knock::StepUsage { job, over: true }
            }
            knock => knock,
        };
        let Some((shepherd_token, shepherd)) =
            self.runs.get_mut(&run).and_then(|r| r.shepherd.as_mut())
        else {
            caller.end.queue(&FromStep::Refused(
                "Job/step already completing or completed".to_owned(),
            ));
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort flush of Refused reply when shepherd disappeared
            let _ = caller.end.flush();
            return;
        };
        let cred: Cred = caller.end.cred().clone();
        let vouched = caller.end.is_vouched();
        let (stream, received, mut passed) = caller.end.into_parts();
        passed.truncate(3);
        let message = ToShepherd::Client {
            knock: Box::new(knock),
            cred,
            vouched,
            received,
        };
        let mut fds = vec![OwnedFd::from(stream)];
        fds.append(&mut passed);
        shepherd.queue_with(&message.envelope(fds.len()), fds);
        if push(&self.poller, shepherd, *shepherd_token).is_err() {
            self.shepherd_gone(run);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};
    use std::os::unix::net::UnixStream;
    use std::time::{Duration, Instant};

    use purr_core::cluster::NodeParams;
    use purr_core::ids::{JobId, Run};
    use purr_core::msg::Hardware;
    use purr_core::step::{FromStep, Knock};
    use purr_net::poll::Poller;
    use purr_net::{Conn, Endpoint, Listener};

    use crate::NodeOptions;
    use crate::daemon::{Caller, Daemon, Record};
    use crate::hardware::Topology;
    use crate::health::Health;
    use crate::proto::Facts;
    use crate::tenants::Tenants;

    #[test]
    fn hand_over_without_shepherd_refuses_instead_of_eof() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let listener = Listener::bind(&dir.path().join("node.sock"), 0o600)?;
        let (server_end, client_end) = UnixStream::pair()?;
        let mut client = Conn::new(client_end);
        client
            .stream()
            .set_read_timeout(Some(Duration::from_secs(2)))?;
        let end = Endpoint::new(server_end)?;
        let poller = Poller::new()?;
        let token = 42;
        poller.add(&end, token, false)?;
        let health = Health::new(4, "n1", dir.path(), None);
        let run = Run {
            job: JobId(1),
            attempt: 0,
        };
        let mut daemon = Daemon {
            options: NodeOptions {
                name: "n1".into(),
                controller: dir.path().join("ctl.sock"),
                run_dir: dir.path().to_path_buf(),
                spool_dir: dir.path().to_path_buf(),
                link: None,
                ready: None,
            },
            uid: rustix::process::geteuid().as_raw(),
            poller,
            cgroups: None,
            hardware: Hardware::default(),
            topology: Topology::default(),
            gpus: Vec::new(),
            slices: Vec::new(),
            complaint: String::new(),
            failing: None,
            epoch: [0; 16],
            leader_fence: crate::daemon::epoch::LeaderFence::default(),
            listener,
            link: None,
            welcomed: false,
            params: NodeParams::default(),
            restart: None,
            retry_at: Instant::now(),
            backoff: Duration::from_millis(50),
            vitals_at: Instant::now(),
            placement_at: None,
            relays: crate::daemon::relay::Relays::default(),
            runs: BTreeMap::from([(
                run,
                Record {
                    managed: false,
                    scrub: false,
                    tenant: false,
                    dir: dir.path().to_path_buf(),
                    facts: Facts::default(),
                    enforce: None,
                    shepherd: None,
                    process: None,
                    report: None,
                    retry_report_at: None,
                },
            )]),
            hardware_owner: None,
            hardware_fault: None,
            scrub_enrolled: false,
            scrub_recovery: None,
            tenant_owner: None,
            tenant_fault: None,
            shepherds: HashMap::new(),
            callers: HashMap::from([(
                token,
                Caller {
                    end,
                    knock: Some(Knock::Ready(run)),
                    since: Instant::now(),
                },
            )]),
            exiting: Vec::new(),
            dying: Vec::new(),
            bin: crate::daemon::Remover::default(),
            health,
            probes: crate::daemon::probes::Probes::default(),
            tenants: Tenants::new(3),
            next: 100,
        };
        daemon.hand_over(token, run);
        assert!(matches!(
            client.recv::<FromStep>()?,
            Some(FromStep::Refused(_))
        ));
        assert!(daemon.callers.is_empty());
        Ok(())
    }
}
