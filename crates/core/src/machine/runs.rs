//! The life of a run: start, end on each node, final state.

use std::sync::Arc;

use super::{Core, Effect, Timer};
use crate::cluster::{NodeAdmin, PartitionConfig};
use crate::event::Event;
use crate::ids::{JobId, NodeIdx, Run};
use crate::job::{Alloc, EndCause, Exit, Hold, Job, JobState, NodeEnd, Reason};
use crate::msg::{ArrayInfo, CtlMsg, JobChange, JobEvent, Peer, Report, RunInfo};
use crate::outcome;
use crate::sched::Start;
use crate::spec::JobKind;
use crate::time::Span;

/// Finished jobs are dropped in batches this far apart.
const PURGE_PERIOD: Span = Span::from_secs(5);

/// How many different signals for a job are kept for a node that is away.
const OWED: usize = 64;

#[derive(Clone, Copy)]
enum ExitPolicy {
    Retry,
    Hold,
}

impl Core {
    pub(super) fn run_info(&self, job: &Job, alloc: &Arc<Alloc>) -> Arc<RunInfo> {
        let peer = |node: NodeIdx| {
            let cfg = self.node_config(node);
            let name = &self.st.node_names[node.idx()];
            Peer {
                node,
                name: name.clone(),
                addr: cfg.map(|c| c.addr.clone()).unwrap_or_default(),
                port: cfg.map_or(0, |c| c.port),
                devices: cfg.map(|c| c.devices.clone()).unwrap_or_default(),
                network: self.addresses.get(name).cloned().unwrap_or_default(),
            }
        };
        let array = job.array.and_then(|a| {
            self.st.arrays.get(&a.base).map(|m| ArrayInfo {
                base: a.base,
                task: a.task,
                count: m.count,
                min: m.min,
                max: m.max,
                step: m.step,
            })
        });
        let partition = job.parts.first().map(|p| &self.st.part_names[p.idx()]);
        let sharing = self.partition_of(job).map(|p| p.sharing);
        let mut sharing = sharing.unwrap_or_default();
        if !self.cfg.params.node.gpu_pools.is_empty() && job.spec.res.exclusive {
            sharing.lend = false;
        }
        // Admission already resolved the partition, QOS and KillWait fallback.
        // An explicit zero is a real value, including on a repeated launch.
        sharing.grace = alloc.grace;
        let mut spec = Arc::clone(&job.spec);
        if spec.mail.is_some() {
            let public = Arc::make_mut(&mut spec);
            public.mail = None;
            public.submit_line.clear();
        }
        Arc::new(RunInfo {
            run: job.run(),
            cluster: self.cfg.name.clone(),
            partition: partition.cloned().unwrap_or_default(),
            array,
            spec,
            alloc: Arc::clone(alloc),
            peers: alloc.nodes.iter().map(|a| peer(a.node)).collect(),
            gres_names: self.st.gres_names.clone(),
            select: self.cfg.params.select,
            started: job.start.unwrap_or(self.now),
            limit: job.limit,
            mem: job.spec.res.mem.or_else(|| self.partition_of(job)?.def_mem),
            sharing,
            resume_from: job
                .work
                .as_deref()
                .and_then(|w| w.checkpoint.as_ref())
                .filter(|checkpoint| checkpoint.attempt < job.attempt)
                .map(|checkpoint| checkpoint.id.clone()),
        })
    }

    /// The partition a job runs in, or the first one it asks for.
    pub(super) fn partition_of(&self, job: &Job) -> Option<&PartitionConfig> {
        self.part_config(*job.parts.first()?)
    }

    /// True if guests may use what the job holds but does not use.
    pub(super) fn lends(&self, job: &Job) -> bool {
        let part = self.partition_of(job);
        part.is_some_and(|p| p.lends(&job.spec.res))
    }

