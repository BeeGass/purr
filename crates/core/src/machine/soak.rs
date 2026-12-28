//! Quarantine and promotion. Durable state is SOAK until the entire cohort
//! passes. Partial progress belongs to one set of live node connections only.

use std::collections::BTreeSet;

use super::{Core, Effect, Timer};
use crate::cluster::NodeAdmin;
use crate::event::Event;
use crate::ids::{ConnId, NodeIdx};
use crate::msg::{CtlMsg, NodeStatus};
use crate::soak::{
    Evidence, Fault, Lanes, Policy, Probe, Reply, Sample, Stage, Trigger, contribution, expected,
};
use crate::time::Time;

#[derive(Clone, Debug)]
pub(super) struct Cohort {
    members: Vec<(NodeIdx, ConnId)>,
    round: u16,
    stage: Stage,
    started: Time,
    deadline: Time,
    passed: BTreeSet<u16>,
    sum: Lanes,
}

impl Cohort {
    fn check(&mut self, policy: &Policy, rank: u16, reply: Reply, now: Time) -> Result<(), Fault> {
        if now >= self.deadline {
            return Err(Fault::Timeout);
        }
        let (sample, evidence) = reply.result?;
        policy.assess(sample)?;
        match (self.stage, evidence) {
            (Stage::Memory, Evidence::Memory(mib)) if mib == policy.memory_mib => {}
            (Stage::Reduce, Evidence::Reduced(lanes)) if lanes == contribution(rank) => {
                for (sum, lane) in self.sum.iter_mut().zip(lanes) {
                    *sum += lane;
                }
            }
            (Stage::Broadcast(sum), Evidence::Verified) if sum == expected(policy.peers) => {}
            (Stage::Thermal, Evidence::Thermal(peak, elapsed))
                if elapsed >= policy.heat
                    && elapsed < policy.timeout
                    && now >= self.started + policy.heat =>
            {
                policy.temperature(peak)?;
            }
            _ => return Err(Fault::Evidence),
        }
        self.passed.insert(rank);
        Ok(())
    }
}

impl Core {
    /// Changing membership discards the entire partial reduction, never just one rank.
    pub(super) fn invalidate_soak(&mut self, node: NodeIdx) {
        let ticket = self
            .soaks
            .iter()
            .find_map(|(t, c)| c.members.iter().any(|(n, _)| *n == node).then_some(*t));
        if let Some(ticket) = ticket
            && let Some(cohort) = self.soaks.remove(&ticket)
        {
            self.abort_probe(ticket, &cohort);
        }
    }

    pub(super) fn abort_probe(&mut self, ticket: u64, cohort: &Cohort) {
        for &(node, conn) in &cohort.members {
            if self.is_link(conn, node) {
                self.effect(Effect::ToNode(node, CtlMsg::AbortProbe(ticket)));
            }
        }
    }

    pub(super) fn enter_soak(&mut self, node: NodeIdx, uid: u32) {
        self.invalidate_soak(node);
        self.take_out(
            node,
            NodeAdmin::Soak,
            "waiting for an idle soak cohort".into(),
            uid,
            false,
        );
    }

    /// The same gate on first dispatch, between stages and at promotion.
    fn available_for_soak(&self, node: NodeIdx) -> Option<ConnId> {
        let rec = self.st.nodes.get(node.idx())?;
        let link = self.link(node)?;
        let cfg = self.node_config(node)?;
        if rec.status.admin != NodeAdmin::Soak
            || !self.on_node[node.idx()].is_empty()
            || !link.strays.is_empty()
            || self.unsettled.contains_key(&node)
            || link.resting_until > self.now
            || super::nodes::shortfall(cfg, rec.hardware.as_ref()?).is_some()
        {
            return None;
        }
        link.conn
    }

    fn current_cohort(&self, cohort: &Cohort) -> bool {
        cohort
            .members
            .iter()
            .all(|&(n, conn)| self.available_for_soak(n) == Some(conn))
    }

    fn quarantine_cohort(&mut self, ticket: u64, cohort: &Cohort, fault: Fault) {
        self.abort_probe(ticket, cohort);
        let reason = format!("soak {} failed: {fault:?}", cohort.stage.name());
        for &(node, _) in &cohort.members {
            if self.st.nodes[node.idx()].status.admin == NodeAdmin::Soak {
                self.take_out(node, NodeAdmin::Quarantine, reason.clone(), 0, false);
            }
        }
    }

    /// Called before each scheduler pass. An incomplete group never silently shrinks.
    pub(super) fn feed_soaks(&mut self) {
        let Some(policy) = self.cfg.params.node.soak.as_deref() else {
            return;
        };
        if !policy.valid() {
            return;
        }
        let peers = usize::from(policy.peers);
        let mut occupied = BTreeSet::new();
        for (ticket, cohort) in std::mem::take(&mut self.soaks) {
            if self.now >= cohort.deadline {
                self.quarantine_cohort(ticket, &cohort, Fault::Timeout);
            } else if self.current_cohort(&cohort) {
                occupied.extend(cohort.members.iter().map(|(node, _)| *node));
                self.soaks.insert(ticket, cohort);
            } else {
                self.abort_probe(ticket, &cohort);
            }
        }
        let mut members = Vec::new();
        for node in self.soaking.clone() {
            if !occupied.contains(&node)
                && let Some(conn) = self.available_for_soak(node)
            {
                members.push((node, conn));
                if members.len() == peers {
                    self.dispatch_probe(std::mem::take(&mut members), 1, Stage::Memory);
                }
            }
        }
    }

