//! The life of a run: start, end on each node, final state.

use std::sync::Arc;

use super::{Core, Effect, Timer};
use crate::cluster::{NodeAdmin, PartitionConfig};
use crate::event::Event;
use crate::ids::{JobId, NodeIdx};
use crate::job::{Alloc, EndCause, Exit, Hold, Job, JobState, NodeEnd, Reason};
use crate::msg::{ArrayInfo, CtlMsg, JobEvent, Peer, Report, RunInfo};
use crate::sched::Start;
use crate::spec::JobKind;
use crate::time::Span;

/// Finished jobs are dropped in batches this far apart.
const PURGE_PERIOD: Span = Span::from_secs(5);

/// How many different signals for a job are kept for a node that is away.
const OWED: usize = 64;

impl Core {
    pub(super) fn run_info(&self, job: &Job, alloc: &Arc<Alloc>) -> Arc<RunInfo> {
        let peer = |node: NodeIdx| {
            let cfg = self.node_config(node);
            Peer {
                node,
                name: self.st.node_names[node.idx()].clone(),
                addr: cfg.map(|c| c.addr.clone()).unwrap_or_default(),
                port: cfg.map_or(0, |c| c.port),
                devices: cfg.map(|c| c.devices.clone()).unwrap_or_default(),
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
        if alloc.guest {
            sharing.grace = alloc.grace;
        }
        Arc::new(RunInfo {
            run: job.run(),
            cluster: self.cfg.name.clone(),
            partition: partition.cloned().unwrap_or_default(),
            array,
            spec: Arc::clone(&job.spec),
            alloc: Arc::clone(alloc),
            peers: alloc.nodes.iter().map(|a| peer(a.node)).collect(),
            gres_names: self.st.gres_names.clone(),
            select: self.cfg.params.select,
            started: job.start.unwrap_or(self.now),
            limit: job.limit,
            mem: job.spec.res.mem.or_else(|| self.partition_of(job)?.def_mem),
            sharing,
        })
    }

    /// The partition a job runs in, or the first one it asks for.
    pub(super) fn partition_of(&self, job: &Job) -> Option<&PartitionConfig> {
        self.part_config(*job.parts.first()?)
    }

    /// True if guests may use what the job holds but does not use.
    pub(super) fn lends(&self, job: &Job) -> bool {
        let part = self.partition_of(job);
        part.is_some_and(|p| p.sharing.lends(&job.spec.res))
    }

    /// Records that a job began. What follows is left to [`Self::launch`], which runs once
    /// every start of the pass is recorded: waking the dependents of one must not queue
    /// again another that the same pass has started.
    pub(super) fn start(&mut self, mut start: Start) -> Option<JobId> {
        let job = self.job(start.job)?;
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
        self.emit(Event::Started {
            run: job.run(),
            part: start.part,
            alloc: Arc::new(start.alloc),
            eligible: job.eligible,
            at: self.now,
            cut: self.cut_to_reservation(&job),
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
    }

    /// Starts `PrologSlurmctld`, for which launches wait, once for each run.
    pub(super) fn prepare(&mut self, job: &Job) {
        if !self.cfg.params.ctld_prolog.is_empty() && self.prepared.insert(job.run()) {
            self.effect(Effect::Prolog(Box::new(job.clone())));
        }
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
        if !job.holds_resources() {
            self.finish_pending(&job, None, Reason::ClientGone);
        } else if job.ending.is_none() {
            self.end(&job, EndCause::ClientGone);
        } else {
            // It is on its way out already, and must not come back.
            self.abandoned.insert(id);
        }
    }

    /// Handles the end of a run on one node, whether the node reported it or the controller
    /// concluded it. Anything that is not about the current run is ignored.
    pub(super) fn node_done(&mut self, node: NodeIdx, report: Report) {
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
        if end == NodeEnd::BadNode {
            let why = report.note.clone();
            let why = why.unwrap_or_else(|| "batch job complete failure".into());
            self.take_out(node, NodeAdmin::Drain, why, 0, false);
        }
        self.emit(Event::NodeDone {
            rank: rank as u32,
            report: Box::new(report),
            at: self.now,
        });
        self.on_node[node.idx()].remove(&run.job);
        self.sched.free_node(run.job, node, self.now);
        if self.unsettled.contains_key(&node) && self.is_settled(node) {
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
                _ => EndCause::Done,
            };
            self.end(&job, cause);
        }
    }

    /// Decides what becomes of a job once no node holds its run any more.
    fn conclude(&mut self, job: &Job) {
        self.prepared.remove(&job.run());
        self.charge(job);
        self.account_for(job);
        // Nobody waits for another attempt of a job that ends with its clients, and a scope that
        // is over starts nothing. The job may have been allowed to run again since then.
        let abandoned = self.abandoned.remove(&job.id);
        let scope = job.spec.scope.as_deref();
        let over = scope.and_then(|path| self.st.scopes.ended(job.spec.cred.uid, path));
        if (abandoned || over.is_some()) && Self::requeues(job) {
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
            return self.back_to_queue(job, hold.then_some(Hold::User), Reason::None, 0);
        }
        // A cancelled job stays cancelled whatever its nodes went through afterwards.
        let cancelled = matches!(cause, Some(EndCause::Cancelled(_) | EndCause::ScopeEnded));
        let node_failed =
            !cancelled && (cause == Some(EndCause::NodeFail) || job.node_end == NodeEnd::Lost);
        // A guest that left goes on later; one that was over before it was told to is over.
        let left = !cancelled && job.node_end == NodeEnd::Yielded;
        let batch = job.spec.kind == JobKind::Batch;
        let requeue = job.spec.requeue.unwrap_or(self.cfg.params.requeue);
        if left && batch && requeue {
            return self.back_to_queue(job, None, Reason::None, 0);
        }
        // One that takes its node down with it must not go on to the next for ever.
        if batch && (node_failed && requeue || job.node_end == NodeEnd::BadNode && !cancelled) {
            let failures = job.launch_failures + 1;
            let (hold, reason) = if failures > self.cfg.params.max_requeue {
                (Some(Hold::Admin), Reason::JobRequeuedHeld)
            } else {
                (None, Reason::None)
            };
            return self.back_to_queue(job, hold, reason, failures);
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
        self.finish(job, state, exit, reason, None);
    }

    /// Whether the run that is ending may leave its job to run again, as [`Self::conclude`]
    /// decides once it is over, as far as can be told by now.
    pub(super) fn requeues(job: &Job) -> bool {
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
                    || matches!(job.node_end, NodeEnd::Lost | NodeEnd::Yielded);
                // While a guest is on its way out a launch may still fail, and that queues
                // it again whether or not it may be requeued.
                let may_not_start = cause == EndCause::Yield && job.node_end == NodeEnd::Ended;
                batch && (failed && requeue || may_not_start || job.node_end == NodeEnd::BadNode)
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
            if !record.state.is_final() {
                record.state = match job.node_end {
                    NodeEnd::Lost | NodeEnd::BadNode => JobState::NodeFail,
                    NodeEnd::Yielded => JobState::Preempted,
                    _ => JobState::Cancelled,
                };
            }
            if !self.cfg.params.ctld_epilog.is_empty() && job.alloc.is_some() {
                self.effect(Effect::Epilog(Box::new(record.clone())));
            }
            self.effect(Effect::History(Box::new(record)));
        }
        self.emit(Event::Requeued {
            run: job.run(),
            hold,
            reason,
            launch_failures,
            at: self.now,
        });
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
        self.finish(job, JobState::Cancelled, Exit::default(), reason, by);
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
        while let Some(&(end, id)) = self.finished.first() {
            if end + keep > self.now {
                break;
            }
            self.finished.pop_first();
            gone.push(id);
        }
        if !gone.is_empty() {
            self.emit(Event::Purged(gone));
        }
        self.schedule_purge();
    }
}
