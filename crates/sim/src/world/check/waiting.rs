//! How long jobs may wait: the first one keeps the start it was promised, and guests make room
//! in time.

use std::collections::BTreeSet;
use std::sync::Arc;

use purr_core::event::Event;
use purr_core::ids::{JobId, NodeIdx};
use purr_core::job::{EndCause, Job, NodeEnd, Reason};
use purr_core::license;
use purr_core::machine::Core;
use purr_core::time::{Span, Time};

use super::{Promise, World, budgets};
use crate::world::ctl::Ctl;

/// Whether an event may rightly move a promised start: resources go away, or someone
/// changes what the plan was made from.
pub(in crate::world) fn disturbs(event: &Event) -> bool {
    matches!(
        event,
        Event::NodeSet { .. }
            | Event::NodeSeen { .. }
            | Event::Layouts(_)
            | Event::Suspended { .. }
            | Event::Resumed { .. }
            | Event::Changed { .. }
            | Event::Held { .. }
            | Event::Requeued { .. }
            | Event::Undone { .. }
            | Event::PartitionSet { .. }
            | Event::Reprioritized(_)
            | Event::Reserved(_)
            | Event::Unreserved(_)
    ) || matches!(event, Event::NodeDone { report, .. } if report.end == NodeEnd::Lost)
}

/// Whether `a` comes before `b` in the queue.
fn outranks(core: &Core, a: &Job, b: &Job) -> bool {
    let tier = |j: &Job| {
        (j.parts.iter())
            .filter_map(|p| core.part_config(*p))
            .map(|p| p.priority_tier)
            .max()
    };
    (tier(a), a.priority, std::cmp::Reverse(a.id)) > (tier(b), b.priority, std::cmp::Reverse(b.id))
}

/// The first of the owners that wait for room. One whose nodes are out of service is in nobody's
/// way.
pub(super) fn head_of_queue(core: &Core) -> Option<JobId> {
    let sched = core.scheduler();
    let owner = |j: &&Arc<Job>| {
        let mut parts = j.parts.iter().filter_map(|p| core.part_config(*p));
        parts.any(|p| !p.sharing.spare)
    };
    let waits = |j: &&Arc<Job>| {
        j.reason.is_for_nodes()
            && j.reason != Reason::ReqNodeNotAvail
            && sched.is_queued(j.id)
            && !sched.is_arriving(j.id)
    };
    let all = core.state().jobs.iter().filter(waits).filter(owner);
    let first = all.reduce(|a, b| if outranks(core, b, a) { b } else { a });
    first.map(|j| j.id)
}

/// Why the first waiting job may be past the start it was promised: a job on its nodes is
/// late, being ended or stopped, or one that comes first got in.
fn excused(core: &Core, promise: &Promise, now: Time, patience: Span) -> bool {
    let st = core.state();
    let Some(job) = st.jobs.get(promise.job) else {
        return true;
    };
    let nodes: BTreeSet<NodeIdx> = (job.parts.iter())
        .filter_map(|p| core.part_config(*p))
        .flat_map(|p| p.nodes.iter().filter_map(|n| st.node(n)))
        .collect();
    let grace = core.config().params.over_time;
    // Licences are the whole cluster's, so whoever holds one that it wants is in its way.
    let wanted: BTreeSet<&str> = (job.spec.res.licenses().and_then(license::parse).iter())
        .flat_map(|l| l.items.iter().map(|i| i.0))
        .collect();
    st.jobs.iter().filter(|j| j.holds_resources()).any(|j| {
        let there = (j.alloc.iter().flat_map(|a| &a.nodes)).any(|n| nodes.contains(&n.node));
        let shares = (j.alloc.iter().flat_map(|a| &a.licenses))
            .any(|l| wanted.contains(l.0.as_str()) || budgets::takes(core, job, |key| key == l.0));
        let late = j
            .start
            .is_some_and(|s| s + j.suspended_for + j.limit + grace < now);
        // A guest moves the start of an owner only if it takes longer to leave than it may, or
        // holds licences past its time, which nobody takes from it.
        if j.alloc.as_ref().is_some_and(|a| a.guest) {
            let slow = there && j.ending.as_ref().is_some_and(|e| now - e.since > patience);
            return slow || shares && (j.ending.is_some() || late);
        }
        let got_in = j.start.is_some_and(|s| s >= promise.made) && outranks(core, j, job);
        (there || shares) && (j.ending.is_some() || j.suspended.is_some() || late || got_in)
    })
}