    /// Records that a job began. What follows is left to [`Self::launch`], which runs once
    /// every start of the pass is recorded: waking the dependents of one must not queue
    /// again another that the same pass has started.
    pub(super) fn start(&mut self, mut start: Start) -> Option<JobId> {
        let job = self.job(start.job)?;
        let attachments = if crate::equipment::per_node(&start.alloc).is_some() {
            let part = &self.st.part_names[start.part.idx()];
            let profile = crate::equipment::select(
                &self.cfg.params.node.hardware,
                part,
                job.spec.res.hardware_profile(),
            )
            .ok()??;
            let profile = Arc::new(profile.clone());
            start
                .alloc
                .nodes
                .iter()
                .map(|a| {
                    let node = self.nodes.get(a.node.idx())?.as_ref()?;
                    Some(crate::equipment::Attachment {
                        profile: Arc::clone(&profile),
                        host: (node.hostname.clone(), node.addr.clone()),
                    })
                })
                .collect::<Option<Vec<_>>>()?
        } else {
            Vec::new()
        };
        if !start.alloc.guest {
            start.alloc.grace = self.leave_after(&job, start.part);
        }
        self.disarm_deadline(&job);
        if self.acct.on {
            let part = self.part_config(start.part);
            let part = part.map_or("", |p| p.name.as_str());
            start.alloc.assoc = self.assoc_in(job.spec.assoc, part);
        }
        // What is not over counts by its first partition, which from now on is this one.
        let moved = job.parts.first() != Some(&start.part);
        if moved {
            self.count_job(&job, -1);
        }
        // The actual grant is durable. A requeue restores the original request.
        let cut = start
            .cut
            .into_iter()
            .chain(self.cut_to_reservation(&job))
            .min()
            .filter(|limit| *limit < job.limit);
        let inventory = if self.cfg.params.node.trace_phases || job.spec.audit_inputs() {
            self.assigned_accelerators(&start.alloc)
        } else {
            Vec::new()
        };
        self.emit(Event::Started {
            attachments,
            inventory,
            run: job.run(),
            part: start.part,
            alloc: Arc::new(start.alloc),
            eligible: job.eligible,
            at: self.now,
            cut,
        });
        if moved && let Some(job) = self.job(job.id) {
            self.count_job(&job, 1);
        }
        Some(job.id)
    }

    /// Sends a started job to its nodes and tells whoever waits for it.
    pub(super) fn launch(&mut self, id: JobId) {
        let Some(job) = self.job(id) else {
            return;
        };
        let Some(alloc) = &job.alloc else {
            return;
        };
        for a in &alloc.nodes {
            self.on_node[a.node.idx()].insert(job.id);
        }
        self.prepare(&job);
        self.watch_progress(&job);
        let info = self.run_info(&job, alloc);
        for (rank, a) in alloc.nodes.iter().enumerate() {
            self.effect(Effect::Launch {
                node: a.node,
                rank: rank as u32,
                info: Arc::clone(&info),
            });
        }
        self.notify(job.id, &JobEvent::Started(info));
        self.wake_dependents(&job);
        self.reschedule_job_triggers(job.id);
    }

    /// Starts `PrologSlurmctld`, for which launches wait, once for each run.
    pub(super) fn prepare(&mut self, job: &Job) {
        if !self.cfg.params.ctld_prolog.is_empty() && self.prepared.insert(job.run()) {
            self.effect(Effect::Prolog(Box::new(job.clone())));
        }
    }

    /// A failed controller prolog must always withdraw this run's launches,
    /// even when there is no room for a retry. No other array task is affected.
    pub(super) fn prolog_failed(&mut self, run: Run) {
        let Some(job) = self
            .job(run.job)
            .filter(|j| j.run() == run && j.holds_resources() && j.ending.is_none())
        else {
            return;
        };
        let cause = if job.spec.kind == JobKind::Batch
            && job.spec.requeue.unwrap_or(self.cfg.params.requeue)
        {
            EndCause::Requeue { hold: true }
        } else {
            EndCause::Cancelled(0)
        };
        self.end(&job, cause);
    }

