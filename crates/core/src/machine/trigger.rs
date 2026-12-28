//! Durable controller event triggers (`strigger`).
//!
//! Registrations, pending firings, and fires are recorded as replayable
//! [`Event::Trigger`] entries before any [`Effect::Trigger`] is emitted.

use super::{Caller, Core, Effect, Timer};
use crate::cluster::NodeAdmin;
use crate::event::Event;
use crate::ids::{JobId, NodeIdx};
use crate::job::JobState;
use crate::msg::{ApiError, ErrorCode, Reply};
use crate::time::{Span, Time};
use crate::trigger::{
    FiredTrigger, JobTrigger, NodeTrigger, PendingFire, Trigger, TriggerClear, TriggerEvent,
    TriggerFilter, TriggerId, TriggerInput, TriggerTarget, TriggerView,
};

/// Maximum number of active triggers one user may own at once.
const MAX_TRIGGERS_PER_USER: usize = 64;

/// Maximum number of active triggers registered across the entire cluster.
const MAX_TRIGGERS_GLOBAL: usize = 4096;

/// Maximum byte length of a configured trigger program path.
const MAX_PROGRAM_LEN: usize = 4096;

/// Maximum absolute offset (365 days in milliseconds) to prevent overflow.
const MAX_OFFSET_MS: u64 = 365 * 86_400 * 1000;

fn valid_program(program: &str) -> Result<(), &'static str> {
    if program.is_empty() {
        return Err("trigger program path is empty");
    }
    if program.len() > MAX_PROGRAM_LEN {
        return Err("trigger program path is too long");
    }
    if !program.starts_with('/') {
        return Err("trigger program must be an absolute path");
    }
    if program.as_bytes().contains(&0) {
        return Err("trigger program path must not contain NUL bytes");
    }
    if program.chars().any(char::is_control) {
        return Err("trigger program path must not contain control characters");
    }
    Ok(())
}

fn valid_offset(offset: Span, is_job_time: bool) -> Result<(), &'static str> {
    if offset.is_unlimited() || offset.0.unsigned_abs() > MAX_OFFSET_MS {
        return Err("trigger offset is out of range");
    }
    if is_job_time && offset.0 > 0 {
        return Err("--offset must be <= 0 for --time triggers");
    }
    if !is_job_time && offset.0 < 0 {
        return Err("--offset must be >= 0 for event triggers");
    }
    Ok(())
}

fn matches_job_event(kind: JobTrigger, state: JobState) -> bool {
    match kind {
        JobTrigger::Fini => state.is_final(),
        JobTrigger::Timeout => state == JobState::Timeout,
        JobTrigger::Fail => matches!(
            state,
            JobState::Failed
                | JobState::NodeFail
                | JobState::BootFail
                | JobState::OutOfMemory
                | JobState::Deadline
                | JobState::Timeout
        ),
        JobTrigger::Time => false,
    }
}

fn job_time_due(start: Time, suspended_for: Span, limit: Span, offset: Span) -> Option<Time> {
    if limit.is_unlimited() {
        return None;
    }
    let end = start + suspended_for + limit;
    if end.is_far() {
        return None;
    }
    Some((end + offset).max(Time(0)))
}

impl Core {
    /// True when the caller is an unconfined, non-guest operator.
    fn trigger_operator(&self, who: &Caller) -> bool {
        self.is_operator(who) && !who.guest && who.scope.is_none() && !who.scoped_token
    }

    /// True when the caller is confined by a scope or scoped token.
    fn trigger_confined(who: &Caller) -> bool {
        who.scope.is_some() || who.scoped_token
    }

