//! Optional owner cancellation for a tree already formed by a launch.
//! Only the durable End effects in Server::release can reveal an opening.
//! The scheduler retains its ordinary per-node ending and reporting rules.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use purr_core::ids::{ConnId, NodeIdx, Run};
use purr_core::job::EndCause;
use purr_core::msg::{CancelOpening, CtlMsg, RunInfo};

use super::Server;

const MAX_RUNS: usize = 1024;
const MAX_RANKS: usize = 65_536;
const RETRY: Duration = Duration::from_millis(250);
const PER_TURN: usize = 128;

#[derive(Clone, Copy)]
struct Target {
    connection: u64,
    rank: usize,
    armed: bool,
}

struct Plan {
    owner: u32,
    opening: CancelOpening,
    digest: [u8; 32],
    targets: HashMap<NodeIdx, Target>,
}

/// A single batch of matching durable effects. Reconnection and later
/// reconciliation effects can never be mistaken for this first delivery.
struct Sending {
    run: Run,
    owner: u32,
    deadline: Instant,
    targets: HashMap<NodeIdx, Target>,
}

#[derive(Default)]
pub(super) struct Cancellations {
    capable: HashSet<u64>,
    armed: HashMap<Run, Plan>,
    ranks: usize,
    sending: Option<Sending>,
    waiting: HashMap<(Run, NodeIdx), (Target, u32)>,
    deadlines: VecDeque<(Instant, Run, NodeIdx)>,
}

impl Cancellations {
    pub(super) fn connected(&mut self, connection: u64) {
        self.capable.insert(connection);
    }

    pub(super) fn disconnected(&mut self, connection: u64) {
        self.capable.remove(&connection);
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.deadlines.front().map(|entry| entry.0)
    }

    pub(super) fn end_batch(&mut self) {
        self.sending = None;
    }

    fn take(&mut self, run: Run) -> Option<Plan> {
        let plan = self.armed.remove(&run)?;
        self.ranks -= plan.targets.len();
        Some(plan)
    }

    pub(super) fn forget(&mut self, run: Run) {
        self.take(run);
    }

    /// All peers must have advertised support on their current node sockets.
    /// On a mixed deployment, resource pressure or missing randomness the
    /// ordinary launch and direct cancellation remain available.
    pub(super) fn prepare(&mut self, info: &RunInfo, nodes: &HashMap<NodeIdx, u64>) {
        self.forget(info.run);
        if self.armed.len() >= MAX_RUNS || info.peers.len() > MAX_RANKS - self.ranks {
            return;
        }
        let mut targets = HashMap::with_capacity(info.peers.len());
        for (rank, peer) in info.peers.iter().enumerate() {
            let Some(&connection) = nodes.get(&peer.node) else {
                return;
            };
            if !self.capable.contains(&connection) {
                return;
            }
            targets.insert(
                peer.node,
                Target {
                    connection,
                    rank,
                    armed: false,
                },
            );
        }
        if targets.len() != info.peers.len() || targets.len() < 2 {
            return;
        }
        let mut opening = CancelOpening([0; 32]);
        if purr_sys::os::random(&mut opening.0).is_err() {
            return;
        }
        let digest = purr_net::relay::digest(&opening.0);
        self.ranks += targets.len();
        self.armed.insert(
            info.run,
            Plan {
                owner: info.spec.cred.uid,
                opening,
                digest,
                targets,
            },
        );
    }

    pub(super) fn received(&mut self, run: Run, node: NodeIdx, id: u64) {
        let key = (run, node);
        if self
            .waiting
            .get(&key)
            .is_some_and(|(t, _)| t.connection == id)
        {
            self.waiting.remove(&key);
        }
    }

    fn defer(&mut self, run: Run, node: NodeIdx, owner: u32, current: Option<u64>) -> bool {
        let Some(batch) = self.sending.as_mut() else {
            return false;
        };
        if batch.run != run || batch.owner != owner {
            return false;
        }
        let Some(target) = batch.targets.remove(&node) else {
            return false;
        };
        if current != Some(target.connection) || self.deadlines.len() >= MAX_RANKS {
            return false;
        }
        self.waiting.insert((run, node), (target, owner));
        self.deadlines.push_back((batch.deadline, run, node));
        true
    }
}

impl Server {
    pub(super) fn arm_cancel(&mut self, node: NodeIdx, run: Run, rank: u32, width: u8) {
        let Some(plan) = self.cancels.armed.get_mut(&run) else {
            return;
        };
        let Some(target) = plan.targets.get_mut(&node) else {
            return;
        };
        if target.rank != rank as usize || self.nodes.get(&node) != Some(&target.connection) {
            return;
        }
        target.armed = true;
        let arm = CtlMsg::ArmCancel(run, rank, width, plan.digest);
        self.send_node(node, &arm);
    }

