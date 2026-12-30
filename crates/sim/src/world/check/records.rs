//! What is told and recorded about a job follows from what its processes did, and a result
//! once told stays.

use std::collections::{BTreeMap, BTreeSet};

use purr_core::event::Event;
use purr_core::ids::Run;
use purr_core::job::{EndCause, Exit, Job, JobState, NodeEnd, Reason};
use purr_core::msg::{JobEvent, Reply};
use purr_core::spec::JobKind;

use super::{World, ids, over_by_itself, script_over};
use crate::world::trace;

impl World<'_> {
    /// True if the script of this run ended by itself and the controller heard of it, with
    /// nothing else wrong that would have it run again.
    fn script_was_over(&self, run: Run) -> bool {
        let by_itself = self.facts.natural.get(&run).and_then(|n| n.get(&0));
        let by_itself = by_itself.is_some_and(|n| matches!(n.1, NodeEnd::Ended | NodeEnd::BadJob));
        let cause = self.facts.causes.get(&run);
        by_itself
            && self.facts.heard.contains_key(&(run, 0))
            && !self.facts.lost.contains(&run)
            && !self.facts.requeue_asked.contains(&run.job)
            && matches!(cause, None | Some(EndCause::Done | EndCause::Yield))
            && (self.ctl.as_ref())
                .and_then(|c| c.core.state().jobs.get(run.job))
                .is_some_and(|j| j.spec.kind == JobKind::Batch)
    }

    /// A job reported finished stays finished, unless someone asked to run it again.
    pub(in crate::world) fn check_reopened(&mut self, event: &Event) {
        let (run, again) = match event {
            Event::Undone { run, .. } => {
                self.facts.undone.insert(*run);
                *self.facts.superseded.entry(*run).or_default() += 1;
                return;
            }
            Event::Requeued { run, .. } => {
                if self.script_was_over(*run) {
                    let job = run.job;
                    self.fail(format!(
                        "job {job} is queued again although its script was over"
                    ));
                }
                (run, !self.facts.requeue_asked.contains(&run.job))
            }
            Event::Started { run, .. } | Event::Ending { run, .. } => (run, true),
            Event::Finished {
                run, state, exit, ..
            } => {
                let was = self.facts.reported.get(&run.job);
                (run, was.is_some_and(|r| (r.1, r.2) != (*state, *exit)))
            }
            Event::Named(_, _)
            | Event::Submitted { .. }
            | Event::NodeDone { .. }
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
        let reported = self.facts.reported.get(&run.job);
        let stands = !self.facts.undone.contains(run);
        if again && stands && reported.is_some_and(|r| r.0 == run.attempt) {
            let why = format!(
                "job {} was reported finished, then: {}",
                run.job,
                trace::event(event)
            );
            self.fail(why);
        }
    }

    pub(in crate::world) fn check_reply(&mut self, reply: &Reply) {
        match reply {
            Reply::Submitted { job, tasks, .. } => {
                self.facts.told.extend(ids(*job, *tasks));
                self.count("jobs submitted");
            }
            Reply::Event(JobEvent::Finished(job)) => {
                let now = (job.attempt, job.state, job.exit);
                if !job.state.is_final() || job.end.is_none() {
                    self.fail(format!(
                        "job {} was reported finished while {:?}",
                        job.id, job.state
                    ));
                }
                // What was said before a cancellation was taken back need not stand.
                let undone = self.facts.undone.contains(&job.run());
                if let Some(was) = self.facts.reported.insert(job.id, now)
                    && was.0 == now.0
                    && was != now
                    && !undone
                {
                    self.fail(format!(
                        "job {} was reported as {was:?}, then as {now:?}",
                        job.id
                    ));
                }
                match self.facts.records.get(&job.run()) {
                    Some(r) if *r == (job.state, job.exit) || undone => {}
                    other => {
                        let why = format!(
                            "job {} was reported as {now:?}, its record is {other:?}",
                            job.id
                        );
                        self.fail(why);
                    }
                }
            }
            _ => {}
        }
    }

    pub(in crate::world) fn record(&mut self, job: &Job) {
        let run = job.run();
        self.count("history records");
        if !job.state.is_final() || job.end.is_none() {
            return self.fail(format!("the record of run {run} says {:?}", job.state));
        }
        if let Some(was) = self.facts.records.insert(run, (job.state, job.exit)) {
            // A cancellation that was taken back is followed by another end.
            match self.facts.superseded.get_mut(&run) {
                Some(more) if *more > 0 => *more -= 1,
                _ => {
                    let why = format!(
                        "run {run} has two history records: {was:?}, then {:?}",
                        job.state
                    );
                    return self.fail(why);
                }
            }
        }
        if let Err(e) = self.judge(job) {
            self.fail(e);
        }
    }

    /// The recorded state and exit status follow from what the processes did.
    fn judge(&self, job: &Job) -> Result<(), String> {
        let run = job.run();
        let (state, exit) = (job.state, job.exit);
        let got = (state, exit.code, exit.signal);
        let wrong =
            |expected: &str| Err(format!("run {run} is recorded as {got:?}, but {expected}"));
        let ok = Exit::default();
        // Only what reached the controller can be expected to show, and an exit status or
        // a lost client only if it got there before the run was being ended: afterwards
        // they cannot be told from what ending it did.
        let heard = |rank: &u32| self.facts.heard.get(&(run, *rank)).copied();
        let natural: BTreeMap<u32, (Exit, NodeEnd)> = (self.facts.natural.get(&run))
            .into_iter()
            .flatten()
            .filter(|(rank, _)| heard(rank).is_some())
            .map(|(rank, seen)| (*rank, *seen))
            .collect();
        let early: BTreeMap<u32, (Exit, NodeEnd)> = (natural.iter())
            .filter(|(rank, _)| heard(rank) == Some(true))
            .map(|(rank, seen)| (*rank, *seen))
            .collect();
        // A script that reports success must have run.
        let ran = self
            .facts
            .natural
            .get(&run)
            .is_some_and(|n| n.contains_key(&0));
        if state == JobState::Completed && job.spec.kind == JobKind::Batch && !ran {
            return wrong("its script never ran to an end");
        }
        // A job that ends with its clients is cancelled instead of being run again once
        // they have gone, and so is any whose scope is over.
        let cause = self.facts.causes.get(&run);
        let scope = job.spec.scope.as_deref();
        let abandoned = (state, exit) == (JobState::Cancelled, ok)
            && match job.reason {
                Reason::ClientGone => job.spec.tied,
                // It may be forgotten together with its last job.
                Reason::ScopeEnded => {
                    scope.is_some_and(|path| !self.books.is_open(job.spec.cred.uid, path))
                }
                Reason::None
                | Reason::Priority
                | Reason::Resources
                | Reason::Dependency
                | Reason::DependencyNeverSatisfied
                | Reason::BeginTime
                | Reason::JobHeldUser
                | Reason::JobHeldAdmin
                | Reason::PartitionDown
                | Reason::PartitionInactive
                | Reason::PartitionTimeLimit
                | Reason::PartitionNodeLimit
                | Reason::ReqNodeNotAvail
                | Reason::JobArrayTaskLimit
                | Reason::JobLaunchFailure
                | Reason::JobRequeuedHeld
                | Reason::NonZeroExitCode
                | Reason::RaisedSignal
                | Reason::TimeLimit
                | Reason::OutOfMemory
                | Reason::NodeDown
                | Reason::MaxMemPerLimit
                | Reason::InactiveLimit
                | Reason::ScopeStopped
                | Reason::Reservation
                | Reason::ReservationDeleted
                | Reason::NodesReserved
                | Reason::Limit(_)
                | Reason::AccountNotAllowed
                | Reason::QosNotAllowed
                | Reason::QosUsageThreshold
                | Reason::InvalidAccount
                | Reason::InvalidQos
                | Reason::Licenses
                | Reason::Deadline => false,
            };
        let queued_again = matches!(
            cause,
            Some(EndCause::NodeFail | EndCause::Yield | EndCause::Requeue { .. })
        ) || matches!(job.node_end, NodeEnd::BadNode | NodeEnd::Yielded);
        if abandoned && queued_again {
            return Ok(());
        }
        match cause {
            Some(EndCause::Yield) if matches!(state, JobState::Preempted | JobState::NodeFail) => {}
            Some(EndCause::GpuIdle) => {
                if !matches!(state, JobState::Timeout | JobState::NodeFail) {
                    return wrong("its GPUs sat idle");
                }
            }
            Some(EndCause::UsageLimit) => {
                if !matches!(state, JobState::Timeout | JobState::NodeFail) {
                    return wrong("it reached a limit on usage");
                }
            }
            Some(EndCause::Cancelled(_) | EndCause::ScopeEnded) => {
                if (state, exit) != (JobState::Cancelled, ok) {
                    return wrong("it was cancelled");
                }
            }
            // A job whose client has gone is cancelled, unless all of it was over by itself
            // before anything had to be done about that. A part that had failed in a way of
            // its own may show all the same.
            Some(EndCause::ClientGone)
                if !over_by_itself(job, &natural) && !script_over(job, &natural) =>
            {
                let own = |e: &[NodeEnd]| natural.values().any(|n| e.contains(&n.1));
                let shows = match state {
                    JobState::Timeout => own(&[NodeEnd::TimeLimit]),
                    // A part that could not be started, seen before the client was missed.
                    JobState::NodeFail => own(&[NodeEnd::BadNode]),
                    JobState::OutOfMemory => own(&[NodeEnd::OutOfMemory, NodeEnd::ShardLimit]),
                    JobState::Failed => own(&[NodeEnd::BadJob]),
                    JobState::Pending
                    | JobState::Running
                    | JobState::Suspended
                    | JobState::Completed
                    | JobState::Cancelled
                    | JobState::Preempted
                    | JobState::BootFail
                    | JobState::Deadline => false,
                };
                if (state, exit) != (JobState::Cancelled, ok) && !shows {
                    return wrong("its client went away");
                }
            }
            Some(EndCause::Requeue { .. }) => {
                let preempted = state == JobState::Preempted && job.node_end == NodeEnd::Yielded;
                if !matches!(state, JobState::Cancelled | JobState::NodeFail) && !preempted {
                    return wrong("it was sent back to the queue");
                }
            }
            Some(EndCause::NodeFail) => {
                if state != JobState::NodeFail {
                    return wrong("a node failed");
                }
            }
            Some(EndCause::Released(released)) => {
                let want = if released.success() {
                    JobState::Completed
                } else {
                    JobState::Failed
                };
                if !self
                    .released
                    .get(&job.id)
                    .is_some_and(|sent| sent.contains(released))
                {
                    return wrong("nobody gave it back with that status");
                }
                if job.node_end == NodeEnd::Ended && (state, exit) != (want, *released) {
                    let why = format!(
                        "salloc gave it back with {}:{}",
                        released.code, released.signal
                    );
                    return wrong(&why);
                }
            }
            // A guest that was over before it could leave is judged like any other, and so
            // is a job that was over before its client was missed.
            Some(EndCause::Done | EndCause::Yield | EndCause::ClientGone) | None => {
                let gone = self.facts.causes.get(&run) == Some(&EndCause::ClientGone);
                if gone && state == JobState::Cancelled {
                    return wrong("it was over before its client went away");
                }
                let Some(alloc) = &job.alloc else {
                    return if state == JobState::Cancelled {
                        Ok(())
                    } else {
                        wrong("it never ran")
                    };
                };
                // A node lost after the run was already being ended changes nothing.
                if job.node_end == NodeEnd::Lost && !self.facts.causes.contains_key(&run) {
                    return if state == JobState::NodeFail {
                        Ok(())
                    } else {
                        wrong("a node was lost")
                    };
                }
                let ends: BTreeSet<_> = natural.values().map(|n| n.1 as u8).collect();
                let has = |e: NodeEnd| ends.contains(&(e as u8));
                if has(NodeEnd::Lost) || has(NodeEnd::BadNode) {
                    return Ok(());
                }
                if early.values().any(|seen| seen.1 == NodeEnd::ClientGone) {
                    return if state == JobState::Cancelled {
                        Ok(())
                    } else {
                        wrong("its client went away")
                    };
                }
                let limit = has(NodeEnd::TimeLimit);
                let memory = has(NodeEnd::OutOfMemory) || has(NodeEnd::ShardLimit);
                let bad_job = has(NodeEnd::BadJob);
                if limit || memory || bad_job {
                    let fits = (limit && state == JobState::Timeout)
                        || (memory && state == JobState::OutOfMemory)
                        || (bad_job && state == JobState::Failed);
                    return if fits {
                        Ok(())
                    } else {
                        wrong(&format!("a node saw {natural:?}"))
                    };
                }
                // A part that was over by itself when it was asked to leave, or when its
                // client was missed, counts like one that had ended before.
                let counted = match self.facts.causes.get(&run) {
                    Some(EndCause::Yield | EndCause::ClientGone) => &natural,
                    Some(
                        EndCause::Done
                        | EndCause::Released(_)
                        | EndCause::Cancelled(_)
                        | EndCause::Requeue { .. }
                        | EndCause::NodeFail
                        | EndCause::GpuIdle
                        | EndCause::ScopeEnded
                        | EndCause::UsageLimit,
                    )
                    | None => &early,
                };
                let of_job = match job.spec.kind {
                    JobKind::Batch => counted.get(&0).map(|n| n.0),
                    JobKind::Run => {
                        let all = counted.len() == alloc.nodes.len();
                        let worst = counted.values().fold(ok, |w, n| w.worst(n.0));
                        (all || !worst.success()).then_some(worst)
                    }
                    JobKind::Alloc => None,
                };
                let Some(of_job) = of_job else {
                    return Ok(());
                };
                let want = if of_job.success() {
                    JobState::Completed
                } else {
                    JobState::Failed
                };
                if (state, exit) != (want, of_job) {
                    let why = format!("its processes ended with {}:{}", of_job.code, of_job.signal);
                    return wrong(&why);
                }
            }
        }
        Ok(())
    }
}
