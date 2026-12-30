//! The daemon's link to the controller: connecting and registering, what comes over it and
//! what is sent back.

use std::collections::BTreeSet;
use std::io;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use purr_core::ids::Run;
use purr_core::msg::{CtlMsg, NodeHello, NodeMsg, PROTOCOL, Report};
use purr_net::{Endpoint, Hello, Role};
use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType, socket_with};

use super::runs::unfit;
use super::{CONTROLLER, Daemon, HEEDLESS, RETRY, Record, log, push};
use crate::spool;

/// How long the controller may be out of reach before that is logged.
const WORTH_SAYING: Duration = Duration::from_secs(1);

/// Ordering category for one controller message within a decoded read batch.
enum DispatchClass {
    /// Connection or cross-run snapshot boundary that must keep position.
    Barrier,
    /// Cancellation order that may move ahead of deferred work for other runs.
    End(Run),
    /// Per-run message whose run must not be overtaken by a later `End`.
    RunBound(Run),
    /// Work with no run identity that may be overtaken by `End`.
    Other,
}

#[must_use]
fn classify(message: &CtlMsg) -> DispatchClass {
    match message {
        CtlMsg::Welcome { .. }
        | CtlMsg::Refused(_)
        | CtlMsg::Reboot(_)
        | CtlMsg::CheckMemory(_) => DispatchClass::Barrier,
        CtlMsg::End { run, .. } => DispatchClass::End(*run),
        CtlMsg::Launch(launch) | CtlMsg::Seed(launch, _) => {
            DispatchClass::RunBound(launch.info.run)
        }
        CtlMsg::Signal { run, .. }
        | CtlMsg::Limit { run, .. }
        | CtlMsg::Freeze { run, .. }
        | CtlMsg::Confirm(run)
        | CtlMsg::Invite { run, .. }
        | CtlMsg::ArmCancel(run, ..)
        | CtlMsg::SpreadCancel(run, _) => DispatchClass::RunBound(*run),
        CtlMsg::Probe(_) | CtlMsg::AbortProbe(_) => DispatchClass::Other,
    }
}

/// Reorders one decoded controller read batch so `CtlMsg::End` orders are
/// dispatched ahead of earlier `Launch`, `Seed`, `Probe`, and other deferred
/// messages for *other* runs, while preserving strict FIFO order for every
/// message sharing a `Run` and across connection/snapshot barriers (`Welcome`,
/// `Refused`, `Reboot`, `CheckMemory`).
#[must_use]
fn prioritize_ends(messages: Vec<CtlMsg>) -> Vec<CtlMsg> {
    let cap = messages.len().min(4096);
    let mut ordered = Vec::with_capacity(cap);
    let mut urgent = Vec::new();
    let mut deferred = Vec::new();
    let mut deferred_runs = BTreeSet::new();
    let flush = |ordered: &mut Vec<CtlMsg>,
                 urgent: &mut Vec<CtlMsg>,
                 deferred: &mut Vec<CtlMsg>,
                 deferred_runs: &mut BTreeSet<Run>| {
        ordered.append(urgent);
        ordered.append(deferred);
        deferred_runs.clear();
    };
    for message in messages {
        match classify(&message) {
            DispatchClass::Barrier => {
                flush(&mut ordered, &mut urgent, &mut deferred, &mut deferred_runs);
                ordered.push(message);
            }
            DispatchClass::End(run) if !deferred_runs.contains(&run) => {
                urgent.push(message);
            }
            DispatchClass::End(_) | DispatchClass::Other => deferred.push(message),
            DispatchClass::RunBound(run) => {
                deferred_runs.insert(run);
                deferred.push(message);
            }
        }
    }
    flush(&mut ordered, &mut urgent, &mut deferred, &mut deferred_runs);
    ordered
}