    /// The root always receives the normal End. Defer only matching
    /// subsequent effects until delivery is acknowledged or RETRY expires.
    pub(super) fn defer_cancel(&mut self, node: NodeIdx, run: Run, cause: EndCause) -> bool {
        let EndCause::Cancelled(owner) = cause else {
            self.cancels.forget(run);
            return false;
        };
        if self.core.config().params.launch_tree == 0 {
            self.cancels.forget(run);
            return false;
        }
        if self
            .cancels
            .defer(run, node, owner, self.nodes.get(&node).copied())
        {
            return true;
        }
        let Some(mut plan) = self.cancels.take(run) else {
            return false;
        };
        let Some(job) = self.core.state().jobs.get(run.job) else {
            return false;
        };
        if plan.owner != owner
            || job.run() != run
            || job.ending.as_ref().is_none_or(|e| e.cause != cause)
            || plan.targets.get(&node).is_none_or(|t| t.rank != 0)
            || plan.targets.len() > MAX_RANKS - self.cancels.deadlines.len()
            || !plan.targets.iter().all(|(&n, t)| {
                t.armed
                    && job.active.contains(t.rank)
                    && self.nodes.get(&n) == Some(&t.connection)
                    && self.core.link(n).and_then(|l| l.conn) == Some(ConnId(t.connection))
            })
        {
            return false;
        }
        plan.targets.remove(&node);
        self.cancels.sending = Some(Sending {
            run,
            owner,
            targets: plan.targets,
            deadline: Instant::now() + RETRY,
        });
        self.send_node(node, &CtlMsg::SpreadCancel(run, plan.opening));
        false
    }

    /// One global deadline for the tree. A missing intermediate rank adds
    /// no extra waiting for its descendants. Limit work per event-loop turn.
    pub(super) fn retry_cancels(&mut self, now: Instant) {
        for _ in 0..PER_TURN {
            let Some((_, run, node)) = self.cancels.deadlines.pop_front_if(|d| d.0 <= now) else {
                break;
            };
            let Some((target, owner)) = self.cancels.waiting.remove(&(run, node)) else {
                continue;
            };
            let cause = EndCause::Cancelled(owner);
            let current = self.core.state().jobs.get(run.job).is_some_and(|job| {
                job.run() == run
                    && job.active.contains(target.rank)
                    && job.ending.as_ref().is_some_and(|e| e.cause == cause)
                    && job
                        .alloc
                        .as_ref()
                        .and_then(|a| a.nodes.get(target.rank))
                        .is_some_and(|n| n.node == node)
            });
            if current
                && self.nodes.get(&node) == Some(&target.connection)
                && self.core.link(node).and_then(|l| l.conn) == Some(ConnId(target.connection))
            {
                self.log.sparingly(format_args!(
                    "direct cancellation retry for {run} rank {}",
                    target.rank
                ));
                self.send_node(node, &CtlMsg::End { run, cause });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use purr_core::ids::JobId;

    fn sending(run: Run) -> Sending {
        Sending {
            run,
            owner: 52,
            deadline: Instant::now() + RETRY,
            targets: [
                (
                    NodeIdx(2),
                    Target {
                        connection: 22,
                        rank: 1,
                        armed: true,
                    },
                ),
                (
                    NodeIdx(3),
                    Target {
                        connection: 33,
                        rank: 2,
                        armed: true,
                    },
                ),
            ]
            .into(),
        }
    }

    #[test]
    fn retries_belong_to_one_batch_link_owner_and_attempt() {
        let run = Run {
            job: JobId(1),
            attempt: 0,
        };
        let later = Run { attempt: 1, ..run };
        let mut c = Cancellations {
            sending: Some(sending(run)),
            ..Cancellations::default()
        };
        let node = NodeIdx(2);
        assert!(!c.defer(later, node, 52, Some(22)));
        assert!(!c.defer(run, node, 0, Some(22)));
        assert!(c.defer(run, node, 52, Some(22)));
        assert!(!c.defer(run, node, 52, Some(22)));
        assert!(!c.defer(run, NodeIdx(3), 52, Some(34)));
        c.received(later, node, 22);
        c.received(run, node, 999);
        c.received(run, NodeIdx(3), 33);
        assert_eq!(c.waiting.len(), 1);
        c.received(run, node, 22);
        assert_eq!(c.waiting.len(), 0);
        c.sending = Some(sending(later));
        c.end_batch();
        assert!(!c.defer(later, node, 52, Some(22)));
    }

    #[test]
    fn one_deadline_for_all_ranks_and_direct_on_capacity_exhaustion() {
        let run = Run::default();
        let mut c = Cancellations {
            sending: Some(sending(run)),
            ..Cancellations::default()
        };
        assert!(c.defer(run, NodeIdx(2), 52, Some(22)));
        assert!(c.defer(run, NodeIdx(3), 52, Some(33)));
        assert_eq!(c.deadlines[0].0, c.deadlines[1].0);
        c.sending = Some(sending(Run { attempt: 1, ..run }));
        c.deadlines
            .resize(MAX_RANKS, (Instant::now(), run, NodeIdx(0)));
        assert!(!c.defer(Run { attempt: 1, ..run }, NodeIdx(2), 52, Some(22)));
        assert_eq!(c.waiting.len(), 2);
    }
}
