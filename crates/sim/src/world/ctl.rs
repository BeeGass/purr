//! The controller process around the state machine, as the real one has to run it:
//!
//! - inputs are handled as they arrive and settled together a moment later;
//! - everything one settle made is one record of the log, so a crash keeps all of it or
//!   none of it;
//! - effects leave only once that record is durable, in the order they were made;
//! - a connection becomes a node's link when its `Accept` is carried out, and if it is
//!   gone by then the core is told so at once;
//! - the history holds a record for everything in the log, so it is brought up to date
//!   from the log after a crash.

use std::collections::{BTreeMap, VecDeque};

use purr_core::event::Event;
use purr_core::ids::{ConnId, JobId, NodeIdx};
use purr_core::job::{Job, NodeEnd, Reason};
use purr_core::machine::{Caller, Core, Effect, Input, Output};
use purr_core::msg::{CtlMsg, ErrorCode, GpuReport, JobChange, Launch, NodeMsg, Reply, Request};
use purr_core::scope::End;
use purr_core::spec::{Cred, DepTerm};
use purr_core::state::State;
use purr_core::time::{Span, Time};

use super::books::Books;
use super::reserve;
use super::{Action, Msg, World, check, trace};

/// What the controller knows of one of its connections.
#[derive(Clone, Copy, Debug)]
pub(super) enum Side {
    Client,
    /// A node daemon that has not been accepted yet.
    Joining,
    Node(NodeIdx),
}

#[derive(Debug, Default)]
struct Batch {
    events: Vec<Event>,
    effects: Vec<Effect>,
}

/// A running controller.
#[derive(Debug)]
pub(super) struct Ctl {
    pub(super) core: Core,
    grants: check::Grants,
    pub(super) conns: BTreeMap<ConnId, Side>,
    pub(super) link: BTreeMap<NodeIdx, ConnId>,
    /// The connections that have gone into a scope.
    confined: BTreeMap<ConnId, String>,
    batch: Batch,
    /// Written to the log but not yet durable.
    writing: VecDeque<Batch>,
    pub(super) log_free: Time,
    settle_due: bool,
    wake_at: Option<Time>,
    /// Every event applied as soon as it was made: what a recovery of all of them gives.
    pub(super) replay: State,
}

impl Ctl {
    pub(super) fn idle(&self) -> bool {
        !self.settle_due
            && self.writing.is_empty()
            && self.batch.events.is_empty()
            && self.batch.effects.is_empty()
    }
}

/// What survives the controller.
#[derive(Debug, Default)]
pub(super) struct Disk {
    /// A snapshot of the state after so many events.
    snapshot: Option<(Vec<u8>, usize)>,
    log: Vec<Event>,
    /// The log applied to an empty state, which is what a recovery must give.
    pub(super) state: State,
    /// The books as far as the log goes.
    books: Books,
}