/// Connects without waiting: a controller whose queue is full gets an error, not our time.
pub(super) fn connect_now(path: &Path) -> io::Result<UnixStream> {
    let flags = SocketFlags::NONBLOCK | SocketFlags::CLOEXEC;
    let socket = socket_with(AddressFamily::UNIX, SocketType::STREAM, flags, None)?;
    rustix::net::connect(&socket, &SocketAddrUnix::new(path)?)?;
    Ok(UnixStream::from(socket))
}

impl Daemon {
    pub(super) fn connect(&mut self) {
        if self.link.is_some() || Instant::now() < self.retry_at {
            return;
        }
        if let Err(e) = self.try_connect() {
            // The way there is opened after this daemon has started, and a controller that is
            // just started again is not worth a word.
            let since = *self.failing.get_or_insert_with(Instant::now);
            if since.elapsed() >= WORTH_SAYING {
                self.complain(format!("cannot reach the controller: {e}"));
            }
            self.retry_later();
        }
    }

    fn complain(&mut self, text: String) {
        if self.complaint != text {
            log(&text);
            self.complaint = text;
        }
    }

    fn try_connect(&mut self) -> io::Result<()> {
        let stream = match self.options.link.take() {
            Some(link) => link,
            None => connect_now(&spool::socket_path(&self.options.controller)?.path)?,
        };
        let mut end = Endpoint::new(stream)?;
        self.poller.add(&end, CONTROLLER, false)?;
        end.queue(&Hello {
            protocol: PROTOCOL,
            role: Role::Node,
        });
        let finished = self.runs.values().filter_map(|r| r.report.clone());
        let running = self.runs.iter().filter(|(_, r)| r.report.is_none());
        end.queue(&NodeHello {
            name: self.options.name.clone(),
            version: format!(
                "{}{}",
                env!("CARGO_PKG_VERSION"),
                purr_core::gpu_scrub::VERSION_SUFFIX
            ),
            epoch: self.epoch,
            hardware: self.hardware.clone(),
            running: running.map(|(run, _)| *run).collect(),
            finished: finished.collect(),
        });
        if let Some(why) = &self.hardware_fault {
            end.queue(&NodeMsg::Unfit(why.clone()));
        }
        if let Some(why) = &self.tenant_fault {
            end.queue(&NodeMsg::Unfit(why.clone()));
        }
        for record in self.runs.values().filter(|r| r.report.is_some()) {
            if let Some(why) = unfit(&record.dir) {
                end.queue(&NodeMsg::Unfit(why));
            }
        }
        push(&self.poller, &mut end, CONTROLLER)?;
        self.link = Some(end);
        Ok(())
    }

    fn retry_later(&mut self) {
        self.retry_at = Instant::now() + self.backoff;
        self.backoff = (self.backoff * 2).min(RETRY.1);
    }

    fn hang_up(&mut self) {
        self.relays.clear();
        self.probes.cancel();
        if let Some(end) = self.link.take() {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort poller deregister on controller hangup
            let _ = self.poller.remove(&end);
        }
        self.welcomed = false;
        self.retry_later();
    }

    pub(super) fn send(&mut self, message: &NodeMsg) {
        if let Some(end) = &mut self.link {
            end.queue(message);
            if push(&self.poller, end, CONTROLLER).is_err() {
                self.hang_up();
            }
        }
    }

    pub(super) fn controller_ready(&mut self) {
        let Some(end) = &mut self.link else {
            return;
        };
        let mut open = matches!(end.fill(), Ok(true));
        let mut messages = Vec::new();
        loop {
            match end.take::<CtlMsg>() {
                Ok(Some(message)) => messages.push(message),
                Ok(None) => break,
                Err(e) => {
                    self.complain(format!("the controller sent nonsense: {e}"));
                    open = false;
                    break;
                }
            }
        }
        let ordered = if messages.len() > 1 {
            prioritize_ends(messages)
        } else {
            messages
        };
        for message in ordered {
            self.obey(message);
        }
        let flushed = match &mut self.link {
            Some(end) => push(&self.poller, end, CONTROLLER).is_ok(),
            None => return,
        };
        if !open || !flushed {
            self.hang_up();
        }
    }

