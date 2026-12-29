//! How long jobs may wait: the first one keeps the start it was promised, and guests make room
//! in time.

use std::collections::BTreeSet;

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

/// The highest-ranked owner placement that waits for room. Evaluate
/// priority on the eligible partition, since an inaccessible high-tier
/// partition does not promote the job in another queue.
pub(super) fn head_of_queue(core: &Core) -> Option<(JobId, u16)> {
    core.scheduler()
        .owner_reasons()
        .filter(|(_, _, reason)| reason.is_for_nodes() && *reason != Reason::ReqNodeNotAvail)
        .filter_map(|(id, part, _)| {
            let cfg = core.part_config(part)?;
            let job = core.state().jobs.get(id)?;
            Some((id, cfg.priority_tier, job.priority))
        })
        .max_by_key(|&(id, tier, priority)| (tier, priority, std::cmp::Reverse(id)))
        .map(|(id, tier, _)| (id, tier))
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
            .filter(|s| !wants_theirs(s.job))
            .filter(|s| {
                let tier = ctl.core.part_config(s.part).map(|p| p.priority_tier);
                let first = tier.is_some_and(|tier| Some((s.job, tier)) == head);
                sched.is_arriving(s.job) || first && !in_its_own_way(s.job)
            })
            .map(|s| s.job)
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

#[cfg(test)]
mod tests {
    use super::*;
    use purr_core::cluster::{ClusterConfig, NodeConfig, PartitionConfig};
    use purr_core::ids::ConnId;
    use purr_core::machine::{Effect, Input};
    use purr_core::msg::{Hardware, NodeHello, Reply, Request};
    use purr_core::spec::{Cred, JobSpec, Resources};
    use purr_core::state::State;

    #[test]
    fn first_waiting_owner_uses_the_tier_of_an_eligible_entry() {
        let nodes = vec!["n0".into()];
        let main = PartitionConfig::simple("main", nodes.clone());
        let mut debug = PartitionConfig::simple("debug", nodes);
        debug.priority_tier = 2;
        debug.max_time = Span::from_secs(120);
        let mut config = ClusterConfig {
            nodes: vec![NodeConfig::simple("n0", 2, 1, 4096)],
            partitions: vec![main, debug],
            ..ClusterConfig::default()
        };
        let now = Time(0);
        let mut core = Core::new(config.clone(), State::default(), now);
        core.handle(
            now,
            Input::Hello {
                conn: ConnId(1),
                hello: Box::new(NodeHello {
                    name: "n0".into(),
                    version: String::new(),
                    epoch: [1; 16],
                    hardware: Hardware {
                        sockets: 1,
                        cores_per_socket: 2,
                        threads_per_core: 1,
                        mem_mb: 4096,
                        ..Hardware::default()
                    },
                    running: Vec::new(),
                    finished: Vec::new(),
                }),
            },
        );
        let mut submit = |parts: &[&str], cpus, seconds| {
            core.handle(
                now,
                Input::Request {
                    conn: ConnId(2),
                    caller: Cred::default().into(),
                    request: Request::Submit(Box::new(JobSpec {
                        partitions: parts.iter().map(|p| (*p).into()).collect(),
                        res: Resources {
                            ntasks: Some(1),
                            cpus_per_task: Some(cpus),
                            ..Resources::default()
                        },
                        limit: Some(Span::from_secs(seconds)),
                        ..JobSpec::default()
                    })),
                },
            );
            core.settle(now);
            core.take()
                .effects
                .iter()
                .find_map(|e| match e {
                    Effect::Reply(ConnId(2), Reply::Submitted { job, .. }) => Some(*job),
                    _ => None, // exhaustive-ok: guarded submission reply
                })
                .unwrap()
        };
        submit(&["main"], 2, 300);
        let earlier = submit(&["main"], 1, 300);
        let alternate = submit(&["main", "debug"], 1, 300);
        assert_eq!(head_of_queue(&core), Some((earlier, 1)));

        config.partitions[1].max_time = Span::from_secs(600);
        core.handle(now, Input::Configured(Box::new(config)));
        core.settle(now);
        assert_eq!(head_of_queue(&core), Some((alternate, 2)));
    }
}