    /// Nodes that still hold a job.
    pub(super) fn active_nodes(&self, id: JobId) -> Vec<NodeIdx> {
        let Some(job) = self.st.jobs.get(id) else {
            return Vec::new();
        };
        let nodes = job.alloc.iter().flat_map(|a| a.nodes.iter().enumerate());
        nodes
            .filter(|(i, _)| job.active.contains(*i))
            .map(|(_, a)| a.node)
            .collect()
    }

    pub(super) fn tell_nodes(&mut self, id: JobId, msg: &CtlMsg) {
        for node in self.active_nodes(id) {
            self.effect(Effect::ToNode(node, msg.clone()));
        }
    }

    /// Like [`Self::tell_nodes`] for a signal. It is no part of the state of the job, so it
    /// would not be said again: a node that is away is told once it is back.
    pub(super) fn signal_nodes(&mut self, id: JobId, msg: &CtlMsg) {
        let its = |m: &&CtlMsg| matches!(m, CtlMsg::Signal { run, .. } if run.job == id);
        for node in self.active_nodes(id) {
            let link = &mut self.links[node.idx()];
            if link.conn.is_some() {
                self.effect(Effect::ToNode(node, msg.clone()));
            } else if !link.owed.contains(msg) && link.owed.iter().filter(its).count() < OWED {
                link.owed.push(msg.clone());
            }
        }
    }

    /// Starts to end a run on all nodes that still hold it.
    pub(super) fn end(&mut self, job: &Job, cause: EndCause) {
        self.forget_progress(job);
        let run = job.run();
        self.emit(Event::Ending {
            run,
            cause,
            at: self.now,
        });
        self.tell_nodes(job.id, &CtlMsg::End { run, cause });
        // What it holds is on its way back, so it is kept for the first job in the queue.
        self.move_end(job.id);
    }

    /// Ends an interactive job that has lost its client.
    pub(super) fn abandon(&mut self, id: JobId) {
        let Some(job) = self.job(id).filter(|j| j.end.is_none()) else {
            return;
        };
        if job.holds_resources() {
            // The script may already have exited. Its report can still arrive,
            // but must not start another attempt once the last client has left.
            self.abandoned.insert(id);
            if job.ending.is_none() {
                self.end(&job, EndCause::ClientGone);
            }
        } else {
            self.finish_pending(&job, None, Reason::ClientGone);
        }
    }

    /// Handles the end of a run on one node, whether the node reported it or the controller
    /// concluded it. Anything that is not about the current run is ignored.
    pub(super) fn node_done(&mut self, node: NodeIdx, mut report: Report) {
        // What the job found travels in the note, and is recorded on its own.
        let (note, mut found) = outcome::detach(report.note.take());
        found.retain(|(key, _)| !key.starts_with(crate::artifact::PREFIX));
        report.note = note;
        let run = report.run;
        let Some(job) = self.job(run.job).filter(|j| j.attempt == run.attempt) else {
            return;
        };
        let place = |a: &Arc<Alloc>| a.nodes.iter().position(|n| n.node == node);
        let rank = job.alloc.as_ref().and_then(place);
        let Some(rank) = rank.filter(|r| job.active.contains(*r)) else {
            return;
        };
        let (end, exit) = (report.end, report.exit);
        if matches!(end, NodeEnd::BadNode | NodeEnd::CleanupFailed) {
            let why = report.note.clone();
            let why = why.unwrap_or_else(|| "batch job complete failure".into());
            self.take_out(node, NodeAdmin::Drain, why, 0, false);
        }
        if !found.is_empty() {
            self.emit(Event::Changed {
                job: run.job,
                change: JobChange::Outcome(found),
                parts: None,
            });
        }
        self.guest_pause(node, run, false);
        if !self.cfg.params.node.trace_phases && !job.spec.audit_inputs() {
            report.trace = None;
        } else if let Some(trace) = &mut report.trace {
            trace.bound_node();
            if !self.cfg.params.node.trace_phases {
                trace.intervals.clear();
                trace.omitted = 0;
            }
        }
        self.emit(Event::NodeDone {
            rank: rank as u32,
            report: Box::new(report),
            at: self.now,
        });
        self.on_node[node.idx()].remove(&run.job);
        self.observe_node_drained(node);
        if self.st.backing.get(&node).is_some_and(|h| h.returning) {
            self.sched.memory_barriers(&self.st);
            self.update_usable(node);
            self.check_memory_release(node);
        }
        if self.cfg.params.node.gpu_pairing
            && job
                .alloc
                .as_ref()
                .and_then(|a| a.nodes.get(rank))
                .is_some_and(|n| !n.devices.is_empty())
        {
            self.sched.set_pressure(node, Vec::new());
        }
        self.sched.free_node(run.job, node, self.now);
        if (self.unsettled.contains_key(&node) && self.is_settled(node)) || self.sched.deep_debt() {
            self.rebuild();
        }

        let Some(job) = self.job(run.job) else {
            return;
        };
        if job.active.is_empty() {
            return self.conclude(&job);
        }
        // The other nodes go on only as long as the job can still do something useful.
        let over = end != NodeEnd::Ended
            || match job.spec.kind {
                JobKind::Batch => rank == 0,
                JobKind::Run => !exit.success() && job.spec.tasks.kill_on_bad_exit,
                JobKind::Alloc => true,
            };
        if over && job.ending.is_none() {
            let cause = match end {
                NodeEnd::Lost => EndCause::NodeFail,
                // One node has sent a guest away: the others make room the same way, and the
                // script's node says whether it was over before it heard.
                NodeEnd::Yielded => EndCause::Yield,
                NodeEnd::Ended
                | NodeEnd::TimeLimit
                | NodeEnd::OutOfMemory
                | NodeEnd::BadJob
                | NodeEnd::BadNode
                | NodeEnd::ClientGone
                | NodeEnd::ShardLimit
                | NodeEnd::CleanupFailed => EndCause::Done,
            };
            self.end(&job, cause);
        }
    }

