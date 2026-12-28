//! Administrative restart transactions. The normal controller barrier
//! publishes every node order only after its issuance event is durable.
use std::collections::BTreeSet;

use super::{Caller, Core, Effect, Timer};
use crate::cluster::NodeAdmin;
use crate::event::Event;
use crate::ids::NodeIdx;
use crate::msg::{ApiError, CtlMsg, ErrorCode, NodeStatus};
use crate::reboot::{After, Dispatch, Order, Phase, Record, changed};
use crate::time::{Span, Time};

fn refused(why: &str) -> ApiError {
    ApiError::new(ErrorCode::NodeTransition, why)
}

impl Core {
    pub(super) fn reboot(
        &mut self,
        who: &Caller,
        names: &[String],
        order: Option<Order>,
    ) -> Result<(), ApiError> {
        if !self.is_operator(who) || who.guest || who.scope.is_some() || who.scoped_token {
            return Err(ErrorCode::AccessDenied.into());
        }
        if names.is_empty() || names.len() > 65536 {
            return Err(ErrorCode::InvalidNodeName.into());
        }
        let mut selected = BTreeSet::new();
        for name in names {
            let node = self
                .node_ids
                .get(name)
                .copied()
                .ok_or(ErrorCode::InvalidNodeName)?;
            if !selected.insert(node) {
                return Err(refused("duplicate node in reboot request"));
            }
            if order.is_none() {
                if !self
                    .st
                    .reboots
                    .get(&node)
                    .is_some_and(|r| r.phase == Phase::Waiting)
                {
                    return Err(refused("only a pending, unissued reboot can be cancelled"));
                }
            } else if self.st.reboots.contains_key(&node)
                || !matches!(
                    self.st.nodes[node.idx()].status.admin,
                    NodeAdmin::Up | NodeAdmin::Drain
                )
            {
                return Err(refused("node has an outstanding reboot or is unavailable"));
            }
        }
        let Some(order) = order else {
            for n in selected {
                self.clear_restart(n);
            }
            return Ok(());
        };
        if order.reason.len() > 1024 || order.reason.chars().any(char::is_control) {
            return Err(refused("invalid reboot reason"));
        }
        let program = self
            .cfg
            .params
            .node
            .reboot_program
            .clone()
            .ok_or_else(|| refused("RebootProgram is not configured"))?;
        for n in selected {
            let record = Record {
                uid: who.cred.uid,
                ticket: self.st.applied + 1,
                order: order.clone(),
                phase: Phase::Waiting,
                program: program.clone(),
            };
            self.emit(Event::Reboot(n, Some(record)));
            self.update_usable(n);
            if order.force {
                self.fail_node(n, "forced administrative reboot");
            }
        }
        Ok(())
    }

    fn clear_restart(&mut self, n: NodeIdx) {
        self.emit(Event::Reboot(n, None));
        self.update_usable(n);
    }

    /// A separate failure supersedes the requested NextState. In particular
    /// a queued health success must never lift a newer hardware drain.
    pub(super) fn interrupt_restart(&mut self, n: NodeIdx) {
        if let Some(mut record) = self.st.reboots.get(&n).cloned()
            && record.phase != Phase::Blocked
        {
            record.phase = Phase::Blocked;
            self.emit(Event::Reboot(n, Some(record)));
        }
    }

    fn block_restart(&mut self, n: NodeIdx, mut record: Record, detail: &str) {
        let why = format!("{}: {detail}", record.order.reason);
        let uid = record.uid;
        record.phase = Phase::Blocked;
        self.emit(Event::Reboot(n, Some(record)));
        self.take_out(n, NodeAdmin::Down, why, uid, false);
    }

    fn current_boot(&self, n: NodeIdx) -> String {
        self.st.nodes[n.idx()]
            .hardware
            .as_ref()
            .map_or_else(String::new, |h| h.boot_id.clone())
    }

    fn issue_restart(
        &mut self,
        n: NodeIdx,
        mut record: Record,
        boot: String,
        deadline: Time,
        check: bool,
    ) {
        if boot.is_empty()
            || self.cfg.params.node.reboot_program.as_deref() != Some(&record.program)
        {
            self.block_restart(
                n,
                record,
                "boot identity or restart configuration unavailable",
            );
            return;
        }
        let order = Dispatch {
            ticket: record.ticket,
            boot: boot.clone(),
            until: deadline,
            check,
            program: record.program.clone(),
        };
        record.phase = if check {
            Phase::Checking(boot, deadline)
        } else {
            Phase::Issued(boot, deadline)
        };
        self.emit(Event::Reboot(n, Some(record)));
        self.update_usable(n);
        self.timer(deadline, Timer::Reboot);
        self.effect(Effect::ToNode(n, CtlMsg::Reboot(Box::new(order))));
    }