impl World<'_> {
    pub(super) fn ctl_receive(&mut self, conn: ConnId, msg: Msg) {
        let Some(side) = self.ctl.as_ref().and_then(|c| c.conns.get(&conn).copied()) else {
            return;
        };
        match msg {
            Msg::Hello(hello) => self.input(Input::Hello { conn, hello }),
            Msg::Outdated(name) => {
                self.facts.knocked.insert(name.clone(), self.now);
                self.note(|| format!("ctl: turns {name} away on {conn}: another version"));
                self.input(Input::Outdated(name));
                let why = "another version".to_owned();
                self.send(conn, false, Msg::Ctl(Box::new(CtlMsg::Refused(why))));
                if let Some(ctl) = &mut self.ctl {
                    ctl.conns.remove(&conn);
                }
                self.ctl_closes(conn);
            }
            Msg::Node(msg) => {
                if let Side::Node(node) = side {
                    let ctl = self.ctl.as_ref();
                    let current = ctl.is_some_and(|c| c.link.get(&node) == Some(&conn));
                    match &msg {
                        NodeMsg::Gpus(report) if current => {
                            self.facts.reports.insert(node, GpuReport::clone(report));
                        }
                        NodeMsg::Report(report) if current && report.end == NodeEnd::Lost => {
                            self.facts.losing.insert(node, self.now);
                        }
                        NodeMsg::Report(_)
                        | NodeMsg::Unkillable(_)
                        | NodeMsg::Unfit(_)
                        | NodeMsg::Vitals { .. }
                        | NodeMsg::Gpus(_)
                        | NodeMsg::Probe(_)
                        | NodeMsg::Health(_, _)
                        | NodeMsg::GpuProfiles(_)
                        | NodeMsg::Placement(_)
                        | NodeMsg::Direct(_)
                        | NodeMsg::Delayed(_, _)
                        | NodeMsg::Reclaim(_)
                        | NodeMsg::CancelSeen(_)
                        | NodeMsg::RebootResult(_, _, _)
                        | NodeMsg::MemoryReleased(_) => {}
                    }
                    self.input(Input::Node { conn, node, msg });
                }
            }
            Msg::Request(cred, request) => self.ctl_request(conn, cred, request),
            Msg::Enter(cred, path, job) => self.ctl_enter(conn, cred, path, job),
            Msg::Ctl(_) | Msg::Reply(_) => {}
        }
    }

    fn caller(&self, conn: ConnId, cred: Cred) -> Caller {
        let scope = self.ctl.as_ref().and_then(|c| c.confined.get(&conn));
        Caller {
            scope: scope.cloned(),
            name: Some(crate::login_name(cred.uid)),
            ..cred.into()
        }
    }

    fn ctl_request(&mut self, conn: ConnId, cred: Cred, request: Request) {
        self.facts.asked(&request, &self.disk.state);
        self.note(|| format!("ctl: <- {conn} uid {} {}", cred.uid, trace::ask(&request)));
        let uid = cred.uid;
        let caller = self.caller(conn, cred);
        let confined = caller.scope.clone();
        self.input(Input::Request {
            conn,
            caller,
            request: request.clone(),
        });
        let Some(ctl) = &self.ctl else {
            return;
        };
        let reply = (ctl.batch.effects.iter().rev()).find_map(|e| match e {
            Effect::Reply(to, reply) if *to == conn => Some(reply),
            Effect::Reply(_, _)
            | Effect::Accept(_, _)
            | Effect::Refuse(_, _)
            | Effect::ToNode(_, _)
            | Effect::Launch { .. }
            | Effect::History(_)
            | Effect::Prolog(_)
            | Effect::Epilog(_)
            | Effect::Log(_)
            | Effect::Trigger(_)
            | Effect::NodeHistory(_) => None,
        });
        let Some(reply) = reply.cloned() else {
            return;
        };
        // What a scope was given, somebody outside of it gave: it cannot begin anew or go on
        // after failing on its own word.
        let from_inside = match &request {
            Request::OpenScope { path, .. } | Request::ResumeScope(path)
                if confined.as_ref() == Some(path)
                    && matches!(&reply, Reply::Failed(list) if list.is_empty()) =>
            {
                Some(path.clone())
            }
            Request::Submit(_)
            | Request::TestSubmit(_)
            | Request::Cancel { .. }
            | Request::Hold { .. }
            | Request::Release(_)
            | Request::Requeue { .. }
            | Request::Suspend { .. }
            | Request::Update { .. }
            | Request::UpdateNode { .. }
            | Request::UpdatePartition { .. }
            | Request::Watch(_)
            | Request::Reattach(_)
            | Request::Relinquish { .. }
            | Request::OpenScope { .. }
            | Request::EndScope(_)
            | Request::ResumeScope(_)
            | Request::Reserve(_)
            | Request::Unreserve(_)
            | Request::Account { .. }
            | Request::Undo(_)
            | Request::Work { .. }
            | Request::Group(_)
            | Request::Service(_, _)
            | Request::Sweep { .. }
            | Request::Federation(_)
            | Request::Top(_)
            | Request::Reboot(_, _)
            | Request::SetCrontab(_)
            | Request::RemoveCrontab(_)
            | Request::SetTrigger(_)
            | Request::ClearTrigger(_)
            | Request::UpdatePartitionConfig { .. } => None,
        };
        match &reply {
            Reply::Submitted { known: true, .. } => {
                *self.counts.entry("jobs answered by their key").or_insert(0) += 1;
            }
            Reply::Refused(e) if let Some(what) = refusal(e.code) => {
                *self.counts.entry(what).or_insert(0) += 1;
            }
            Reply::Reserved(_) => *self.counts.entry("reservations made").or_insert(0) += 1,
            Reply::Submitted { .. }
            | Reply::Refused(_)
            | Reply::Estimate { .. }
            | Reply::Failed(_)
            | Reply::Event(_)
            | Reply::Accounted(_)
            | Reply::Undone { .. }
            | Reply::Service(_)
            | Reply::Sweep(_)
            | Reply::Dispatch(_)
            | Reply::Federation(_)
            | Reply::Artifact(_, _)
            | Reply::TriggerSet(_) => {}
        }
        if let Err(e) = self
            .books
            .answered(&ctl.replay, conn, uid, &request, &reply, self.now)
        {
            self.fail(e);
        }
        self.note_ignored(&request, &reply);
        if let Some(path) = from_inside {
            self.fail(format!(
                "scope {path} was opened or resumed from inside of it"
            ));
        }
    }

    /// As the daemon does it: ask the core whether the connection may, then tell it that
    /// somebody is there. A connection that is refused is not listened to any more.
    fn ctl_enter(&mut self, conn: ConnId, cred: Cred, path: String, job: Option<JobId>) {
        let uid = cred.uid;
        let caller = self.caller(conn, cred);
        let Some(ctl) = &mut self.ctl else {
            return;
        };
        if let Err(why) = ctl.core.may_enter(&caller, &path) {
            ctl.conns.remove(&conn);
            self.note(|| format!("ctl: does not let {conn} into {path}: {why}"));
            return self.send(conn, false, Msg::Reply(Box::new(Reply::Refused(why))));
        }
        ctl.confined.insert(conn, path.clone());
        self.books.entered(&ctl.replay, conn, uid, &path, job);
        self.note(|| format!("ctl: {conn} of uid {uid} goes into {path}, in job {job:?}"));
        self.input(Input::Entered {
            conn,
            uid,
            path,
            job,
        });
        let done = Reply::Failed(Vec::new());
        self.send(conn, false, Msg::Reply(Box::new(done)));
    }

    pub(super) fn ctl_notice(&mut self, conn: ConnId) {
        let Some(ctl) = &mut self.ctl else {
            return;
        };
        match ctl.conns.remove(&conn) {
            Some(Side::Node(node)) => {
                if ctl.link.get(&node) == Some(&conn) {
                    ctl.link.remove(&node);
                }
                self.note(|| format!("ctl: lost the link to {node} on {conn}"));
                self.input(Input::NodeLost { conn, node });
            }
            Some(Side::Client) => {
                ctl.confined.remove(&conn);
                self.books.closed(&ctl.replay, conn, self.now);
                self.note(|| format!("ctl: {conn} closed"));
                self.input(Input::Closed(conn));
            }
            Some(Side::Joining) | None => {}
        }
    }

    pub(super) fn input(&mut self, input: Input) {
        let now = self.now;
        let Some(ctl) = &mut self.ctl else {
            return;
        };
        self.facts.disturbed |= !matches!(
            input,
            Input::Request { .. } | Input::Closed(_) | Input::Entered { .. }
        );
        let reload = matches!(input, Input::Configured(_));
        ctl.core.handle(now, input);
        let out = ctl.core.take();
        self.absorb(out, reload);
        let delay = Span(self.rng.range(0, 3));
        let life = self.life;
        if let Some(ctl) = &mut self.ctl
            && !ctl.settle_due
        {
            ctl.settle_due = true;
            self.later(delay, Action::Settle(life));
        }
    }

    /// Takes over what the core just produced, holding every event to the promises.
    fn absorb(&mut self, out: Output, reload: bool) {
        if let Some(why) = out.fatal {
            return self.fail(format!("the core gave up: {why}"));
        }
        for event in &out.events {
            self.note(|| format!("ctl: {}", trace::event(event)));
            if let Event::NodeSeen { node, .. } = event {
                self.facts.losing.remove(node);
            }
            let Some(ctl) = &mut self.ctl else {
                return;
            };
            // A requeue of a job that is over, and when that job had last been queued.
            let was_over = match event {
                Event::Requeued { run, .. } => (ctl.replay.jobs.get(run.job))
                    .filter(|j| j.end.is_some())
                    .map(|j| j.submit),
                Event::Named(_, _)
                | Event::Submitted { .. }
                | Event::Started { .. }
                | Event::Ending { .. }
                | Event::NodeDone { .. }
                | Event::Finished { .. }
                | Event::Held { .. }
                | Event::Changed { .. }
                | Event::Suspended { .. }
                | Event::Resumed { .. }
                | Event::Purged(_)
                | Event::NodeSet { .. }
                | Event::NodeSeen { .. }
                | Event::PartitionSet { .. }
                | Event::Reprioritized(_)
                | Event::Layouts(_)
                | Event::ScopeOpened { .. }
                | Event::ScopeEnded { .. }
                | Event::ScopeResumed { .. }
                | Event::ScopeSpent { .. }
                | Event::ScopesForgotten { .. }
                | Event::Reserved(_)
                | Event::Unreserved(_)
                | Event::Accounts(_)
                | Event::Relicensed { .. }
                | Event::Undone { .. }
                | Event::Work { .. }
                | Event::Service(_)
                | Event::Sweep { .. }
                | Event::GpuProfile { .. }
                | Event::PowerProfile { .. }
                | Event::Routed { .. }
                | Event::Artifact(_)
                | Event::Phase { .. }
                | Event::Accrual(_)
                | Event::Eligible { .. }
                | Event::Mail(_)
                | Event::Reboot(_, _)
                | Event::MemoryReleased(_, _)
                | Event::Crontab(_)
                | Event::Trigger(_)
                | Event::SuspendUpdated { .. }
                | Event::EpochFence { .. }
                | Event::DynamicNode(_)
                | Event::Ecosystem(_)
                | Event::JobResized { .. }
                | Event::PartitionConfigUpdated { .. } => None,
            };
            let prior = match event {
                Event::Relicensed { job, .. } if reload => {
                    ctl.replay.jobs.get(*job).and_then(|j| j.alloc.clone())
                }
                Event::Named(_, _)
                | Event::Submitted { .. }
                | Event::Started { .. }
                | Event::Ending { .. }
                | Event::NodeDone { .. }
                | Event::Finished { .. }
                | Event::Requeued { .. }
                | Event::Held { .. }
                | Event::Changed { .. }
                | Event::Suspended { .. }
                | Event::Resumed { .. }
                | Event::Purged(_)
                | Event::NodeSet { .. }
                | Event::NodeSeen { .. }
                | Event::PartitionSet { .. }
                | Event::Reprioritized(_)
                | Event::Layouts(_)
                | Event::ScopeOpened { .. }
                | Event::ScopeEnded { .. }
                | Event::ScopeResumed { .. }
                | Event::ScopeSpent { .. }
                | Event::ScopesForgotten { .. }
                | Event::Reserved(_)
                | Event::Unreserved(_)
                | Event::Accounts(_)
                | Event::Relicensed { .. }
                | Event::Undone { .. }
                | Event::Work { .. }
                | Event::Service(_)
                | Event::Sweep { .. }
                | Event::GpuProfile { .. }
                | Event::PowerProfile { .. }
                | Event::Routed { .. }
                | Event::Artifact(_)
                | Event::Phase { .. }
                | Event::Accrual(_)
                | Event::Eligible { .. }
                | Event::Mail(_)
                | Event::Reboot(_, _)
                | Event::MemoryReleased(_, _)
                | Event::Crontab(_)
                | Event::Trigger(_)
                | Event::SuspendUpdated { .. }
                | Event::EpochFence { .. }
                | Event::DynamicNode(_)
                | Event::Ecosystem(_)
                | Event::JobResized { .. }
                | Event::PartitionConfigUpdated { .. } => None,
            };
            self.books.before_requeue(&ctl.replay, event);
            if let Err(e) = ctl.replay.apply(event) {
                return self.fail(e.to_string());
            }
            if let Err(e) = ctl.grants.published(event) {
                return self.fail(e);
            }
            let now = self.now;
            if let Err(e) =
                check::decision(&ctl.core, &ctl.replay, &self.facts, &self.books, now, event)
            {
                self.fail(e);
            }
            if self.setup.accounting
                && let Some(ctl) = &self.ctl
                && let Err(e) = check::within_limits(&ctl.core, &ctl.replay, event)
            {
                self.fail(e);
            }
            let Some(ctl) = &self.ctl else {
                return;
            };
            if let Err(e) = check::handed_out(&ctl.core, &ctl.replay, now, event, prior.as_deref())
            {
                self.fail(e);
            }
            let patience = self.patience();
            let Some(ctl) = &self.ctl else {
                return;
            };
            let placed = match event {
                Event::Started {
                    run, part, alloc, ..
                } => ctl.replay.jobs.get(run.job).map_or(Ok(()), |job| {
                    reserve::may_start(&ctl.core, &ctl.replay, now, job, *part, alloc, patience)
                }),
                Event::Submitted { spec, .. } => reserve::may_submit(&ctl.replay, spec),
                Event::Changed {
                    job,
                    change: JobChange::Reservation(_),
                    ..
                } => (ctl.replay.jobs.get(*job))
                    .map_or(Ok(()), |job| reserve::may_submit(&ctl.replay, &job.spec)),
                Event::Named(_, _)
                | Event::Ending { .. }
                | Event::NodeDone { .. }
                | Event::Finished { .. }
                | Event::Requeued { .. }
                | Event::Held { .. }
                | Event::Changed { .. }
                | Event::Suspended { .. }
                | Event::Resumed { .. }
                | Event::Purged(_)
                | Event::NodeSet { .. }
                | Event::NodeSeen { .. }
                | Event::PartitionSet { .. }
                | Event::Reprioritized(_)
                | Event::Layouts(_)
                | Event::ScopeOpened { .. }
                | Event::ScopeEnded { .. }
                | Event::ScopeResumed { .. }
                | Event::ScopeSpent { .. }
                | Event::ScopesForgotten { .. }
                | Event::Reserved(_)
                | Event::Unreserved(_)
                | Event::Accounts(_)
                | Event::Relicensed { .. }
                | Event::Undone { .. }
                | Event::Work { .. }
                | Event::Service(_)
                | Event::Sweep { .. }
                | Event::GpuProfile { .. }
                | Event::PowerProfile { .. }
                | Event::Routed { .. }
                | Event::Artifact(_)
                | Event::Phase { .. }
                | Event::Accrual(_)
                | Event::Eligible { .. }
                | Event::Mail(_)
                | Event::Reboot(_, _)
                | Event::MemoryReleased(_, _)
                | Event::Crontab(_)
                | Event::Trigger(_)
                | Event::SuspendUpdated { .. }
                | Event::EpochFence { .. }
                | Event::DynamicNode(_)
                | Event::Ecosystem(_)
                | Event::JobResized { .. }
                | Event::PartitionConfigUpdated { .. } => Ok(()),
            };
            let checked = placed
                .and_then(|()| {
                    let books = &self.books;
                    books.check(&ctl.core, &ctl.replay, now, event, was_over)
                })
                .and_then(|()| self.books.after_winning(&ctl.replay, event));
            let kept = self.config.params.keep_history;
            let is_over = |job: &Job| self.facts.is_over(job);
            self.books.record(&ctl.replay, event, kept, is_over);
            if let Err(e) = checked {
                self.fail(e);
            }
            self.facts.disturbed |= check::disturbs(event);
            if check::disturbs(event) && !matches!(event, Event::Requeued { .. }) {
                self.facts.held_up.clear();
            }
            self.check_overtaken(event);
            self.check_given_up(event);
            self.check_reopened(event);
            self.check_abandoned(event);
            self.check_silenced(event);
            self.tally(event);
            if prior.is_some() {
                self.count("budget rebindings");
            }
            // Time that a run is given while it is on, no reservation was told of.
            if let Event::Changed { job, change, .. } = event
                && matches!(change, JobChange::Limit(_))
                && let Some(job) = (self.ctl.as_ref()).and_then(|c| c.replay.jobs.get(*job))
                && job.holds_resources()
            {
                self.stretched.insert(job.run());
            }
        }
        if reload
            && let Some(ctl) = &self.ctl
            && let Err(e) = check::budgets::rebound(&ctl.core, &ctl.replay)
        {
            self.fail(e);
        }
        if let Some(ctl) = &mut self.ctl {
            ctl.batch.events.extend(out.events);
            ctl.batch.effects.extend(out.effects);
        }
    }

    fn asks_for_outcome(&self, job: JobId) -> bool {
        let ctl = self.ctl.as_ref();
        let job = ctl.and_then(|c| c.replay.jobs.get(job));
        let terms = job
            .into_iter()
            .flat_map(|j| j.spec.dependency.iter().flat_map(|d| &d.terms));
        terms.into_iter().any(|t| matches!(t, DepTerm::AfterIf(..)))
    }

    /// Counts what a history did with scopes, keys and tied jobs.
    fn tally(&mut self, event: &Event) {
        if let Event::Started { alloc, .. } = event
            && alloc
                .licenses
                .iter()
                .any(|(name, _)| name.starts_with(purr_core::budget::PREFIX))
        {
            self.count("budgeted starts");
        }
        let what = match event {
            Event::ScopeOpened { .. } => "scopes opened",
            Event::ScopeEnded { why, .. } => match why {
                End::LeaseExpired => "scopes whose lease ran out",
                End::Won(_) => "scopes won",
                End::Stopped(_) | End::Unused => "scopes ended by hand",
            },
            Event::ScopeResumed { .. } => "scopes resumed",
            Event::Undone { .. } => "cancellations taken back",
            Event::Changed {
                change: JobChange::Outcome(_),
                ..
            } => "outcomes recorded",
            Event::Started { run, .. } if self.asks_for_outcome(run.job) => {
                "jobs started on what another found"
            }
            Event::Submitted { spec, .. } if spec.tied => "tied jobs",
            Event::Submitted { spec, .. } if spec.scope.is_some() => "jobs of scopes",
            Event::Finished {
                reason: Reason::ScopeEnded,
                ..
            } => "jobs ended with their scope",
            Event::Finished {
                reason: Reason::ClientGone,
                ..
            } => "jobs ended with their clients",
            Event::Named(_, _)
            | Event::Submitted { .. }
            | Event::Started { .. }
            | Event::Ending { .. }
            | Event::NodeDone { .. }
            | Event::Finished { .. }
            | Event::Requeued { .. }
            | Event::Held { .. }
            | Event::Changed { .. }
            | Event::Suspended { .. }
            | Event::Resumed { .. }
            | Event::Purged(_)
            | Event::NodeSet { .. }
            | Event::NodeSeen { .. }
            | Event::PartitionSet { .. }
            | Event::Reprioritized(_)
            | Event::Layouts(_)
            | Event::ScopeSpent { .. }
            | Event::ScopesForgotten { .. }
            | Event::Reserved(_)
            | Event::Unreserved(_)
            | Event::Accounts(_)
            | Event::Relicensed { .. }
            | Event::Work { .. }
            | Event::Service(_)
            | Event::Sweep { .. }
            | Event::GpuProfile { .. }
            | Event::PowerProfile { .. }
            | Event::Routed { .. }
            | Event::Artifact(_)
            | Event::Phase { .. }
            | Event::Accrual(_)
            | Event::Eligible { .. }
            | Event::Mail(_)
            | Event::Reboot(_, _)
            | Event::MemoryReleased(_, _)
            | Event::Crontab(_)
            | Event::Trigger(_)
            | Event::SuspendUpdated { .. }
            | Event::EpochFence { .. }
            | Event::DynamicNode(_)
            | Event::Ecosystem(_)
            | Event::JobResized { .. }
            | Event::PartitionConfigUpdated { .. } => return,
        };
        self.count(what);
    }

    /// A run may be given up for lost although its processes live only if the controller
    /// cannot reach the node; those processes are then allowed to overlap the next
    /// attempt until the node is back.
    fn check_given_up(&mut self, event: &Event) {
        let Event::NodeDone { rank, report, .. } = event else {
            return;
        };
        if report.end != NodeEnd::Lost {
            return;
        }
        let Some(ctl) = &self.ctl else {
            return;
        };
        let job = ctl.replay.jobs.get(report.run.job);
        let node = job
            .and_then(|j| j.alloc.as_ref()?.nodes.get(*rank as usize))
            .map(|a| a.node);
        let Some(node) = node else {
            return;
        };
        let lives = (self.nodes.get(node.idx())).is_some_and(|n| n.procs.contains_key(&report.run));
        if !lives {
            return;
        }
        if ctl.core.link(node).is_some_and(|l| l.conn.is_some()) {
            let run = report.run;
            self.fail(format!("run {run} was given up on {node}, which is there"));
        } else {
            self.facts.strays.insert(report.run);
        }
    }

    pub(super) fn settle(&mut self) {
        let now = self.now;
        let Some(ctl) = &mut self.ctl else {
            return;
        };
        // At every beginning and end of a reservation the scheduler plans anew.
        if reserve::turned(&ctl.replay, self.settled_at, now) {
            self.facts.disturbed = true;
            self.facts.held_up.clear();
        }
        self.settled_at = now;
        ctl.settle_due = false;
        let mut checked = Ok(());
        ctl.core.settle_observed(now, |core, prior, order, starts| {
            if checked.is_ok() {
                checked = ctl.grants.pass(core, now, prior, order, starts);
            }
        });
        let out = ctl.core.take();
        if let Err(e) = checked {
            return self.fail(e);
        }
        self.absorb(out, false);
        if let Some(ctl) = &self.ctl
            && let Err(e) = ctl.grants.complete()
        {
            self.fail(e);
        }
        if let Some(ctl) = &self.ctl
            && let Err(e) = check::budgets::arriving(&ctl.core)
        {
            self.fail(e);
        }
        if self.setup.accounting
            && let Some(ctl) = &self.ctl
            && let Err(e) = check::counts_right(&ctl.core)
        {
            self.fail(e);
        }
        self.check_promise();
        self.check_owners();
        self.check_licensed();
        if let Some(ctl) = &self.ctl
            && let Err(e) = self.books.settled(&ctl.replay, now)
        {
            self.fail(e);
        }
        self.check_reservations();
        self.flush();
        self.set_wake();
    }

    /// Hands the batch to the log.
    fn flush(&mut self) {
        let slow = self.now < self.slow_log_until;
        let delay = Span(if slow {
            self.rng.range(100, 8_000)
        } else {
            self.rng.range(0, 3)
        });
        let (now, life) = (self.now, self.life);
        let Some(ctl) = &mut self.ctl else {
            return;
        };
        if ctl.batch.events.is_empty() && ctl.batch.effects.is_empty() {
            return;
        }
        let differs = (!ctl.batch.events.is_empty())
            .then(|| check::difference(&ctl.replay, ctl.core.state()))
            .flatten();
        let batch = std::mem::take(&mut ctl.batch);
        ctl.writing.push_back(batch);
        ctl.log_free = (now + delay).max(ctl.log_free);
        let at = ctl.log_free;
        self.at(at, Action::Synced(life));
        if let Some(d) = differs {
            self.fail(format!(
                "replaying the events does not give the live state: {d}"
            ));
        }
    }

    fn set_wake(&mut self) {
        let (now, life) = (self.now, self.life);
        let Some(ctl) = &mut self.ctl else {
            return;
        };
        let Some(next) = ctl.core.next_deadline() else {
            return;
        };
        let next = next.max(now + Span(1));
        if ctl.wake_at.is_none_or(|w| next < w) {
            ctl.wake_at = Some(next);
            self.at(next, Action::Wake(life, next));
        }
    }

    pub(super) fn wake(&mut self, at: Time) {
        let Some(ctl) = &mut self.ctl else {
            return;
        };
        if ctl.wake_at != Some(at) {
            return;
        }
        ctl.wake_at = None;
        self.settle();
    }

    /// The oldest batch is on disk: its effects may happen.
    pub(super) fn synced(&mut self) {
        let Some(batch) = self.ctl.as_mut().and_then(|c| c.writing.pop_front()) else {
            return;
        };
        self.persist(&batch);
        for effect in batch.effects {
            self.execute(effect);
        }
    }

    fn persist(&mut self, batch: &Batch) {
        for event in &batch.events {
            self.disk.log.push(event.clone());
            self.disk.books.before_requeue(&self.disk.state, event);
            if let Err(e) = self.disk.state.apply(event) {
                return self.fail(e.to_string());
            }
            self.facts.durable(event);
            if let Event::Undone { run, .. } = event {
                self.facts
                    .took_back(*run, self.disk.state.jobs.get(run.job).map(|j| &**j));
            }
            let kept = self.config.params.keep_history;
            let is_over = |job: &Job| self.facts.is_over(job);
            let disk = &mut self.disk;
            disk.books.record(&disk.state, event, kept, is_over);
        }
        for effect in &batch.effects {
            if let Effect::History(job) = effect {
                self.record(job);
            }
        }
    }

    fn execute(&mut self, effect: Effect) {
        let Some(ctl) = &mut self.ctl else {
            return;
        };
        match effect {
            Effect::Reply(conn, reply) => {
                let open = ctl.conns.contains_key(&conn);
                self.check_reply(&reply);
                if open {
                    self.note(|| format!("ctl: -> {conn} {}", trace::answer(&reply)));
                    self.send(conn, false, Msg::Reply(Box::new(reply)));
                }
            }
            Effect::Accept(conn, node) => {
                let old = ctl.link.insert(node, conn).filter(|o| *o != conn);
                if let Some(old) = old
                    && ctl.conns.remove(&old).is_some()
                {
                    self.ctl_closes(old);
                }
                let Some(ctl) = &mut self.ctl else {
                    return;
                };
                if let Some(side) = ctl.conns.get_mut(&conn) {
                    *side = Side::Node(node);
                } else {
                    ctl.link.remove(&node);
                    self.input(Input::NodeLost { conn, node });
                }
            }
            Effect::Refuse(conn, why) => {
                self.note(|| format!("ctl: refuses {conn}: {why}"));
                self.send(conn, false, Msg::Ctl(Box::new(CtlMsg::Refused(why))));
                if let Some(ctl) = &mut self.ctl {
                    ctl.conns.remove(&conn);
                }
                self.ctl_closes(conn);
            }
            Effect::ToNode(node, msg) => {
                if let Some(&conn) = ctl.link.get(&node) {
                    self.send(conn, false, Msg::Ctl(Box::new(msg)));
                }
            }
            Effect::Launch { node, rank, info } => {
                self.check_launch(node, info.run);
                if let Some(&conn) = self.ctl.as_ref().and_then(|c| c.link.get(&node)) {
                    let launch = Launch {
                        info,
                        rank,
                        script: None,
                        env: Vec::new(),
                    };
                    self.send(
                        conn,
                        false,
                        Msg::Ctl(Box::new(CtlMsg::Launch(Box::new(launch)))),
                    );
                }
            }
            Effect::Log(text) => self.note(|| format!("ctl log: {text}")),
            Effect::History(_)
            | Effect::Prolog(_)
            | Effect::Epilog(_)
            | Effect::Trigger(_)
            | Effect::NodeHistory(_) => {}
        }
    }

    pub(super) fn crash_ctl(&mut self) {
        if self.ctl.is_none() {
            return;
        }
        self.count("controller crashes");
        // The oldest batch may have reached the disk, and some of its effects happened.
        if self.rng.percent(30)
            && let Some(batch) = self.ctl.as_mut().and_then(|c| c.writing.pop_front())
        {
            self.persist(&batch);
            let done = self.rng.below(batch.effects.len() as u64 + 1) as usize;
            for effect in batch.effects.into_iter().take(done) {
                self.execute(effect);
            }
        }
        let Some(ctl) = self.ctl.take() else {
            return;
        };
        self.life += 1;
        let lost =
            ctl.writing.iter().map(|b| b.events.len()).sum::<usize>() + ctl.batch.events.len();
        self.note(|| format!("FAULT: the controller crashes, losing {lost} events"));
        for conn in ctl.conns.into_keys() {
            if self.rng.percent(50)
                && let Some(wire) = self.wires.get_mut(&conn)
            {
                wire.cut_to_peer = true;
            }
            self.ctl_closes(conn);
        }
        let down = Span(if self.rng.percent(75) {
            self.rng.range(10, 3_000)
        } else {
            self.rng.range(3_000, 200_000)
        });
        self.later(down, Action::CtlStart);
    }

    pub(super) fn start_ctl(&mut self) {
        if self.ctl.is_some() {
            return;
        }
        let state = self.recover();
        // A new controller plans afresh.
        self.facts.disturbed = true;
        self.facts.held_up.clear();
        self.facts.losing.clear();
        // What the dead controller had not written down never happened.
        self.books = self.disk.books.clone();
        self.books.restart(&state, self.now);
        let mut core = Core::new(self.config.clone(), state.clone(), self.now);
        let out = core.take();
        self.ctl = Some(Ctl {
            core,
            grants: check::Grants::default(),
            conns: BTreeMap::new(),
            link: BTreeMap::new(),
            confined: BTreeMap::new(),
            batch: Batch::default(),
            writing: VecDeque::new(),
            log_free: self.now,
            settle_due: false,
            wake_at: None,
            replay: state,
        });
        self.note(|| "ctl: starts".into());
        self.absorb(out, true);
        self.settle();
        self.check_told();
    }

    fn recover(&mut self) -> State {
        let (mut state, from) = match &self.disk.snapshot {
            Some((bytes, n)) => match postcard::from_bytes::<State>(bytes) {
                Ok(state) => (state, *n),
                Err(e) => {
                    self.fail(format!("the snapshot does not decode: {e}"));
                    (State::default(), 0)
                }
            },
            None => (State::default(), 0),
        };
        for event in self.disk.log.iter().skip(from) {
            if let Err(e) = state.apply(event) {
                self.fail(e.to_string());
                break;
            }
        }
        if let Some(d) = check::difference(&self.disk.state, &state) {
            self.fail(format!(
                "recovery does not give the state before the crash: {d}"
            ));
        }
        state
    }

    pub(super) fn snapshot(&mut self) {
        // The live state when nothing is in flight, to test all that it carries.
        let state = match &self.ctl {
            Some(c) if c.idle() => c.core.state(),
            Some(_) | None => &self.disk.state,
        };
        match postcard::to_stdvec(state) {
            Ok(bytes) => self.disk.snapshot = Some((bytes, self.disk.log.len())),
            Err(e) => self.fail(format!("the state does not encode: {e}")),
        }
    }
}