    /// Decides what becomes of a job once no node holds its run any more.
    fn conclude(&mut self, job: &Job) {
        self.learn_gpus(job);
        self.learn_power(job);
        self.forget_progress(job);
        self.prepared.remove(&job.run());
        self.charge(job);
        self.account_for(job);
        // Nobody waits for another attempt of a job that ends with its clients, and a scope that
        // is over starts nothing. The job may have been allowed to run again since then.
        let abandoned = self.abandoned.remove(&job.id);
        let scope = job.spec.scope.as_deref();
        let over = scope.and_then(|path| self.st.scopes.ended(job.spec.cred.uid, path));
        if (abandoned || over.is_some()) && self.requeues(job) {
            let (state, ok) = (JobState::Cancelled, Exit::default());
            let gone = if abandoned {
                Reason::ClientGone
            } else {
                Reason::ScopeEnded
            };
            return self.finish(job, state, ok, gone, None);
        }
        let cause = job.ending.as_ref().map(|e| e.cause);
        if let Some(EndCause::Requeue { hold }) = cause {
            if !self.retry_allowed(job) {
                return self.finish(
                    job,
                    JobState::Cancelled,
                    Exit::default(),
                    Reason::None,
                    None,
                );
            }
            return self.back_to_queue(job, hold.then_some(Hold::User), Reason::None, 0);
        }
        // A cancelled job stays cancelled whatever its nodes went through afterwards.
        let cancelled = matches!(cause, Some(EndCause::Cancelled(_) | EndCause::ScopeEnded));
        if !cancelled && job.node_end == NodeEnd::CleanupFailed {
            let exit = job.exit.worst(Exit { code: 1, signal: 0 });
            return self.finish(job, JobState::NodeFail, exit, Reason::NodeDown, None);
        }
        let bad_launch = !cancelled && job.node_end.before_execution(&job.steps);
        let node_failed = !cancelled
            && (cause == Some(EndCause::NodeFail)
                || job.node_end == NodeEnd::Lost
                || job.node_end == NodeEnd::BadNode && !bad_launch);
        // A guest that left goes on later; one that was over before it was told to is over.
        let left = !cancelled && job.node_end == NodeEnd::Yielded;
        if !cancelled
            && (left || node_failed || job.node_end == NodeEnd::BadNode)
            && job
                .work
                .as_ref()
                .and_then(|w| w.displaced)
                .is_some_and(|d| {
                    d.attempt == job.attempt && d.action == crate::cluster::Disposition::Cancel
                })
        {
            return self.finish(
                job,
                JobState::Preempted,
                Exit::default(),
                Reason::None,
                None,
            );
        }
        let batch = job.spec.kind == JobKind::Batch;
        let requeue = job.spec.requeue.unwrap_or(self.cfg.params.requeue);
        // The attempt has just been charged. A retry, even on hold, must
        // replace its promise in every enclosing scope and still have an account.
        let retry = batch
            && (requeue && (left || node_failed || bad_launch)
                || bad_launch && !job.spec.save_and_yield)
            && self.retry_allowed(job);
        // Loss of a node while saving cannot stand in for a checkpoint acknowledgement.
        if job.spec.save_and_yield
            && (job.node_end == NodeEnd::Yielded
                || cause == Some(EndCause::Yield)
                    && matches!(job.node_end, NodeEnd::Lost | NodeEnd::BadNode))
        {
            use crate::work::{Decision, decide};
            let saved = job
                .work
                .as_ref()
                .and_then(|w| w.checkpoint.as_ref())
                .map(|c| c.attempt);
            match decide(job.attempt, saved, cancelled, retry) {
                Decision::Hold => {
                    self.log(format!(
                        "job {} held: no checkpoint confirmed for attempt {}",
                        job.id, job.attempt
                    ));
                    return self.back_to_queue(job, Some(Hold::User), Reason::JobHeldUser, 0);
                }
                Decision::Resume
                    if job.work.as_ref().and_then(|w| w.reclaimed) == Some(job.attempt) =>
                {
                    return self.back_to_queue(job, Some(Hold::User), Reason::JobHeldUser, 0);
                }
                Decision::Resume if left => {
                    return self.back_to_queue(job, None, Reason::None, 0);
                }
                // A lost node still counts against MaxBatchRequeue.
                Decision::Stop | Decision::Resume => {}
            }
        }
        if left && retry && !job.spec.save_and_yield {
            return self.back_to_queue(job, None, Reason::None, 0);
        }
        // One that takes its node down with it must not go on to the next for ever.
        if retry && (node_failed || bad_launch) {
            return self.retry_batch(job);
        }

        let ok = Exit::default();
        let (state, exit, reason) = match (cause, job.node_end) {
            (Some(EndCause::Cancelled(_)), _) => (JobState::Cancelled, ok, Reason::None),
            (Some(EndCause::ScopeEnded), _) => (JobState::Cancelled, ok, Reason::ScopeEnded),
            (_, NodeEnd::ClientGone) => (JobState::Cancelled, ok, Reason::ClientGone),

            _ if node_failed => {
                let exit = Exit { code: 1, signal: 0 };
                (JobState::NodeFail, exit, Reason::NodeDown)
            }
            (Some(EndCause::GpuIdle), _) => (JobState::Timeout, ok, Reason::InactiveLimit),
            (Some(EndCause::UsageLimit), _) => (JobState::Timeout, ok, Reason::None),
            (_, NodeEnd::Yielded) => (JobState::Preempted, ok, Reason::None),
            (_, NodeEnd::TimeLimit) => (JobState::Timeout, ok, Reason::TimeLimit),
            (_, NodeEnd::OutOfMemory | NodeEnd::ShardLimit) => {
                let (code, signal) = (0, 125);
                let exit = Exit { code, signal };
                (JobState::OutOfMemory, exit, Reason::OutOfMemory)
            }
            (_, NodeEnd::BadNode) => (JobState::NodeFail, job.exit, Reason::JobLaunchFailure),
            (_, NodeEnd::CleanupFailed) => (JobState::NodeFail, job.exit, Reason::NodeDown),
            (_, NodeEnd::Ended | NodeEnd::BadJob | NodeEnd::Lost) => {
                if job.exit.signal != 0 {
                    (JobState::Failed, job.exit, Reason::RaisedSignal)
                } else if job.exit.code != 0 || job.node_end == NodeEnd::BadJob {
                    (JobState::Failed, job.exit, Reason::NonZeroExitCode)
                } else {
                    (JobState::Completed, job.exit, Reason::None)
                }
            }
        };
        // Natural completion of a supervised process renews its slot. Keep
        // the site exit hold and the same retry and scope bounds as batch.
        if job.spec.service.is_some()
            && matches!(cause, None | Some(EndCause::Done))
            && matches!(
                job.node_end,
                NodeEnd::Ended | NodeEnd::BadJob | NodeEnd::TimeLimit
            )
            && !matches!(self.exit_policy(job), Some(ExitPolicy::Hold))
            && !self.parked(job)
            && self.retry_allowed(job)
        {
            let mut attempt = job.clone();
            attempt.state = state;
            attempt.reason = reason;
            attempt.ending = None;
            let stable = self.ran(job) >= Span::from_secs(60);
            let failures = if stable {
                0
            } else {
                job.launch_failures.saturating_add(1)
            };
            let hold = failures > self.cfg.params.max_requeue;
            self.back_to_queue(
                &attempt,
                hold.then_some(Hold::Admin),
                if hold {
                    Reason::JobRequeuedHeld
                } else {
                    Reason::None
                },
                failures,
            );
            if !hold {
                let seconds = 1i64 << failures.saturating_sub(1).min(6);
                self.emit(Event::Changed {
                    job: job.id,
                    change: JobChange::Begin(self.now + Span::from_secs(seconds)),
                    parts: None,
                });
                self.refresh(job.id);
            }
            return;
        }
        if let Some(policy) = self.exit_policy(job)
            && self.retry_allowed(job)
        {
            // Record the actual result of this attempt. The job itself stays live:
            // dependents and watchers still wait for a final result.
            let mut attempt = job.clone();
            attempt.state = state;
            attempt.reason = reason;
            attempt.ending = None;
            match policy {
                ExitPolicy::Retry => self.retry_batch(&attempt),
                ExitPolicy::Hold => {
                    self.back_to_queue(&attempt, Some(Hold::SpecialExit), Reason::None, 0);
                }
            }
            return;
        }
        self.finish(job, state, exit, reason, None);
    }

