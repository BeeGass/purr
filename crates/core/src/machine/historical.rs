//! An isolated controller for fixed-admission archive experiments. Only the
//! scheduler and synthetic reports produce grants, releases and usage. There
//! is deliberately no way to retrieve launch, prolog, node or client effects.

use super::{Core, Timer};
use crate::acct::Change;
use crate::cluster::{ClusterConfig, NodeAdmin};
use crate::event::Event;
use crate::ids::{ConnId, JobId, NodeIdx, Run};
use crate::job::{EndCause, Exit, JobState, NodeEnd, Reason};
use crate::msg::{JobChange, Report};
use crate::state::{Inconsistent, State};
use crate::time::{Span, Time};

/// A private scheduler on the retained name registry. Use only with an
/// already validated historical queue. No configuration or job code runs.
pub struct Historical(Core);

impl Historical {
    /// Fixed demand on a new grant, capped by the granted wall time. A
    /// missing runtime consumes the full available limit. The second value
    /// means the model must report a timeout instead of the archived exit.
    #[must_use]
    pub fn release(start: Time, demand: Option<Span>, limit: Span) -> (Time, bool) {
        let ran = demand.unwrap_or(Span::UNLIMITED);
        (start + ran.min(limit), demand.is_none() || ran > limit)
    }

    /// Retain the prefix's owners. Presence and admin changes come from the
    /// archive. Connections, heartbeat timeouts and new probes cannot be inferred.
    #[must_use]
    pub fn new(mut cfg: ClusterConfig, state: State, now: Time) -> Self {
        cfg.params.node.soak = None;
        cfg.params.first_job = 1;
        let mut c = Core::new(cfg, state, now);
        c.timers.retain(|(_, timer)| {
            !matches!(
                timer,
                Timer::Silent(_) | Timer::Rested(_) | Timer::Orphan(_) | Timer::Scopes
            )
        });
        // Presence.due stays at the initial time: client absence must never
        // manufacture future scope lease expirations. Replay those explicitly.
        for (i, node) in c.st.nodes.iter().enumerate() {
            c.links[i].expected_until = now;
            if node.hardware.is_some() {
                c.links[i].conn = Some(ConnId(1 + i as u64));
            }
        }
        c.rebuild();
        c.reprioritize();
        Self(c)
    }

    /// Current alternative state, including actual alternative grants.
    #[must_use]
    pub const fn state(&self) -> &State {
        self.0.state()
    }