    pub(super) fn advance_reboots(&mut self) {
        if self.st.reboots.is_empty() {
            return;
        }
        let now = self.now;
        let timeout = Span::from_secs(i64::from(self.cfg.params.node.resume_timeout.unwrap_or(60)));
        for (node, record) in self.st.reboots.clone() {
            match record.phase {
                Phase::Waiting => {
                    let Some(link) = self.link(node) else {
                        continue;
                    };
                    if link.conn.is_none()
                        || !link.strays.is_empty()
                        || self.st.backing.contains_key(&node)
                        || self.jobs_on(node).next().is_some()
                        || self.nodes[node.idx()].is_none()
                        || self.unsettled.contains_key(&node)
                        || !self.sched.arriving_on(node).is_empty()
                    {
                        continue;
                    }
                    if matches!(
                        self.st.nodes[node.idx()].status.admin,
                        NodeAdmin::Up | NodeAdmin::Drain
                    ) {
                        self.issue_restart(
                            node,
                            record,
                            self.current_boot(node),
                            now + timeout,
                            false,
                        );
                    } else {
                        self.block_restart(node, record, "node became unavailable");
                    }
                }
                Phase::Issued(_, until) | Phase::Checking(_, until) => {
                    if now >= until {
                        self.block_restart(node, record, "reboot timed out");
                    } else {
                        self.timer(until, Timer::Reboot);
                    }
                }
                Phase::Blocked => {}
            }
        }
    }

    /// A reconnect on the original kernel never proves reboot completion.
    /// Repeating a health check on the new boot is safe. Reboot programs
    /// themselves are never replayed after an uncertain delivery.
    pub(super) fn reboot_returned(&mut self, n: NodeIdx, short: Option<&str>) -> bool {
        let Some(record) = self.st.reboots.get(&n).cloned() else {
            return false;
        };
        let boot = self.current_boot(n);
        let (until, ready) = match &record.phase {
            Phase::Waiting => return false,
            Phase::Blocked => return true,
            Phase::Checking(id, until) => (*until, *id == boot),
            Phase::Issued(id, until) => (*until, changed(id, &boot, self.now, *until)),
        };
        if let Some(why) = short {
            self.block_restart(n, record, why);
        } else if self.now >= until {
            self.block_restart(n, record, "reboot timed out");
        } else if ready {
            self.issue_restart(n, record, boot, until, true);
        } else if matches!(record.phase, Phase::Checking(..)) {
            self.block_restart(n, record, "boot identity changed during verification");
        }
        true
    }

    pub(super) fn reboot_result(&mut self, n: NodeIdx, ticket: u64, check: bool, ok: bool) {
        let Some(record) = self
            .st
            .reboots
            .get(&n)
            .filter(|r| r.ticket == ticket)
            .cloned()
        else {
            return;
        };
        match &record.phase {
            Phase::Issued(..) if !check && !ok => {
                self.block_restart(n, record, "restart program failed");
            }
            Phase::Checking(boot, deadline) if check => {
                if !ok
                    || *deadline <= self.now
                    || *boot != self.current_boot(n)
                    || self.st.backing.contains_key(&n)
                    || !self.links[n.idx()].strays.is_empty()
                    || matches!(
                        self.st.nodes[n.idx()].status.admin,
                        NodeAdmin::Quarantine | NodeAdmin::Soak
                    )
                {
                    self.block_restart(n, record, "startup check failed");
                } else if record.order.after == After::Down {
                    self.block_restart(n, record, "reboot complete");
                } else {
                    let preserve = record.order.after == After::Preserve
                        && self.st.nodes[n.idx()].status.admin == NodeAdmin::Drain;
                    if !preserve {
                        if self.cfg.params.node.soak.is_some() {
                            self.enter_soak(n, record.uid);
                        } else {
                            self.emit(Event::NodeSet {
                                node: n,
                                status: NodeStatus::default(),
                            });
                        }
                    }
                    self.clear_restart(n);
                }
            }
            _ => {}
        }
    }
}