    /// Recheck after the last report, since the budget or association may
    /// have changed while the nodes were cleaning up.
    fn retry_allowed(&mut self, job: &Job) -> bool {
        if let Err(why) = self.may_repeat(job) {
            self.log(format!("cannot retry {}: {}", job.run(), why.text()));
            return false;
        }
        true
    }

    /// The same retry bound covers a sequence alternating between node loss
    /// and an exit code. Manual release resets the counter.
    fn retry_batch(&mut self, job: &Job) {
        let failures = job.launch_failures.saturating_add(1);
        let (hold, reason) = if failures > self.cfg.params.max_requeue {
            (Some(Hold::Admin), Reason::JobRequeuedHeld)
        } else {
            (None, Reason::None)
        };
        self.back_to_queue(job, hold, reason, failures);
    }

    /// Only an ordinary exit of the batch script can request another attempt.
    /// In particular a signal, timeout or cancellation must never match code zero.
    fn exit_policy(&self, job: &Job) -> Option<ExitPolicy> {
        let params = &self.cfg.params;
        if (params.requeue_exit.is_empty() && params.requeue_exit_hold.is_empty())
            || job.spec.kind != JobKind::Batch
            || job.attempt == u32::MAX
            || !job.spec.requeue.unwrap_or(params.requeue)
            || job.node_end != NodeEnd::Ended
            || job.exit.signal != 0
            || job.active.contains(0)
            || job
                .ending
                .as_ref()
                .is_some_and(|e| e.cause != EndCause::Done)
        {
            return None;
        }
        if params.requeue_exit_hold.contains(&job.exit.code) {
            Some(ExitPolicy::Hold)
        } else if params.requeue_exit.contains(&job.exit.code) {
            Some(ExitPolicy::Retry)
        } else {
            None
        }
    }