    /// Next scheduler wake-up even in an otherwise silent archive interval.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Time> {
        self.0.next_deadline()
    }

    /// Schedule a batch and discard all externally actionable effects.
    ///
    /// # Errors
    /// Returns [`Inconsistent`] if the state machine detected an internal contradiction.
    pub fn settle(&mut self, now: Time) -> Result<Vec<Event>, Inconsistent> {
        self.0.settle(now);
        let output = self.0.take();
        match output.fatal {
            Some(error) => Err(error),
            None => Ok(output.events),
        }
    }

    /// Apply one exogenous historical decision. Returns false when the
    /// addressed job or reservation no longer exists in this trajectory.
    /// Admissions retain their resolved request, ID, association and limits.
    ///
    /// # Errors
    /// Returns an error string when the event is unsupported, references an
    /// unregistered node or partition, violates lifecycle preconditions, or is derived.
    // GUARDRAIL-ALLOW(DESIGN-STRINGLY-ERR): owner=API-DESIGN reason=preserves cross-crate Result<_, String> contract
    pub fn input(&mut self, now: Time, event: &Event) -> Result<bool, String> {
        let c = &mut self.0;
        c.tick(now);
        match event {
            Event::Submitted {
                first,
                spec,
                tasks,
                parts,
                limit,
                at,
                ..
            } => {
                if first.0 < c.st.next_job
                    || first.0.checked_add(tasks.len().max(1) as u32).is_none()
                    || parts.iter().any(|p| p.idx() >= c.parts.len())
                    || spec.price().is_some()
                    || spec.dispatch.is_some()
                    || spec.service.is_some()
                {
                    return Err(format!("unsupported historical admission for job {first}"));
                }
                if spec
                    .scope
                    .as_deref()
                    .is_some_and(|path| c.st.scopes.ended(spec.cred.uid, path).is_some())
                {
                    return Err(format!(
                        "historical admission into an already ended scope for job {first}"
                    ));
                }
                let priority = c.priority(spec, parts, *limit, *at);
                c.emit(Event::Submitted {
                    first: *first,
                    spec: spec.clone(),
                    tasks: tasks.clone(),
                    parts: parts.clone(),
                    limit: *limit,
                    priority,
                    at: *at,
                });
                for id in (first.0..first.0 + tasks.len().max(1) as u32).map(JobId) {
                    if let Some(job) = c.job(id) {
                        c.count_job(&job, 1);
                        c.index_dependency(&job);
                        c.refresh(id);
                    }
                }
            }
            Event::NodeSeen { node, .. } | Event::NodeSet { node, .. } => {
                if node.idx() >= c.nodes.len() {
                    return Err("unregistered node index".into());
                }
                c.emit(event.clone());
                if matches!(event, Event::NodeSeen { .. }) {
                    c.links[node.idx()].conn = Some(ConnId(1 + u64::from(node.0)));
                    c.update_topology(*node);
                }
                c.update_usable(*node);
                if c.st.nodes[node.idx()].status.admin == NodeAdmin::Down {
                    c.fail_node(*node, "recorded downtime");
                }
            }
            Event::PartitionSet { part, state } => {
                let Some(slot) = c.parts.get_mut(part.idx()) else {
                    return Err("unregistered partition index".into());
                };
                if let Some(p) = slot {
                    p.state = *state;
                }
                c.emit(event.clone());
                c.rebuild();
            }
            Event::Held { job, hold, at } => {
                let Some(j) = c.st.jobs.get(*job).filter(|j| j.end.is_none()) else {
                    return Ok(false);
                };
                c.emit(Event::Held {
                    job: j.id,
                    hold: *hold,
                    at: Some(at.unwrap_or(now)),
                });
                c.refresh(*job);
            }
            Event::Changed { job, .. } => {
                let Some(j) = c.job(*job).filter(|j| j.end.is_none()) else {
                    return Ok(false);
                };
                if j.state != JobState::Pending {
                    return Err(format!(
                        "job {job} changed while running in the alternative"
                    ));
                }
                c.disarm_deadline(&j);
                c.emit(event.clone());
                c.rebuild();
                c.reprioritize();
            }
            Event::Reserved(_) => {
                c.emit(event.clone());
                c.turn_reservations();
            }
            Event::Unreserved(name) => {
                if !c.st.reservations.contains_key(name) {
                    return Ok(false);
                }
                c.emit(event.clone());
                c.rebuild();
            }
            Event::Accounts(change) if !matches!(**change, Change::Used(_)) => {
                c.change_accounts(vec![(**change).clone()]);
            }
            Event::ScopeOpened { uid, path, .. } => {
                if c.st.scopes.get(*uid, path).is_some() {
                    return Err("a scope was reused while still retained".into());
                }
                c.emit(event.clone());
            }
            Event::ScopeResumed { uid, path } => {
                if c.st.scopes.get(*uid, path).is_none() {
                    return Ok(false);
                }
                c.emit(event.clone());
                c.refresh_scope(*uid, path);
            }
            Event::ScopeEnded { uid, path, why, .. } => {
                if c.st.scopes.get(*uid, path).is_none() || c.st.scopes.ended(*uid, path).is_some()
                {
                    return Ok(false);
                }
                c.end_scope(*uid, path, *why);
            }
            Event::ScopesForgotten { uid, paths } => {
                if paths.iter().any(|p| c.st.scopes.ended(*uid, p).is_none()) {
                    return Err("recorded scope removal precedes the alternative end".into());
                }
                c.emit(event.clone());
            }
            Event::Ending {
                run,
                cause: EndCause::Cancelled(uid),
                ..
            }
            | Event::Finished {
                run,
                state: JobState::Cancelled,
                by: Some(uid),
                ..
            } => {
                let Some(j) = c
                    .job(run.job)
                    .filter(|j| j.run() == *run && j.end.is_none() && j.ending.is_none())
                else {
                    return Ok(false);
                };
                if j.holds_resources() {
                    c.end(&j, EndCause::Cancelled(*uid));
                } else {
                    c.finish_pending(&j, Some(*uid), Reason::None);
                }
            }
            _ => return Err("a derived event cannot be an input to continuous replay".into()),
        }
        Ok(true)
    }

    /// Finish the current grant on every remaining node. Late observations
    /// of an already revoked grant are inert. Only the final node reports the
    /// observed result, so partial reports cannot trigger an early retry.
    pub fn complete(
        &mut self,
        now: Time,
        run: Run,
        end: NodeEnd,
        exit: Exit,
        outcome: &[(String, String)],
    ) {
        let c = &mut self.0;
        c.tick(now);
        let Some(j) = c
            .job(run.job)
            .filter(|j| j.run() == run && j.holds_resources())
        else {
            return;
        };
        if !outcome.is_empty() && j.ending.is_none() {
            c.emit(Event::Changed {
                job: run.job,
                change: JobChange::Outcome(outcome.to_vec()),
                parts: None,
            });
        }
        let nodes: Vec<NodeIdx> = c.active_nodes(run.job);
        for (i, node) in nodes.into_iter().enumerate().rev() {
            let mut report = Report {
                run,
                ..Report::default()
            };
            if i == 0 {
                report.end = end;
                report.exit = exit;
            }
            c.node_done(node, report);
        }
    }
}
