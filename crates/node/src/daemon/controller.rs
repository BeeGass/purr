//! The daemon's link to the controller: connecting and registering, what comes over it and
//! what is sent back.

use std::io;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use purr_core::msg::{CtlMsg, NodeHello, NodeMsg, PROTOCOL, Report};
use purr_net::{Endpoint, Hello, Role};
use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType, socket_with};

use super::runs::unfit;
use super::{CONTROLLER, Daemon, HEEDLESS, RETRY, Record, log, push};
use crate::spool;

/// How long the controller may be out of reach before that is logged.
const WORTH_SAYING: Duration = Duration::from_secs(1);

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
        for message in messages {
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