    /// Whether the run that is ending may leave its job to run again, as [`Self::conclude`]
    /// decides once it is over, as far as can be told by now.
    pub(super) fn requeues(&self, job: &Job) -> bool {
        if job.node_end == NodeEnd::CleanupFailed {
            return job
                .ending
                .as_ref()
                .is_some_and(|e| matches!(e.cause, EndCause::Requeue { .. }));
        }
        if job.spec.service.is_some()
            && job
                .ending
                .as_ref()
                .is_none_or(|e| e.cause == EndCause::Done)
        {
            return true;
        }
        if self.exit_policy(job).is_some() {
            return true;
        }
        let Some(ending) = &job.ending else {
            return false;
        };
        let batch = job.spec.kind == JobKind::Batch;
        // The cluster's setting may change before the run is over.
        let requeue = job.spec.requeue != Some(false);
        match ending.cause {
            EndCause::Cancelled(_) | EndCause::ClientGone | EndCause::ScopeEnded => false,
            EndCause::Requeue { .. } => true,
            cause => {
                // A node may have sent a guest away before the controller thought of it.
                let failed = matches!(cause, EndCause::NodeFail | EndCause::Yield)
                    || matches!(
                        job.node_end,
                        NodeEnd::Lost | NodeEnd::Yielded | NodeEnd::BadNode
                    );
                // While a guest is on its way out a launch may still fail, and that queues
                // it again whether or not it may be requeued.
                let may_not_start = cause == EndCause::Yield
                    && job.node_end == NodeEnd::Ended
                    && job.steps.is_empty();
                batch
                    && (failed && requeue
                        || may_not_start
                        || job.node_end.before_execution(&job.steps))
            }
        }
    }

