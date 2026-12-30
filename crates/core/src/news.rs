//! What happens in the cluster, as others are told: the events that mean something outside,
//! with names in place of indices.

use serde::{Deserialize, Serialize};

/// Next ticket after a closed range in an offline event segment.
#[must_use]
pub fn next_ticket(expected: u64, first: u64, last: u64) -> Option<u64> {
    if first != expected || last < first {
        return None;
    }
    last.checked_add(1)
}

use crate::cluster::{NodeAdmin, PartitionState};
use crate::event::Event;
use crate::hostlist;
use crate::ids::JobId;
use crate::job::{ArrayTask, EndCause, Exit, JobState, Reason};
use crate::msg::JobSel;
use crate::scope::{self, End};
use crate::state::State;
use crate::time::Time;

/// First position after which to send retained changes. A different value
/// from the follower's cursor signals a gap. See PurrProofs.Journal.
#[must_use]
pub fn resume(oldest: u64, latest: u64, seen: u64) -> u64 {
    seen.max(oldest).min(latest)
}

/// Something that has happened.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct News {
    /// Position in the history of the cluster. It only grows, also from one start of the
    /// controller to the next, but not always by one.
    pub position: u64,
    /// When.
    pub at: Time,
    /// What.
    pub what: What,
}

/// What has happened to whom.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum What {
    /// To a job.
    Job {
        /// Which. An array is submitted under the id of its first task.
        id: JobId,
        /// Which attempt.
        attempt: u32,
        /// Its place in an array.
        array: Option<ArrayTask>,
        /// Its name.
        name: String,
        /// Its user.
        uid: u32,
        /// Its scope.
        scope: Option<String>,
        /// What.
        step: Step,
    },
    /// To a scope: it was opened, or it is over and why.
    Scope {
        /// Its user.
        uid: u32,
        /// Its path.
        path: String,
        /// Why it is over, if it is.
        ended: Option<End>,
    },
    /// The state of a node was changed, by hand or because the node fell silent.
    Node {
        /// Which.
        name: String,
        /// The new state.
        admin: NodeAdmin,
        /// The reason given.
        reason: Option<String>,
    },
    /// The state of a partition was changed by hand.
    Partition {
        /// Which.
        name: String,
        /// The new state.
        state: PartitionState,
    },
}

/// A step in the life of a job.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Step {
    /// Queued. For an array, with its number of tasks.
    Submitted(Option<u32>),
    /// Put on hold.
    Held,
    /// Released from a hold.
    Released,
    /// Changed by a request.
    Changed,
    /// Began to run.
    Started {
        /// In which partition.
        partition: String,
        /// On which nodes, as a host list.
        nodes: String,
        /// With how many CPUs in total.
        cpus: u32,
    },
    /// Its processes were stopped.
    Suspended,
    /// Its processes continue.
    Resumed,
    /// Is being ended; it still holds its resources.
    Ending(EndCause),
    /// Went back to the queue, on hold or not.
    Requeued(bool),
    /// Over.
    Finished {
        /// How.
        state: JobState,
        /// With which exit status.
        exit: Exit,
        /// Why.
        reason: Reason,
    },
    /// A cancellation was taken back.
    Restored,
    /// Progress and checkpoint lifecycle.
    Work(crate::work::Notice),
}

/// What a follower wants to hear of. Empty lists do not restrict anything.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewsFilter {
    /// Everything after this position; without one, what happens from now on.
    pub since: Option<u64>,
    /// About these jobs or arrays.
    pub jobs: Vec<JobSel>,
    /// About jobs and scopes of these users.
    pub uids: Vec<u32>,
    /// About this scope, those below it, and their jobs.
    pub scope: Option<String>,
}

impl NewsFilter {
    /// Whether something is to be told.
    #[must_use]
    pub fn wants(&self, what: &What) -> bool {
        let mine = |uid: &u32| self.uids.is_empty() || self.uids.contains(uid);
        let inside = |path: Option<&str>| {
            let outer = self.scope.as_deref();
            outer.is_none_or(|outer| path.is_some_and(|p| scope::is_within(p, outer)))
        };
        match what {
            What::Job {
                id,
                array,
                uid,
                scope,
                ..
            } => {
                let named = || self.jobs.iter().any(|sel| sel.names(*id, *array));
                mine(uid) && inside(scope.as_deref()) && (self.jobs.is_empty() || named())
            }
            What::Scope { uid, path, .. } => {
                mine(uid) && inside(Some(path)) && self.jobs.is_empty()
            }
            What::Node { .. } | What::Partition { .. } => {
                self.jobs.is_empty() && self.uids.is_empty() && self.scope.is_none()
            }
        }
    }
}

/// What a follower is told at once.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewsView {
    /// Everything up to here has been told now.
    pub position: u64,
    /// What happened after the first and up to the second of these positions is not known any
    /// more, or does not belong to this cluster's history.
    pub gap: Option<(u64, u64)>,
    /// What has happened, in order.
    pub news: Vec<News>,
}