    /// Validates and durably registers a new trigger.
    pub(super) fn set_trigger(&mut self, who: &Caller, input: TriggerInput) -> Reply {
        let mut spec = input.spec;
        if let Err(why) = valid_program(&spec.program) {
            return Reply::Refused(ApiError::new(ErrorCode::Invalid, why));
        }

        let op = self.trigger_operator(who);
        let is_job_time = matches!(
            spec.target,
            TriggerTarget::Job {
                event: JobTrigger::Time,
                ..
            }
        );
        if let Err(why) = valid_offset(spec.offset, is_job_time) {
            return Reply::Refused(ApiError::new(ErrorCode::Invalid, why));
        }

        let initial_pending = match &mut spec.target {
            TriggerTarget::Job { job: job_id, event } => {
                let Some(job) = self.st.jobs.get(*job_id) else {
                    return Reply::Refused(ErrorCode::InvalidJobId.into());
                };
                let allowed =
                    (job.spec.cred.uid == who.cred.uid || op) && self.is_in_reach(who, job);
                if !allowed {
                    return Reply::Refused(ErrorCode::AccessDenied.into());
                }
                if job.end.is_some() {
                    return Reply::Refused(ErrorCode::AlreadyDone.into());
                }
                if *event == JobTrigger::Time
                    && job.state == JobState::Running
                    && job.ending.is_none()
                    && let Some(start) = job.start
                    && let Some(due) =
                        job_time_due(start, job.suspended_for, job.limit, spec.offset)
                {
                    Some(PendingFire {
                        due,
                        subject: job_id.to_string(),
                    })
                } else {
                    None
                }
            }
            TriggerTarget::Node { node, .. } => {
                if !op {
                    return Reply::Refused(ErrorCode::AccessDenied.into());
                }
                if let Some(name) = node {
                    let Some(idx) = self
                        .node_ids
                        .get(name)
                        .copied()
                        .filter(|n| self.nodes.get(n.idx()).is_some_and(Option::is_some))
                    else {
                        return Reply::Refused(ApiError::new(
                            ErrorCode::InvalidNodeName,
                            name.clone(),
                        ));
                    };
                    if let Some(canonical) = self.st.node_names.get(idx.idx()) {
                        name.clone_from(canonical);
                    }
                }
                None
            }
        };

        if self.st.triggers.len() >= MAX_TRIGGERS_GLOBAL {
            return Reply::Refused(ApiError::new(
                ErrorCode::Invalid,
                format!("global trigger limit ({MAX_TRIGGERS_GLOBAL}) reached"),
            ));
        }
        let user_count = self
            .st
            .triggers
            .iter()
            .filter(|(_, t)| t.uid == who.cred.uid)
            .count();
        if user_count >= MAX_TRIGGERS_PER_USER {
            return Reply::Refused(ApiError::new(
                ErrorCode::Invalid,
                format!("per-user trigger limit ({MAX_TRIGGERS_PER_USER}) reached"),
            ));
        }

        let id = self.st.triggers.next_id();
        if id.0 == 0 || id.0 == u32::MAX {
            return Reply::Refused(ApiError::new(
                ErrorCode::Invalid,
                "trigger id space exhausted",
            ));
        }

        let trigger = Trigger {
            id,
            uid: who.cred.uid,
            gid: who.cred.gid,
            spec,
            created: self.now,
            pending: None,
            fired_count: 0,
        };
        self.emit(Event::Trigger(TriggerEvent::Set(Box::new(trigger))));
        if let Some(pending) = initial_pending {
            self.emit(Event::Trigger(TriggerEvent::Armed { id, pending }));
        }
        self.arm_triggers();
        Reply::TriggerSet(id)
    }

    /// Clears one or more triggers authorized for `who`, establishing the clear fence.
    pub(super) fn clear_trigger(&mut self, who: &Caller, clear: TriggerClear) -> Reply {
        if clear.id.is_none() && clear.job.is_none() && clear.uid.is_none() {
            return Reply::Refused(ApiError::new(
                ErrorCode::Invalid,
                "at least one of --id, --jobid, or --user is required",
            ));
        }

        let op = self.trigger_operator(who);
        let confined = Self::trigger_confined(who);
        if let Some(target_uid) = clear.uid
            && !op
            && target_uid != who.cred.uid
        {
            return Reply::Refused(ErrorCode::AccessDenied.into());
        }

        let to_clear: Vec<TriggerId> = if let Some(id) = clear.id {
            let Some(trigger) = self.st.triggers.get(id) else {
                return Reply::Refused(ApiError::new(
                    ErrorCode::Invalid,
                    format!("trigger {id} not found"),
                ));
            };
            if !op && trigger.uid != who.cred.uid {
                return Reply::Refused(ErrorCode::AccessDenied.into());
            }
            if confined && !self.trigger_in_reach(who, trigger) {
                return Reply::Refused(ErrorCode::AccessDenied.into());
            }
            if let Some(job_filter) = clear.job
                && !matches!(trigger.spec.target, TriggerTarget::Job { job, .. } if job == job_filter)
            {
                return Reply::Refused(ApiError::new(
                    ErrorCode::Invalid,
                    format!("trigger {id} does not match job {job_filter}"),
                ));
            }
            if let Some(uid_filter) = clear.uid
                && trigger.uid != uid_filter
            {
                return Reply::Refused(ApiError::new(
                    ErrorCode::Invalid,
                    format!("trigger {id} does not match uid {uid_filter}"),
                ));
            }
            vec![id]
        } else {
            let matched: Vec<TriggerId> = self
                .st
                .triggers
                .iter()
                .filter(|(_, t)| {
                    let job_ok = clear.job.is_none_or(
                        |j| matches!(t.spec.target, TriggerTarget::Job { job, .. } if job == j),
                    );
                    let uid_ok = clear.uid.is_none_or(|u| t.uid == u);
                    let owner_ok = op || t.uid == who.cred.uid;
                    let reach_ok = !confined || self.trigger_in_reach(who, t);
                    job_ok && uid_ok && owner_ok && reach_ok
                })
                .map(|(&id, _)| id)
                .collect();
            if matched.is_empty()
                && !op
                && let Some(job_id) = clear.job
            {
                let foreign_job = self
                    .st
                    .jobs
                    .get(job_id)
                    .is_some_and(|j| j.spec.cred.uid != who.cred.uid);
                let foreign_trigger = self.st.triggers.iter().any(|(_, t)| {
                    matches!(t.spec.target, TriggerTarget::Job { job, .. } if job == job_id)
                        && t.uid != who.cred.uid
                });
                if foreign_job || foreign_trigger {
                    return Reply::Refused(ErrorCode::AccessDenied.into());
                }
            }
            matched
        };

        for id in to_clear {
            self.emit(Event::Trigger(TriggerEvent::Cleared(id)));
        }
        self.arm_triggers();
        Reply::Failed(Vec::new())
    }