    /// Queues a job again as its next attempt.
    pub(super) fn back_to_queue(
        &mut self,
        job: &Job,
        hold: Option<Hold>,
        reason: Reason,
        launch_failures: u32,
    ) {
        if let Some(end) = job.end {
            // Its record exists already.
            self.finished.remove(&(end, job.id));
            // It counts again against the limits on submitted jobs.
            self.count_job(job, 1);
        } else {
            // The attempt that ends here gets a record of its own.
            let mut record = Job::clone(job);
            record.end = Some(self.now);
            if let Some(since) = record.suspended.take() {
                record.suspended_for = record.suspended_for + (self.now - since);
            }
            if !record.state.is_final() {
                record.state = match job.node_end {
                    NodeEnd::Lost | NodeEnd::BadNode => JobState::NodeFail,
                    NodeEnd::Yielded => JobState::Preempted,
                    NodeEnd::Ended
                    | NodeEnd::TimeLimit
                    | NodeEnd::OutOfMemory
                    | NodeEnd::BadJob
                    | NodeEnd::ClientGone
                    | NodeEnd::ShardLimit
                    | NodeEnd::CleanupFailed => JobState::Cancelled,
                };
            }
            if !self.cfg.params.ctld_epilog.is_empty() && job.alloc.is_some() {
                self.effect(Effect::Epilog(Box::new(record.clone())));
            }
            self.effect(Effect::History(Box::new(record)));
        }
        // A checkpoint hold, prolog failure or explicit requeuehold may
        // strengthen a job's hold but can never make an admin hold releasable.
        let (hold, reason) = if job.hold == Some(Hold::Admin) && hold != Some(Hold::Admin) {
            (Some(Hold::Admin), Reason::JobHeldAdmin)
        } else {
            (hold, reason)
        };
        self.emit(Event::Requeued {
            run: job.run(),
            hold,
            reason,
            launch_failures,
            at: self.now,
        });
        self.reschedule_job_triggers(job.id);
        self.notify(job.id, &JobEvent::Requeued);
        let Some(job) = self.job(job.id) else {
            return;
        };
        self.index_dependency(&job);
        self.refresh(job.id);
        // It no longer holds back the jobs of its name that come before it.
        self.wake_dependents(&job);
    }