impl What {
    /// What there is to tell about an event, and the event's own time if it has one. `st` is
    /// the state immediately after this event, before another can change its job.
    #[must_use]
    pub fn of(event: &Event, st: &State) -> Option<(Self, Option<Time>)> {
        let (job, step, at) = match event {
            Event::Submitted {
                first, tasks, at, ..
            } => {
                let count = (!tasks.is_empty()).then_some(tasks.len() as u32);
                (*first, Step::Submitted(count), Some(*at))
            }
            Event::Started {
                run,
                part,
                alloc,
                at,
                ..
            } => {
                let node = |i: u32| st.node_names.get(i as usize).map_or("", String::as_str);
                let nodes: Vec<&str> = alloc.nodes.iter().map(|n| node(n.node.0)).collect();
                let step = Step::Started {
                    partition: st.part_names.get(part.idx()).cloned().unwrap_or_default(),
                    nodes: hostlist::compress(&nodes),
                    cpus: alloc.nodes.iter().map(|n| n.cpus).sum(),
                };
                (run.job, step, Some(*at))
            }
            Event::Ending { run, cause, at } => (run.job, Step::Ending(*cause), Some(*at)),
            Event::Work {
                run, at, notice, ..
            } => (run.job, Step::Work(*notice), Some(*at)),
            Event::Finished {
                run,
                state,
                exit,
                reason,
                at,
                ..
            } => {
                let (state, exit, reason) = (*state, *exit, *reason);
                let step = Step::Finished {
                    state,
                    exit,
                    reason,
                };
                (run.job, step, Some(*at))
            }
            Event::Requeued { run, hold, at, .. } => {
                (run.job, Step::Requeued(hold.is_some()), Some(*at))
            }
            Event::Undone { run, at } => (run.job, Step::Restored, Some(*at)),
            Event::Held { job, hold, at } => {
                let step = if hold.is_some() {
                    Step::Held
                } else {
                    Step::Released
                };
                (*job, step, *at)
            }
            Event::Changed { job, .. } | Event::JobResized { job, .. } => {
                (*job, Step::Changed, None)
            }
            Event::Artifact(item) => (item.run.job, Step::Changed, None),
            Event::Suspended { job, at, .. } => (*job, Step::Suspended, Some(*at)),
            Event::Resumed { job, at } => (*job, Step::Resumed, Some(*at)),
            Event::NodeSet { node, status, .. } => {
                let what = Self::Node {
                    name: st.node_names.get(node.idx())?.clone(),
                    admin: status.admin,
                    reason: status.reason.as_ref().map(|r| r.text.clone()),
                };
                return Some((what, None));
            }
            Event::PartitionSet { part, state } => {
                let name = st.part_names.get(part.idx())?.clone();
                let state = *state;
                return Some((Self::Partition { name, state }, None));
            }
            Event::ScopeOpened { uid, path, at, .. } => {
                let (uid, path, ended) = (*uid, path.clone(), None);
                return Some((Self::Scope { uid, path, ended }, Some(*at)));
            }
            Event::ScopeEnded { uid, path, why, at } => {
                let (uid, path, ended) = (*uid, path.clone(), Some(*why));
                return Some((Self::Scope { uid, path, ended }, Some(*at)));
            }
            Event::Named(..)
            | Event::Service(_)
            | Event::Sweep { .. }
            | Event::Phase { .. }
            | Event::NodeDone { .. }
            | Event::NodeSeen { .. }
            | Event::Purged(_)
            | Event::Reprioritized(_)
            | Event::Accrual(_)
            | Event::Eligible { .. }
            | Event::Mail(_)
            | Event::Reboot(..)
            | Event::MemoryReleased(..)
            | Event::Layouts(_)
            | Event::ScopeResumed { .. }
            | Event::ScopeSpent { .. }
            | Event::ScopesForgotten { .. }
            | Event::Reserved(_)
            | Event::Unreserved(_)
            | Event::Accounts(_)
            | Event::GpuProfile { .. }
            | Event::PowerProfile { .. }
            | Event::Routed { .. }
            | Event::Relicensed { .. }
            | Event::Crontab(_)
            | Event::Trigger(_)
            | Event::SuspendUpdated { .. }
            | Event::EpochFence { .. }
            | Event::DynamicNode(_)
            | Event::Ecosystem(_)
            | Event::PartitionConfigUpdated { .. } => return None,
        };
        let known = st.jobs.get(job)?;
        let attempt = match event {
            Event::Started { run, .. }
            | Event::Work { run, .. }
            | Event::Ending { run, .. }
            | Event::Finished { run, .. }
            | Event::Requeued { run, .. }
            | Event::Undone { run, .. } => run.attempt,
            _ => known.attempt,
        };
        let what = Self::Job {
            id: job,
            attempt,
            // An array is submitted as a whole.
            array: known
                .array
                .filter(|_| !matches!(step, Step::Submitted(Some(_)))),
            name: known.spec.name.clone(),
            uid: known.spec.cred.uid,
            scope: known.spec.scope.clone(),
            step,
        };
        Some((what, at))
    }
}