    /// Arms matching reactive job triggers on a final transition and disarms stale `--time` triggers.
    pub(super) fn observe_job_event(&mut self, job: JobId, state: JobState) {
        if !state.is_final() {
            return;
        }
        let mut disarm = Vec::new();
        let mut arm = Vec::new();
        for (&id, trigger) in self.st.triggers.iter() {
            let TriggerTarget::Job {
                job: target_job,
                event,
            } = trigger.spec.target
            else {
                continue;
            };
            if target_job != job {
                continue;
            }
            if event == JobTrigger::Time {
                if trigger.pending.is_some() {
                    disarm.push(id);
                }
                continue;
            }
            if matches_job_event(event, state) && trigger.pending.is_none() {
                let due = (self.now + trigger.spec.offset).max(self.now);
                arm.push((
                    id,
                    PendingFire {
                        due,
                        subject: job.to_string(),
                    },
                ));
            }
        }
        for id in disarm {
            self.emit(Event::Trigger(TriggerEvent::Disarmed(id)));
        }
        for (id, pending) in arm {
            self.emit(Event::Trigger(TriggerEvent::Armed { id, pending }));
        }
        self.arm_triggers();
    }

    /// Arms matching node triggers on a strict administrative edge transition.
    pub(super) fn observe_node_transition(
        &mut self,
        node: NodeIdx,
        old_admin: NodeAdmin,
        new_admin: NodeAdmin,
    ) {
        if old_admin == new_admin {
            return;
        }
        let silent = self
            .st
            .nodes
            .get(node.idx())
            .and_then(|n| n.status.reason.as_ref())
            .is_some_and(|r| r.silent);
        let empty = self
            .on_node
            .get(node.idx())
            .is_some_and(std::collections::BTreeSet::is_empty);

        let mut events = Vec::with_capacity(2);
        match new_admin {
            NodeAdmin::Down => {
                events.push(NodeTrigger::Down);
                if silent {
                    events.push(NodeTrigger::Fail);
                }
            }
            NodeAdmin::Quarantine => {
                events.push(NodeTrigger::Down);
                events.push(NodeTrigger::Fail);
            }
            NodeAdmin::Drain => {
                events.push(NodeTrigger::Drain);
                if empty {
                    events.push(NodeTrigger::Drained);
                }
            }
            NodeAdmin::Up => events.push(NodeTrigger::Up),
            NodeAdmin::Soak => {}
        }
        if !events.is_empty() {
            self.arm_node_events(node, &events);
        }
    }

    /// Arms `Drained` triggers when the last running job leaves a draining node.
    pub(super) fn observe_node_drained(&mut self, node: NodeIdx) {
        let draining = self
            .st
            .nodes
            .get(node.idx())
            .is_some_and(|n| n.status.admin == NodeAdmin::Drain);
        let empty = self
            .on_node
            .get(node.idx())
            .is_some_and(std::collections::BTreeSet::is_empty);
        if draining && empty {
            self.arm_node_events(node, &[NodeTrigger::Drained]);
        }
    }

    fn arm_node_events(&mut self, node: NodeIdx, events: &[NodeTrigger]) {
        let Some(node_name) = self.st.node_names.get(node.idx()).cloned() else {
            return;
        };
        let to_arm: Vec<(TriggerId, PendingFire)> = self
            .st
            .triggers
            .iter()
            .filter_map(|(&id, trigger)| {
                if trigger.pending.is_some() {
                    return None;
                }
                let TriggerTarget::Node {
                    node: ref target_node,
                    event,
                } = trigger.spec.target
                else {
                    return None;
                };
                if !events.contains(&event) {
                    return None;
                }
                let matches = target_node
                    .as_deref()
                    .is_none_or(|name| self.node_ids.get(name).copied() == Some(node));
                if !matches {
                    return None;
                }
                let due = (self.now + trigger.spec.offset).max(self.now);
                Some((
                    id,
                    PendingFire {
                        due,
                        subject: node_name.clone(),
                    },
                ))
            })
            .collect();
        for (id, pending) in to_arm {
            self.emit(Event::Trigger(TriggerEvent::Armed { id, pending }));
        }
        self.arm_triggers();
    }

    /// Recomputes `--time` trigger schedules after start, suspend, resume, requeue, or limit change.
    pub(super) fn reschedule_job_triggers(&mut self, job_id: JobId) {
        let running = self
            .st
            .jobs
            .get(job_id)
            .filter(|j| j.end.is_none() && j.ending.is_none() && j.state == JobState::Running)
            .and_then(|j| Some((j.start?, j.suspended_for, j.limit)));

        let mut changes = Vec::new();
        for (&id, trigger) in self.st.triggers.iter() {
            let TriggerTarget::Job {
                job,
                event: JobTrigger::Time,
            } = trigger.spec.target
            else {
                continue;
            };
            if job != job_id {
                continue;
            }
            let desired = running.and_then(|(start, suspended_for, limit)| {
                job_time_due(start, suspended_for, limit, trigger.spec.offset)
            });
            match (&trigger.pending, desired) {
                (Some(_), None) => changes.push(TriggerEvent::Disarmed(id)),
                (Some(existing), Some(due)) if existing.due != due => {
                    changes.push(TriggerEvent::Armed {
                        id,
                        pending: PendingFire {
                            due,
                            subject: job_id.to_string(),
                        },
                    });
                }
                (None, Some(due)) if trigger.fired_count == 0 || due > self.now => {
                    changes.push(TriggerEvent::Armed {
                        id,
                        pending: PendingFire {
                            due,
                            subject: job_id.to_string(),
                        },
                    });
                }
                (Some(_) | None, Some(_)) | (None, None) => {}
            }
        }
        for event in changes {
            self.emit(Event::Trigger(event));
        }
        self.arm_triggers();
    }