    /// Ends a job that holds nothing.
    pub(super) fn finish_pending(&mut self, job: &Job, by: Option<u32>, reason: Reason) {
        self.sched.dequeue(job.id);
        self.disarm_deadline(job);
        let (state, exit) = if reason == Reason::Deadline {
            (JobState::Deadline, Exit { code: 1, signal: 0 })
        } else {
            (JobState::Cancelled, Exit::default())
        };
        self.finish(job, state, exit, reason, by);
        if let Some(group) = job.spec.group.filter(|_| job.attempt == 0) {
            for id in group.jobs() {
                if let Some(other) = self.job(id).filter(|j| {
                    j.state == JobState::Pending && j.attempt == 0 && j.spec.group == Some(group)
                }) {
                    self.sched.dequeue(id);
                    self.disarm_deadline(&other);
                    self.finish(
                        &other,
                        JobState::Cancelled,
                        Exit::default(),
                        Reason::DependencyNeverSatisfied,
                        by,
                    );
                }
            }
        }
    }

    fn finish(&mut self, job: &Job, state: JobState, exit: Exit, reason: Reason, by: Option<u32>) {
        let id = job.id;
        self.count_job(job, -1);
        self.emit(Event::Finished {
            run: job.run(),
            state,
            exit,
            reason,
            by,
            at: self.now,
        });
        self.finished.insert((self.now, id));
        self.schedule_purge();
        self.forget_dependency(job);
        let Some(job) = self.job(id) else {
            return;
        };
        // Accounting first: whoever hears about the end can already look it up.
        self.effect(Effect::History(Box::new(Job::clone(&job))));
        self.notify(id, &JobEvent::Finished(Box::new(Job::clone(&job))));
        if !self.cfg.params.ctld_epilog.is_empty() && job.alloc.is_some() {
            self.effect(Effect::Epilog(Box::new(Job::clone(&job))));
        }
        self.owners.remove(&id);
        for conn in self.watchers.remove(&id).unwrap_or_default() {
            if let Some(list) = self.watched.get_mut(&conn) {
                list.retain(|j| *j != id);
            }
        }
        self.wake_dependents(&job);
        self.after_job(&job);
        self.observe_job_event(id, state);
        if let Some(name) = &job.spec.res.reservation
            && crate::reserve::parse_list(name).is_some_and(|list| {
                list.iter().any(|item| {
                    self.st
                        .reservations
                        .get(*item)
                        .is_some_and(|r| r.purge_comp.is_some())
                })
            })
        {
            // Coalesce completions and evaluate Purge_Comp before the next
            // scheduling pass. Rebuilding here recurses through array siblings
            // whose dependencies have already failed.
            self.timer(self.now, Timer::Reservations);
        }
    }

    pub(super) fn schedule_purge(&mut self) {
        let keep = self.cfg.params.min_job_age;
        if self.purge_set || keep.0 == 0 {
            return;
        }
        if let Some((end, _)) = self.finished.first() {
            let at = (*end + keep).max(self.now) + PURGE_PERIOD;
            self.purge_set = true;
            self.timer(at, Timer::Purge);
        }
    }

    pub(super) fn purge(&mut self) {
        self.purge_set = false;
        let keep = self.cfg.params.min_job_age;
        let mut gone = Vec::new();
        let mut kept = Vec::new();
        while let Some(&(end, id)) = self.finished.first() {
            if end + keep > self.now {
                break;
            }
            self.finished.pop_first();
            // A cancelled job can be brought back for a while, however short `MinJobAge` is.
            let job = self.st.jobs.get(id);
            let undoable = job.is_some_and(|j| self.retain_for_undo(j, end));
            // So is one whose outcome a pending job waits to look at.
            if undoable || job.is_some_and(|j| self.is_asked_for(j)) {
                kept.push((end, id));
            } else {
                gone.push(id);
            }
        }
        self.finished.extend(kept);
        if !gone.is_empty() {
            self.emit(Event::Purged(gone));
        }
        self.schedule_purge();
    }
}