impl World<'_> {
    /// The first waiting job keeps the start it was promised unless something that the plan
    /// could not know of gets in the way.
    pub(in crate::world) fn check_promise(&mut self) {
        let Some(ctl) = &self.ctl else {
            return;
        };
        let core = &ctl.core;
        let sched = core.scheduler();
        let disturbed = std::mem::take(&mut self.facts.disturbed);
        let patience = self.patience();
        // A job that has its place by then may take the patience to move in.
        if let Some(p) = &self.facts.promise
            && !disturbed
            && sched.is_arriving(p.job)
        {
            if self.now > p.at + patience && !excused(core, p, self.now, patience) {
                let why = format!(
                    "job {} was promised {:?} and still waits for guests at {:?}",
                    p.job, p.at, self.now
                );
                self.fail(why);
            }
            return;
        }
        let mut planned = sched.planned().iter();
        let Some(&(job, at)) = planned.find(|(j, _)| !sched.is_arriving(*j)) else {
            self.facts.promise = None;
            return;
        };
        match &self.facts.promise {
            Some(p) if p.job == job && !disturbed => {
                if self.now > p.at && !excused(core, p, self.now, patience) {
                    let holding: Vec<String> = (core.state().jobs.iter())
                        .filter(|j| j.holds_resources())
                        .map(|j| {
                            let on: Vec<u32> = (j.alloc.iter().flat_map(|a| &a.nodes))
                                .map(|n| n.node.0)
                                .collect();
                            let ending = j.ending.as_ref().map(|e| e.cause);
                            format!(
                                "{} on {on:?} since {:?} for {:?} {ending:?}",
                                j.id, j.start, j.limit
                            )
                        })
                        .collect();
                    let why = format!(
                        "job {job} was promised {:?} at {:?} and still waits at {:?}, for no reason; holding: {}",
                        p.at,
                        p.made,
                        self.now,
                        holding.join(", ")
                    );
                    self.fail(why);
                }
            }
            _ => {
                let made = self.now;
                self.facts.promise = (at >= made).then_some(Promise { job, at, made });
            }
        }
    }

    /// Owners that have their places, and the first in the queue if it would start without
    /// guests, start at the latest the patience after that, unless something breaks or
    /// something changes.
    pub(in crate::world) fn check_owners(&mut self) {
        if !self.setup.guests {
            return;
        }
        let held = self.held_up();
        self.facts.held_up.retain(|job, _| held.contains(job));
        for job in held {
            let since = *self.facts.held_up.entry(job).or_insert(self.now);
            let waited = self.now - since;
            if waited > self.patience() {
                let why =
                    format!("job {job} would have started {waited:?} ago if there were no guests");
                self.fail(why);
            }
        }
    }

    /// An owner that comes first may push back one that waits for guests to leave.
    pub(in crate::world) fn check_overtaken(&mut self, event: &Event) {
        let Event::Started { run, alloc, .. } = event else {
            return;
        };
        let (false, Some(ctl)) = (alloc.guest, &self.ctl) else {
            return;
        };
        let jobs = &ctl.replay.jobs;
        let Some(first) = jobs.get(run.job) else {
            return;
        };
        let behind = |id: &JobId| jobs.get(*id).is_some_and(|j| outranks(&ctl.core, first, j));
        self.facts.held_up.retain(|id, _| !behind(id));
    }

    /// How long guests may take to leave: the longest grace of a spare partition, and a
    /// moment. A guest keeps the grace it was launched with, whatever became of its partition.
    pub(in crate::world) fn patience(&self) -> Span {
        let spare = self.original.partitions.iter().filter(|p| p.sharing.spare);
        let grace = spare.map(|p| p.sharing.grace).max().unwrap_or(Span(0));
        grace + Span::from_secs(2)
    }

    /// Owners that would start now without guests and should not have to wait much longer
    /// with them: those that have their places, and the first in the queue. None while some
    /// guest that is leaving has no way to hear of it.
    fn held_up(&self) -> BTreeSet<JobId> {
        let none = BTreeSet::new;
        let Some(ctl) = &self.ctl else {
            return none();
        };
        // Nothing is heard of while the log is behind.
        if self.now < self.slow_log_until || ctl.log_free > self.now + Span(5) {
            return none();
        }
        let guests: Vec<_> = (ctl.core.state().jobs.iter())
            .filter(|j| j.holds_resources() && j.alloc.as_ref().is_some_and(|a| a.guest))
            .collect();
        if guests.is_empty() {
            return none();
        }
        // One that ends for another reason has as long as any job to do so.
        let other = |c: EndCause| c != EndCause::Yield;
        if (guests.iter()).any(|j| j.ending.as_ref().is_some_and(|e| other(e.cause))) {
            return none();
        }
        let mut alone = ctl.core.scheduler().clone();
        for job in &guests {
            for (i, a) in job.alloc.iter().flat_map(|a| &a.nodes).enumerate() {
                if job.active.contains(i) {
                    if job.ending.is_some() && !self.hears(ctl, a.node) {
                        return none();
                    }
                    alone.free_node(job.id, a.node, self.now);
                }
            }
        }
        let mut starts = Vec::new();
        alone.run(self.now, usize::MAX, &mut starts, &mut Vec::new());
        // An array whose tasks run as guests has reached its limit by them as much as by any.
        let taken: BTreeSet<JobId> = (guests.iter())
            .filter_map(|j| j.array.map(|a| a.base))
            .collect();
        let own = |id: JobId| {
            let base = ctl
                .core
                .state()
                .jobs
                .get(id)
                .and_then(|j| j.array)
                .map(|a| a.base);
            base.is_none_or(|b| !taken.contains(&b))
        };
        let sched = ctl.core.scheduler();
        let head = head_of_queue(&ctl.core);
        // What is planned for a job under one of its partitions is in its way under the next.
        let in_its_own_way = |id: JobId| {
            let job = ctl.core.state().jobs.get(id);
            let several = job.is_some_and(|j| j.parts.len() > 1);
            several && sched.planned().iter().any(|(job, _)| *job == id)
        };
        // Licences are not taken back from guests, so one who wants some of theirs may wait
        // for them to end.
        let lent: BTreeSet<&str> = (guests.iter())
            .flat_map(|j| j.alloc.iter().flat_map(|a| &a.licenses))
            .map(|l| l.0.as_str())
            .collect();
        let wants_theirs = |id: JobId| {
            let job = ctl.core.state().jobs.get(id);
            let asked = job
                .and_then(|j| j.spec.res.licenses())
                .and_then(license::parse);
            asked.is_some_and(|l| l.items.iter().any(|i| lent.contains(i.0)))
                || job.is_some_and(|j| budgets::takes(&ctl.core, j, |key| lent.contains(key)))
        };
        (starts.into_iter())
            .filter(|s| !s.alloc.guest && own(s.job))
            .map(|s| s.job)
            .filter(|id| !wants_theirs(*id))
            .filter(|id| sched.is_arriving(*id) || Some(*id) == head && !in_its_own_way(*id))
            .collect()
    }

    /// True if orders reach a node and its reports come back.
    fn hears(&self, ctl: &Ctl, node: NodeIdx) -> bool {
        let Some(n) = self.nodes.get(node.idx()) else {
            return false;
        };
        let wire = n.conn.and_then(|c| self.wires.get(&c));
        n.running
            && n.welcomed
            && ctl.link.get(&node) == n.conn.as_ref()
            && wire.is_some_and(|w| !w.cut_to_ctl && !w.cut_to_peer)
    }
}