    /// Emits `TriggerEvent::Fired` and post-commit `Effect::Trigger` for all due armed triggers.
    pub(super) fn fire_triggers(&mut self) {
        let due: Vec<(TriggerId, FiredTrigger, bool)> = self
            .st
            .triggers
            .iter()
            .filter_map(|(&id, trigger)| {
                let pending = trigger.pending.as_ref()?;
                if pending.due > self.now {
                    return None;
                }
                let fired = FiredTrigger {
                    id,
                    uid: trigger.uid,
                    gid: trigger.gid,
                    program: trigger.spec.program.clone(),
                    subject: pending.subject.clone(),
                    at: self.now,
                };
                Some((id, fired, !trigger.spec.perm))
            })
            .collect();

        for (id, fired, remove) in due {
            if self.out.fatal.is_some() {
                break;
            }
            if self.st.triggers.get(id).is_none_or(|t| t.pending.is_none()) {
                continue;
            }
            self.emit(Event::Trigger(TriggerEvent::Fired {
                id,
                at: self.now,
                remove,
            }));
            if self.out.fatal.is_none() {
                self.effect(Effect::Trigger(Box::new(fired)));
            }
        }
        self.arm_triggers();
    }

    /// Maintains a single global `Timer::Trigger` set to the earliest pending trigger due time.
    pub(super) fn arm_triggers(&mut self) {
        self.timers.retain(|&(_, timer)| timer != Timer::Trigger);
        let next = self
            .st
            .triggers
            .iter()
            .filter_map(|(_, t)| t.pending.as_ref().map(|p| p.due))
            .min();
        if let Some(due) = next {
            self.timer(due.max(self.now), Timer::Trigger);
        }
    }

    /// Returns triggers visible to `who` matching `filter`. Non-operators see only their own.
    #[must_use]
    pub fn filter_triggers(&self, who: &Caller, filter: &TriggerFilter) -> Vec<TriggerView> {
        let op = self.trigger_operator(who);
        let confined = Self::trigger_confined(who);
        let effective_uid = if op {
            filter.uid
        } else {
            if let Some(req_uid) = filter.uid
                && req_uid != who.cred.uid
            {
                return Vec::new();
            }
            Some(who.cred.uid)
        };

        self.st
            .triggers
            .iter()
            .filter(|(_, t)| {
                let id_ok = filter.id.is_none_or(|id| t.id == id);
                let uid_ok = effective_uid.is_none_or(|u| t.uid == u);
                let job_ok = filter.job.is_none_or(
                    |j| matches!(t.spec.target, TriggerTarget::Job { job, .. } if job == j),
                );
                let reach_ok = !confined || self.trigger_in_reach(who, t);
                id_ok && uid_ok && job_ok && reach_ok
            })
            .map(|(_, t)| t.view())
            .collect()
    }