/// The refusals worth counting: those of scopes and reservations.
fn refusal(code: ErrorCode) -> Option<&'static str> {
    Some(match code {
        ErrorCode::Budget => "refused: budget",
        ErrorCode::Rate => "refused: rate",
        ErrorCode::ScopeJobs => "refused: too many jobs in a scope",
        ErrorCode::ScopeStopped => "refused: the scope is stopped",
        ErrorCode::ScopeEnded => "refused: the scope is over",
        ErrorCode::ScopeRequired => "refused: a scope is required",
        ErrorCode::KeyReused => "refused: the key names another job",
        ErrorCode::Reservation => "refused: no such reservation",
        ErrorCode::ReservationBusy => "refused: the nodes are busy then",
        ErrorCode::InvalidJobId
        | ErrorCode::AlreadyDone
        | ErrorCode::AccessDenied
        | ErrorCode::InvalidPartition
        | ErrorCode::PartitionUnavailable
        | ErrorCode::PartitionAccess
        | ErrorCode::NodeConfig
        | ErrorCode::Memory
        | ErrorCode::Gres
        | ErrorCode::InvalidNodeName
        | ErrorCode::TimeLimit
        | ErrorCode::NodeCount
        | ErrorCode::Dependency
        | ErrorCode::Array
        | ErrorCode::TooManyJobs
        | ErrorCode::Pending
        | ErrorCode::BatchOnly
        | ErrorCode::NotRequeueable
        | ErrorCode::NotRunning
        | ErrorCode::NodeState
        | ErrorCode::NodeTransition
        | ErrorCode::JobState
        | ErrorCode::WrongUser
        | ErrorCode::Unsupported
        | ErrorCode::Invalid
        | ErrorCode::Internal
        | ErrorCode::Feature
        | ErrorCode::ScopeUnknown
        | ErrorCode::ReservationAccess
        | ErrorCode::InvalidAccount
        | ErrorCode::InvalidQos
        | ErrorCode::AccountingPolicy
        | ErrorCode::License
        | ErrorCode::PreferFeature
        | ErrorCode::Topology
        | ErrorCode::Rejected
        | ErrorCode::Authentication
        | ErrorCode::InvalidDeadline
        | ErrorCode::Credits => return None,
    })
}