    pub(super) fn obey(&mut self, message: CtlMsg) {
        if let CtlMsg::End { run, .. } | CtlMsg::Confirm(run) = &message {
            self.relays.disarm(*run);
        }
        match message {
            CtlMsg::Welcome { params, .. } => {
                if let Err(error) = self.leader_fence.accept(&self.options.spool_dir, 0) {
                    log(format!("controller epoch rejected: {error}"));
                    self.send(&NodeMsg::Unfit(error.to_string()));
                    return;
                }
                if (!params.hardware.is_empty() || !params.memory_pools.is_empty())
                    && let Err(error) =
                        crate::equipment::clearance::enroll(&self.options.spool_dir, self.epoch)
                {
                    let why = format!("hardware enrollment failed: {error}");
                    self.hardware_fault = Some(why.clone());
                    self.send(&NodeMsg::Unfit(why));
                }
                self.tenants.set_params(&self.poller, &params);
                self.health.set(&params, Instant::now());
                self.params = *params;
                self.welcomed = true;
                self.backoff = RETRY.0;
                self.complaint.clear();
                self.failing = None;
                self.vitals_at = Instant::now();
                self.placement_at = self.params.placement_meter.as_ref().map(|_| Instant::now());
                self.start_checks();
            }
            CtlMsg::Probe(order) => self.probe(order),
            CtlMsg::Reboot(request) => self.restart_order(&request),
            CtlMsg::CheckMemory(run) => {
                // The grant is returning. Revoke a pending material request
                // before sealing non-delivery, even on a delayed relay.
                self.relays.withdraw(run);
                if self.welcomed
                    && self.hardware_fault.is_none()
                    && self.hardware_owner.is_none()
                    && self.runs.values().all(|r| r.report.is_some())
                    && self.relays.pending.is_empty()
                    && crate::equipment::clearance::released(
                        &self.options.spool_dir,
                        self.epoch,
                        run,
                        self.runs.get(&run).is_some_and(|r| r.managed),
                    )
                    .is_ok()
                {
                    self.send(&NodeMsg::MemoryReleased(run));
                }
            }
            CtlMsg::AbortProbe(ticket) => self.probes.abort(ticket),
            CtlMsg::ArmCancel(run, rank, width, digest) => {
                self.arm_cancel(run, rank, width, digest);
            }
            CtlMsg::SpreadCancel(run, opening) => self.cancel_relay(run, opening, true),
            // Jobs go on; a controller of another version may be upgraded any moment.
            CtlMsg::Refused(why) => {
                self.complain(format!("the controller turned this node away: {why}"));
                self.backoff = RETRY.1;
                self.hang_up();
            }
            CtlMsg::Seed(launch, width) => {
                self.forward_material(&launch, width);
                self.direct_launch(*launch);
            }
            CtlMsg::Invite {
                run,
                rank,
                width,
                digest,
            } => self.invite(run, rank, width, digest),
            CtlMsg::Launch(launch) => self.direct_launch(*launch),
            CtlMsg::Confirm(run) => self.forget(run),
            CtlMsg::End { run, cause } if self.relays.withdraw(run) => {
                self.send(&NodeMsg::Report(Box::new(Report::never_ran(run, cause))));
            }
            CtlMsg::End { run, cause } => match self.runs.get(&run) {
                Some(Record { report: None, .. }) => {
                    if let Some(record) = self.runs.get_mut(&run) {
                        record.enforce.get_or_insert((Instant::now() + HEEDLESS, 0));
                    }
                    self.tenants.ending(run);
                    self.order(run, CtlMsg::End { run, cause });
                }
                Some(Record {
                    report: Some(report),
                    ..
                }) => {
                    let report = report.clone();
                    self.send(&NodeMsg::Report(Box::new(report)));
                }
                // Nothing of it exists here, which is what the controller wants to know.
                None => self.send(&NodeMsg::Report(Box::new(Report {
                    run,
                    ..Report::default()
                }))),
            },
            CtlMsg::Signal { run, .. } | CtlMsg::Limit { run, .. } | CtlMsg::Freeze { run, .. } => {
                if let Some(current) = self.relays.pending.get_mut(&run) {
                    if current.later.len() < 64 {
                        current.later.push(message);
                    } else {
                        // Reconciliation will issue a fresh grant with current limits.
                        self.hang_up();
                    }
                } else {
                    self.order(run, message);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use purr_core::cluster::{SelectBy, Sharing};
    use purr_core::ids::{JobId, NodeIdx, Run};
    use purr_core::job::{Alloc, EndCause};
    use purr_core::msg::{CancelOpening, CtlMsg, Launch, RunInfo, SignalScope};
    use purr_core::reboot::Dispatch;
    use purr_core::soak::{Probe, Stage};
    use purr_core::spec::JobSpec;
    use purr_core::time::{Span, Time};

    use super::prioritize_ends;

    fn run(job: u32) -> Run {
        Run {
            job: JobId(job),
            attempt: 0,
        }
    }

    fn launch_msg(run: Run, seed: Option<u8>) -> CtlMsg {
        let launch = Box::new(Launch {
            info: Arc::new(RunInfo {
                run,
                cluster: String::new(),
                partition: String::new(),
                array: None,
                spec: Arc::<JobSpec>::default(),
                alloc: Arc::<Alloc>::default(),
                peers: Vec::new(),
                gres_names: Vec::new(),
                select: SelectBy::default(),
                started: Time::default(),
                limit: Span::default(),
                mem: None,
                sharing: Sharing::default(),
                resume_from: None,
            }),
            rank: 0,
            script: None,
            env: Vec::new(),
        });
        match seed {
            Some(width) => CtlMsg::Seed(launch, width),
            None => CtlMsg::Launch(launch),
        }
    }

    fn end_msg(run: Run, cause: EndCause) -> CtlMsg {
        CtlMsg::End { run, cause }
    }

    fn probe_msg(ticket: u64) -> CtlMsg {
        CtlMsg::Probe(Probe {
            ticket,
            rank: 0,
            stage: Stage::Memory,
        })
    }

    fn reboot_msg(ticket: u64) -> CtlMsg {
        CtlMsg::Reboot(Box::new(Dispatch {
            ticket,
            boot: "boot-1".to_owned(),
            until: Time(10),
            check: false,
            program: "/bin/true".to_owned(),
        }))
    }

    #[test]
    fn end_for_other_run_jumps_ahead_while_same_run_stays_fifo() {
        let (r1, r2, r3) = (run(1), run(2), run(3));
        let batch = vec![
            launch_msg(r1, None),
            launch_msg(r3, Some(2)),
            probe_msg(1),
            end_msg(r2, EndCause::Done),
            end_msg(r1, EndCause::Done),
            end_msg(r3, EndCause::Done),
        ];
        let expected = vec![
            end_msg(r2, EndCause::Done),
            launch_msg(r1, None),
            launch_msg(r3, Some(2)),
            probe_msg(1),
            end_msg(r1, EndCause::Done),
            end_msg(r3, EndCause::Done),
        ];
        assert_eq!(prioritize_ends(batch), expected);
    }

    #[test]
    fn end_respects_earlier_relay_and_per_run_messages() {
        let (r1, r2, r3, r4, r5, r6) = (run(1), run(2), run(3), run(4), run(5), run(6));
        let batch = vec![
            CtlMsg::Invite {
                run: r1,
                rank: 1,
                width: 2,
                digest: [0; 32],
            },
            CtlMsg::ArmCancel(r2, 1, 2, [0; 32]),
            launch_msg(r1, None),
            end_msg(r3, EndCause::NodeFail),
            end_msg(r1, EndCause::Done),
            end_msg(r2, EndCause::Done),
            CtlMsg::Signal {
                run: r4,
                signal: libc::SIGTERM,
                scope: SignalScope::Full,
            },
            end_msg(r4, EndCause::Done),
            CtlMsg::Confirm(r5),
            end_msg(r5, EndCause::Done),
            CtlMsg::SpreadCancel(r6, CancelOpening([0; 32])),
            end_msg(r6, EndCause::Done),
        ];
        let expected = vec![
            end_msg(r3, EndCause::NodeFail),
            CtlMsg::Invite {
                run: r1,
                rank: 1,
                width: 2,
                digest: [0; 32],
            },
            CtlMsg::ArmCancel(r2, 1, 2, [0; 32]),
            launch_msg(r1, None),
            end_msg(r1, EndCause::Done),
            end_msg(r2, EndCause::Done),
            CtlMsg::Signal {
                run: r4,
                signal: libc::SIGTERM,
                scope: SignalScope::Full,
            },
            end_msg(r4, EndCause::Done),
            CtlMsg::Confirm(r5),
            end_msg(r5, EndCause::Done),
            CtlMsg::SpreadCancel(r6, CancelOpening([0; 32])),
            end_msg(r6, EndCause::Done),
        ];
        assert_eq!(prioritize_ends(batch), expected);
    }

    #[test]
    fn barriers_keep_position_and_segment_batch() {
        let (r1, r2, r3, r4, r5, r6) = (run(1), run(2), run(3), run(4), run(5), run(6));
        let welcome = CtlMsg::Welcome {
            node: NodeIdx(0),
            cluster: String::new(),
            params: Box::default(),
        };
        let batch = vec![
            welcome.clone(),
            launch_msg(r1, None),
            end_msg(r2, EndCause::Done),
            CtlMsg::CheckMemory(r3),
            launch_msg(r4, None),
            end_msg(r5, EndCause::Done),
            CtlMsg::Refused("busy".to_owned()),
            end_msg(r6, EndCause::Done),
        ];
        let expected = vec![
            welcome,
            end_msg(r2, EndCause::Done),
            launch_msg(r1, None),
            CtlMsg::CheckMemory(r3),
            end_msg(r5, EndCause::Done),
            launch_msg(r4, None),
            CtlMsg::Refused("busy".to_owned()),
            end_msg(r6, EndCause::Done),
        ];
        assert_eq!(prioritize_ends(batch), expected);

        let reboot_batch = vec![
            launch_msg(r1, None),
            end_msg(r2, EndCause::Done),
            reboot_msg(1),
            end_msg(r3, EndCause::Done),
        ];
        let reboot_expected = vec![
            end_msg(r2, EndCause::Done),
            launch_msg(r1, None),
            reboot_msg(1),
            end_msg(r3, EndCause::Done),
        ];
        assert_eq!(prioritize_ends(reboot_batch), reboot_expected);
    }

    #[test]
    fn multiple_ends_and_followups_keep_same_run_fifo() {
        let (r1, r2) = (run(1), run(2));
        let batch = vec![
            end_msg(r2, EndCause::Done),
            CtlMsg::Signal {
                run: r2,
                signal: libc::SIGTERM,
                scope: SignalScope::Steps,
            },
            end_msg(r2, EndCause::NodeFail),
            launch_msg(r1, None),
            end_msg(r1, EndCause::Done),
        ];
        assert_eq!(prioritize_ends(batch.clone()), batch);
    }

    #[test]
    fn empty_and_single_message_batches_are_unchanged() {
        assert_eq!(prioritize_ends(Vec::new()), Vec::new());
        let one_end = vec![end_msg(run(1), EndCause::Done)];
        assert_eq!(prioritize_ends(one_end.clone()), one_end);
        let one_launch = vec![launch_msg(run(1), None)];
        assert_eq!(prioritize_ends(one_launch.clone()), one_launch);
    }
}