    fn trigger_in_reach(&self, who: &Caller, trigger: &Trigger) -> bool {
        match trigger.spec.target {
            TriggerTarget::Job { job, .. } => self
                .st
                .jobs
                .get(job)
                .is_some_and(|j| self.is_in_reach(who, j)),
            TriggerTarget::Node { .. } => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cluster::{ClusterConfig, NodeConfig, PartitionConfig};
    use crate::machine::Input;
    use crate::msg::{Hardware, JobChange, NodeHello, NodeStatus, Request};
    use crate::spec::{Cred, JobSpec, MemReq, Resources};
    use crate::state::State;
    use crate::trigger::TriggerSpec;

    const USER: u32 = 1000;
    const OTHER: u32 = 1001;
    const ROOT: u32 = 0;

    struct Rig {
        core: Core,
        now: i64,
        log: Vec<Event>,
        effects: Vec<Effect>,
        initial: State,
    }

    impl Rig {
        fn new() -> Self {
            let names = vec!["n0".to_owned(), "n1".to_owned()];
            let cfg = ClusterConfig {
                name: "test".into(),
                nodes: names
                    .iter()
                    .map(|n| NodeConfig::simple(n, 8, 1, 16_384))
                    .collect(),
                partitions: vec![PartitionConfig::simple("main", names)],
                ..ClusterConfig::default()
            };
            let mut rig = Self {
                core: Core::new(cfg, State::default(), Time(0)),
                now: 0,
                log: Vec::new(),
                effects: Vec::new(),
                initial: State::default(),
            };
            rig.flush();
            let hw = Hardware {
                sockets: 1,
                cores_per_socket: 8,
                threads_per_core: 1,
                mem_mb: 16_384,
                ..Hardware::default()
            };
            for i in 0_u32..2 {
                rig.core.handle(
                    Time(0),
                    Input::Hello {
                        conn: crate::ids::ConnId(100 + u64::from(i)),
                        hello: Box::new(NodeHello {
                            name: format!("n{i}"),
                            version: String::new(),
                            epoch: [1; 16],
                            hardware: hw.clone(),
                            running: Vec::new(),
                            finished: Vec::new(),
                        }),
                    },
                );
                rig.flush();
            }
            rig.effects.clear();
            rig
        }

        fn flush(&mut self) {
            self.core.settle(Time(self.now));
            let out = self.core.take();
            assert_eq!(out.fatal, None);
            self.log.extend(out.events);
            self.effects.extend(out.effects);
            let mut replayed = self.initial.clone();
            for event in &self.log {
                assert!(replayed.apply(event).is_ok());
            }
            assert_eq!(replayed.triggers, self.core.state().triggers);
        }

        fn caller(uid: u32) -> Caller {
            Caller::from(Cred {
                uid,
                gid: uid,
                groups: vec![uid],
            })
        }

        fn submit(&mut self, uid: u32, limit_secs: i64) -> JobId {
            let spec = JobSpec {
                name: "j".into(),
                limit: Some(Span::from_secs(limit_secs)),
                res: Resources {
                    ntasks: Some(1),
                    cpus_per_task: Some(1),
                    mem: Some(MemReq::PerNode(512)),
                    nodelist: vec!["n0".into()],
                    ..Resources::default()
                },
                ..JobSpec::default()
            };
            self.core.handle(
                Time(self.now),
                Input::Request {
                    conn: crate::ids::ConnId(1),
                    caller: Self::caller(uid),
                    request: Request::Submit(Box::new(spec)),
                },
            );
            self.flush();
            let job = self.effects.iter().rev().find_map(|e| match e {
                Effect::Reply(_, Reply::Submitted { job, .. }) => Some(*job),
                _ => None,
            });
            assert!(job.is_some());
            job.unwrap_or(JobId(0))
        }

        fn set_job(
            &mut self,
            who: &Caller,
            job: JobId,
            event: JobTrigger,
            offset: i64,
            perm: bool,
        ) -> Reply {
            let input = TriggerInput {
                spec: TriggerSpec {
                    target: TriggerTarget::Job { job, event },
                    offset: Span::from_secs(offset),
                    program: "/usr/local/bin/notify".into(),
                    perm,
                },
            };
            let reply = self.core.set_trigger(who, input);
            self.flush();
            reply
        }

        fn set_node(
            &mut self,
            who: &Caller,
            node: Option<&str>,
            event: NodeTrigger,
            offset: i64,
            perm: bool,
        ) -> Reply {
            let input = TriggerInput {
                spec: TriggerSpec {
                    target: TriggerTarget::Node {
                        node: node.map(str::to_owned),
                        event,
                    },
                    offset: Span::from_secs(offset),
                    program: "/usr/local/bin/page".into(),
                    perm,
                },
            };
            let reply = self.core.set_trigger(who, input);
            self.flush();
            reply
        }

        fn fired_effects(&mut self) -> Vec<FiredTrigger> {
            let all = std::mem::take(&mut self.effects);
            all.into_iter()
                .filter_map(|e| match e {
                    Effect::Trigger(f) => Some(*f),
                    _ => None,
                })
                .collect()
        }

        fn set_node_admin(&mut self, node: NodeIdx, admin: NodeAdmin, silent: bool) {
            let old = self.core.st.nodes[node.idx()].status.admin;
            let status = NodeStatus {
                admin,
                reason: (admin != NodeAdmin::Up).then(|| crate::msg::NodeReason {
                    text: "test".into(),
                    uid: ROOT,
                    at: Time(self.now),
                    silent,
                }),
            };
            self.core.emit(Event::NodeSet {
                node,
                status,
                at: Some(Time(self.now)),
            });
            self.core.observe_node_transition(node, old, admin);
            self.flush();
        }
    }

    #[test]
    fn auth_rules_for_job_and_node_triggers() {
        let mut rig = Rig::new();
        let job = rig.submit(USER, 600);

        // Job trigger: owner & operator ok, other & guest denied.
        assert!(matches!(
            rig.set_job(&Rig::caller(OTHER), job, JobTrigger::Fini, 0, false),
            Reply::Refused(e) if e.code == ErrorCode::AccessDenied
        ));
        let mut guest_root = Rig::caller(ROOT);
        guest_root.guest = true;
        assert!(matches!(
            rig.set_job(&guest_root, job, JobTrigger::Fini, 0, false),
            Reply::Refused(e) if e.code == ErrorCode::AccessDenied
        ));
        assert!(matches!(
            rig.set_job(&Rig::caller(USER), job, JobTrigger::Fini, 0, false),
            Reply::TriggerSet(TriggerId(1))
        ));
        assert!(matches!(
            rig.set_job(&Rig::caller(ROOT), job, JobTrigger::Fail, 0, false),
            Reply::TriggerSet(TriggerId(2))
        ));
        assert!(matches!(
            rig.set_job(&Rig::caller(USER), JobId(999), JobTrigger::Fini, 0, false),
            Reply::Refused(e) if e.code == ErrorCode::InvalidJobId
        ));

        // Node trigger: operator only, non-guest, non-scoped, valid node.
        assert!(matches!(
            rig.set_node(&Rig::caller(USER), Some("n0"), NodeTrigger::Down, 0, false),
            Reply::Refused(e) if e.code == ErrorCode::AccessDenied
        ));
        assert!(matches!(
            rig.set_node(&guest_root, Some("n0"), NodeTrigger::Down, 0, false),
            Reply::Refused(e) if e.code == ErrorCode::AccessDenied
        ));
        let mut scoped_root = Rig::caller(ROOT);
        scoped_root.scope = Some("team".into());
        assert!(matches!(
            rig.set_node(&scoped_root, Some("n0"), NodeTrigger::Down, 0, false),
            Reply::Refused(e) if e.code == ErrorCode::AccessDenied
        ));
        let mut token_root = Rig::caller(ROOT);
        token_root.scoped_token = true;
        assert!(matches!(
            rig.set_node(&token_root, Some("n0"), NodeTrigger::Down, 0, false),
            Reply::Refused(e) if e.code == ErrorCode::AccessDenied
        ));
        assert!(matches!(
            rig.set_node(&Rig::caller(ROOT), Some("nope"), NodeTrigger::Down, 0, false),
            Reply::Refused(e) if e.code == ErrorCode::InvalidNodeName
        ));
        assert!(matches!(
            rig.set_node(&Rig::caller(ROOT), None, NodeTrigger::Down, 0, true),
            Reply::TriggerSet(TriggerId(3))
        ));
    }

    #[test]
    fn validation_and_per_user_bounds() {
        let mut rig = Rig::new();
        let job = rig.submit(USER, 600);

        for bad_prog in ["", "relative", "/usr/bin/a\0b", "/usr/bin/a\nb"] {
            let reply = rig.core.set_trigger(
                &Rig::caller(USER),
                TriggerInput {
                    spec: TriggerSpec {
                        target: TriggerTarget::Job {
                            job,
                            event: JobTrigger::Fini,
                        },
                        offset: Span::from_secs(0),
                        program: bad_prog.into(),
                        perm: false,
                    },
                },
            );
            assert!(matches!(reply, Reply::Refused(e) if e.code == ErrorCode::Invalid));
        }

        // --time requires offset <= 0; reactive events require offset >= 0.
        assert!(matches!(
            rig.set_job(&Rig::caller(USER), job, JobTrigger::Time, 5, false),
            Reply::Refused(e) if e.code == ErrorCode::Invalid
        ));
        assert!(matches!(
            rig.set_job(&Rig::caller(USER), job, JobTrigger::Fini, -5, false),
            Reply::Refused(e) if e.code == ErrorCode::Invalid
        ));

        for _ in 0..MAX_TRIGGERS_PER_USER {
            assert!(matches!(
                rig.set_job(&Rig::caller(USER), job, JobTrigger::Fini, 0, false),
                Reply::TriggerSet(_)
            ));
        }
        assert!(matches!(
            rig.set_job(&Rig::caller(USER), job, JobTrigger::Fini, 0, false),
            Reply::Refused(e) if e.code == ErrorCode::Invalid
        ));
        // Operator owns a separate quota.
        assert!(matches!(
            rig.set_job(&Rig::caller(ROOT), job, JobTrigger::Fini, 0, false),
            Reply::TriggerSet(_)
        ));
    }

    #[test]
    fn node_triggers_are_strictly_edge_triggered_and_drained() {
        let mut rig = Rig::new();
        let job = rig.submit(USER, 600);
        assert!(rig.core.on_node[0].contains(&job));

        assert!(matches!(
            rig.set_node(&Rig::caller(ROOT), Some("n0"), NodeTrigger::Down, 0, true),
            Reply::TriggerSet(TriggerId(1))
        ));
        assert!(matches!(
            rig.set_node(&Rig::caller(ROOT), Some("n0"), NodeTrigger::Drain, 0, true),
            Reply::TriggerSet(TriggerId(2))
        ));
        assert!(matches!(
            rig.set_node(
                &Rig::caller(ROOT),
                Some("n0"),
                NodeTrigger::Drained,
                0,
                true
            ),
            Reply::TriggerSet(TriggerId(3))
        ));
        assert!(matches!(
            rig.set_node(&Rig::caller(ROOT), Some("n0"), NodeTrigger::Up, 0, true),
            Reply::TriggerSet(TriggerId(4))
        ));

        // Up -> Drain while busy: only Drain fires.
        rig.set_node_admin(NodeIdx(0), NodeAdmin::Drain, false);
        rig.core.fire_triggers();
        rig.flush();
        let fired: Vec<_> = rig.fired_effects().into_iter().map(|f| f.id).collect();
        assert_eq!(fired, vec![TriggerId(2)]);

        // Drain -> Drain level repeat must NOT re-fire Drain.
        rig.set_node_admin(NodeIdx(0), NodeAdmin::Drain, false);
        rig.core.fire_triggers();
        rig.flush();
        assert_eq!(rig.fired_effects(), []);

        // Last job leaves draining node -> Drained fires.
        rig.core.on_node[0].remove(&job);
        rig.core.observe_node_drained(NodeIdx(0));
        rig.core.fire_triggers();
        rig.flush();
        let fired: Vec<_> = rig.fired_effects().into_iter().map(|f| f.id).collect();
        assert_eq!(fired, vec![TriggerId(3)]);

        // Drain -> Up -> Down -> Down.
        rig.set_node_admin(NodeIdx(0), NodeAdmin::Up, false);
        rig.core.fire_triggers();
        rig.flush();
        let fired: Vec<_> = rig.fired_effects().into_iter().map(|f| f.id).collect();
        assert_eq!(fired, vec![TriggerId(4)]);

        rig.set_node_admin(NodeIdx(0), NodeAdmin::Down, true);
        rig.core.fire_triggers();
        rig.flush();
        let fired: Vec<_> = rig.fired_effects().into_iter().map(|f| f.id).collect();
        assert_eq!(fired, vec![TriggerId(1)]);

        // Repeated Down -> Down must NOT re-fire even for permanent trigger.
        rig.set_node_admin(NodeIdx(0), NodeAdmin::Down, true);
        rig.core.fire_triggers();
        rig.flush();
        assert_eq!(rig.fired_effects(), []);
        assert_eq!(
            rig.core
                .state()
                .triggers
                .get(TriggerId(1))
                .map(|t| t.fired_count),
            Some(1)
        );
    }

    #[test]
    fn time_trigger_reschedules_on_suspend_resume_and_limit_change() {
        let mut rig = Rig::new();
        rig.now = 100_000;
        let job = rig.submit(USER, 600);
        // start = 100s, limit = 600s, offset = -60s => due = 640s.
        let reply = rig.set_job(&Rig::caller(USER), job, JobTrigger::Time, -60, true);
        assert!(matches!(reply, Reply::TriggerSet(_)));
        let Reply::TriggerSet(tid) = reply else {
            return;
        };
        assert_eq!(
            rig.core
                .state()
                .triggers
                .get(tid)
                .and_then(|t| t.pending.as_ref())
                .map(|p| p.due),
            Some(Time::from_secs(640))
        );

        // Suspend at 200s -> disarmed.
        rig.now = 200_000;
        rig.core.emit(Event::Suspended {
            job,
            at: Time(rig.now),
            cause: None,
        });
        rig.core.reschedule_job_triggers(job);
        rig.flush();
        assert_eq!(
            rig.core
                .state()
                .triggers
                .get(tid)
                .and_then(|t| t.pending.as_ref()),
            None
        );

        // Resume at 300s (suspended_for = 100s) => due = 740s.
        rig.now = 300_000;
        rig.core.emit(Event::Resumed {
            job,
            at: Time(rig.now),
        });
        rig.core.reschedule_job_triggers(job);
        rig.flush();
        assert_eq!(
            rig.core
                .state()
                .triggers
                .get(tid)
                .and_then(|t| t.pending.as_ref())
                .map(|p| p.due),
            Some(Time::from_secs(740))
        );

        // Shorten limit to 400s => due = 100 + 100 + 400 - 60 = 540s.
        rig.now = 310_000;
        rig.core.emit(Event::Changed {
            job,
            change: JobChange::Limit(Span::from_secs(400)),
            parts: None,
        });
        rig.core.reschedule_job_triggers(job);
        rig.flush();
        assert_eq!(
            rig.core
                .state()
                .triggers
                .get(tid)
                .and_then(|t| t.pending.as_ref())
                .map(|p| p.due),
            Some(Time::from_secs(540))
        );

        // Not due at 539s; fires at 540s.
        rig.now = 539_000;
        rig.core.fire_triggers();
        rig.flush();
        assert_eq!(rig.fired_effects(), []);

        rig.now = 540_000;
        rig.core.fire_triggers();
        rig.flush();
        let fired = rig.fired_effects();
        assert_eq!(fired.len(), 1);
        assert_eq!(fired[0].id, tid);
        assert_eq!(fired[0].uid, USER);
        assert_eq!(fired[0].subject, job.to_string());

        // Extending limit on a permanent trigger re-arms for the new future due time.
        rig.now = 545_000;
        rig.core.emit(Event::Changed {
            job,
            change: JobChange::Limit(Span::from_secs(500)),
            parts: None,
        });
        rig.core.reschedule_job_triggers(job);
        rig.flush();
        assert_eq!(
            rig.core
                .state()
                .triggers
                .get(tid)
                .and_then(|t| t.pending.as_ref())
                .map(|p| p.due),
            Some(Time::from_secs(640))
        );

        // Finishing early disarms pending Time trigger.
        rig.core.observe_job_event(job, JobState::Completed);
        rig.flush();
        assert_eq!(
            rig.core
                .state()
                .triggers
                .get(tid)
                .and_then(|t| t.pending.as_ref()),
            None
        );
    }

    #[test]
    fn clear_fence_prevents_pending_fire_and_respects_ownership() {
        let mut rig = Rig::new();
        let job = rig.submit(USER, 600);
        let reply = rig.set_job(&Rig::caller(USER), job, JobTrigger::Fini, 30, false);
        assert!(matches!(reply, Reply::TriggerSet(_)));
        let Reply::TriggerSet(user_tid) = reply else {
            return;
        };
        let reply = rig.set_job(&Rig::caller(ROOT), job, JobTrigger::Fini, 30, false);
        assert!(matches!(reply, Reply::TriggerSet(_)));
        let Reply::TriggerSet(op_tid) = reply else {
            return;
        };

        // Arm both via job completion.
        rig.core.observe_job_event(job, JobState::Completed);
        rig.flush();

        // Non-owner cannot clear operator trigger directly.
        assert!(matches!(
            rig.core.clear_trigger(
                &Rig::caller(USER),
                TriggerClear {
                    id: Some(op_tid),
                    ..TriggerClear::default()
                }
            ),
            Reply::Refused(e) if e.code == ErrorCode::AccessDenied
        ));

        // Non-owner clearing by jobid removes only their own trigger.
        assert_eq!(
            rig.core.clear_trigger(
                &Rig::caller(USER),
                TriggerClear {
                    job: Some(job),
                    ..TriggerClear::default()
                }
            ),
            Reply::Failed(Vec::new())
        );
        rig.flush();
        assert!(rig.core.state().triggers.get(user_tid).is_none());
        assert!(rig.core.state().triggers.get(op_tid).is_some());

        // Advance past due: only op trigger fires, cleared user trigger never fires.
        rig.now = 30_000;
        rig.core.fire_triggers();
        rig.flush();
        let fired: Vec<_> = rig.fired_effects().into_iter().map(|f| f.id).collect();
        assert_eq!(fired, vec![op_tid]);
        // One-shot trigger removed after firing.
        assert!(rig.core.state().triggers.get(op_tid).is_none());
    }

    #[test]
    fn filter_scoping_and_restart_recovery() {
        let mut rig = Rig::new();
        let job = rig.submit(USER, 600);
        let reply = rig.set_job(&Rig::caller(USER), job, JobTrigger::Time, -10, false);
        assert!(matches!(reply, Reply::TriggerSet(_)));
        let Reply::TriggerSet(t1) = reply else {
            return;
        };
        let reply = rig.set_node(&Rig::caller(ROOT), None, NodeTrigger::Down, 0, true);
        assert!(matches!(reply, Reply::TriggerSet(_)));
        let Reply::TriggerSet(t2) = reply else {
            return;
        };

        assert_eq!(
            rig.core
                .filter_triggers(&Rig::caller(USER), &TriggerFilter::default())
                .len(),
            1
        );
        assert_eq!(
            rig.core.filter_triggers(
                &Rig::caller(USER),
                &TriggerFilter {
                    uid: Some(ROOT),
                    ..TriggerFilter::default()
                }
            ),
            []
        );
        let mut scoped = Rig::caller(USER);
        scoped.scope = Some("other".into());
        assert_eq!(
            rig.core.filter_triggers(&scoped, &TriggerFilter::default()),
            []
        );
        assert_eq!(
            rig.core
                .filter_triggers(&Rig::caller(ROOT), &TriggerFilter::default())
                .len(),
            2
        );

        // Simulate controller restart with durable state.
        let snapshot = rig.core.state().clone();
        let cfg = rig.core.config().clone();
        let mut recovered = Core::new(cfg, snapshot, Time(590_000));
        recovered.arm_triggers();
        assert!(recovered.timers.contains(&(Time(590_000), Timer::Trigger)));
        recovered.fire_triggers();
        let out = recovered.take();
        let fired: Vec<_> = out
            .effects
            .into_iter()
            .filter_map(|e| match e {
                Effect::Trigger(f) => Some(f.id),
                _ => None,
            })
            .collect();
        assert_eq!(fired, vec![t1]);
        assert!(recovered.state().triggers.get(t1).is_none());
        assert!(recovered.state().triggers.get(t2).is_some());
        assert_eq!(recovered.state().triggers.next_id(), TriggerId(3));
    }

    #[test]
    fn job_fini_timeout_and_fail_event_matching() {
        assert!(matches_job_event(JobTrigger::Fini, JobState::Completed));
        assert!(!matches_job_event(JobTrigger::Timeout, JobState::Completed));
        assert!(!matches_job_event(JobTrigger::Fail, JobState::Completed));

        assert!(matches_job_event(JobTrigger::Fini, JobState::Timeout));
        assert!(matches_job_event(JobTrigger::Timeout, JobState::Timeout));
        assert!(matches_job_event(JobTrigger::Fail, JobState::Timeout));

        assert!(matches_job_event(JobTrigger::Fini, JobState::Failed));
        assert!(matches_job_event(JobTrigger::Fail, JobState::Failed));
        assert!(!matches_job_event(JobTrigger::Timeout, JobState::Failed));

        assert!(matches_job_event(JobTrigger::Fini, JobState::Cancelled));
        assert!(!matches_job_event(JobTrigger::Fail, JobState::Cancelled));
    }
}