    fn dispatch_probe(&mut self, members: Vec<(NodeIdx, ConnId)>, round: u16, stage: Stage) {
        let Some(policy) = self.cfg.params.node.soak.as_deref() else {
            return;
        };
        let deadline = self.now + policy.timeout;
        let why = format!("soak round {round}/{}: {}", policy.rounds, stage.name());
        for &(node, _) in &members {
            self.take_out(node, NodeAdmin::Soak, why.clone(), 0, false);
        }
        // Each stage wrote a fresh NodeSet for each member. Its index is unique
        // across reconnections and replay. Effects wait for those writes.
        let ticket = self.st.applied;
        for (rank, &(node, _)) in members.iter().enumerate() {
            let probe = Probe {
                ticket,
                stage,
                rank: rank as u16,
            };
            self.effect(Effect::ToNode(node, CtlMsg::Probe(probe)));
        }
        self.soaks.insert(
            ticket,
            Cohort {
                members,
                round,
                stage,
                started: self.now,
                deadline,
                passed: BTreeSet::new(),
                sum: [0; 16],
            },
        );
        self.timer(deadline, Timer::Soak);
    }

    pub(super) fn probe_reply(&mut self, node: NodeIdx, reply: Reply) {
        let Some(mut cohort) = self.soaks.remove(&reply.ticket) else {
            return;
        };
        if !self.current_cohort(&cohort) {
            self.abort_probe(reply.ticket, &cohort);
            return;
        }
        let rank = cohort
            .members
            .iter()
            .position(|(member, _)| *member == node);
        let Some(rank) = rank.filter(|r| !cohort.passed.contains(&(*r as u16))) else {
            self.soaks.insert(reply.ticket, cohort);
            return;
        };
        let Some(policy) = self.cfg.params.node.soak.as_deref() else {
            return;
        };
        if let Err(fault) = cohort.check(policy, rank as u16, reply, self.now) {
            return self.quarantine_cohort(reply.ticket, &cohort, fault);
        }
        if !crate::soak::unanimous(policy.peers, &cohort.passed) {
            self.soaks.insert(reply.ticket, cohort);
            return;
        }
        let mut round = cohort.round;
        let stage = match cohort.stage {
            Stage::Memory => Stage::Reduce,
            Stage::Reduce if cohort.sum == expected(policy.peers) => Stage::Broadcast(cohort.sum),
            Stage::Reduce => {
                return self.quarantine_cohort(reply.ticket, &cohort, Fault::Collective);
            }
            Stage::Broadcast(_) => Stage::Thermal,
            Stage::Thermal if round < policy.rounds => {
                round += 1;
                Stage::Memory
            }
            Stage::Thermal => {
                for (node, _) in cohort.members {
                    self.emit(Event::NodeSet {
                        node,
                        status: NodeStatus::default(),
                    });
                    self.update_usable(node);
                }
                return;
            }
        };
        self.dispatch_probe(cohort.members, round, stage);
    }

    /// Missing two whole check intervals is a failure even if the transport
    /// still works. Superseded timers cannot quarantine a replacement.
    pub(super) fn expect_health(&mut self, node: NodeIdx) {
        let link = &mut self.links[node.idx()];
        if let Some(old) = link.health_due.take() {
            self.timers.remove(&(old, Timer::Health(node)));
        }
        if let Some(p) = self.cfg.params.node.soak.as_deref().filter(|p| p.valid()) {
            let due = self.now + p.interval + p.interval;
            link.health_due = Some(due);
            self.timer(due, Timer::Health(node));
        }
    }

    pub(super) fn health_due(&mut self, node: NodeIdx) {
        if self.links[node.idx()]
            .health_due
            .is_some_and(|d| self.now >= d)
        {
            self.links[node.idx()].health_due = None;
            self.health_check(node, Trigger::Periodic, Err(Fault::Timeout));
        }
    }

    pub(super) fn health_check(
        &mut self,
        node: NodeIdx,
        trigger: Trigger,
        result: Result<Sample, Fault>,
    ) {
        let Some(policy) = self.cfg.params.node.soak.as_deref() else {
            return;
        };
        let mut result = result.and_then(|v| policy.assess(v).map(|()| v));
        if self.links[node.idx()]
            .health_due
            .is_some_and(|d| self.now >= d)
        {
            result = Err(Fault::Timeout);
        }
        self.expect_health(node);
        self.links[node.idx()].health = Some(crate::soak::Health {
            at: self.now,
            occasion: trigger.occasion(),
            result,
        });
        if let Err(fault) = result {
            let admin = self.st.nodes[node.idx()].status.admin;
            if matches!(admin, NodeAdmin::Up | NodeAdmin::Soak) {
                let why = format!("health {:?}: {fault:?}", trigger.occasion());
                self.invalidate_soak(node);
                self.take_out(node, NodeAdmin::Quarantine, why, 0, false);
            }
        }
    }
}
