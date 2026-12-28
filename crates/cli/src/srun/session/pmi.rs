//! The hub of an MPI step: what the PMI servers of its nodes have to tell each other goes by
//! way of `srun`, which has a connection to every node; and what happens when a rank aborts.

use std::collections::VecDeque;

use purr_core::mpi::{Down, Hub, Mpi, Up};
use purr_core::step::ToStep;
use rustix::process::Signal;

use super::{FORCE_WAIT, Session, Timer};

/// Bytes on their way to a node beyond which more is kept here, so that the data of a large
/// fence is not copied for every node at once.
const AHEAD: usize = 4 << 20;

#[derive(Default)]
pub(super) struct Pmi {
    /// The step offers its tasks PMI, so a node that is lost ends it.
    pub(super) offered: bool,
    /// The names of the nodes of the step, in its order.
    nodes: Vec<String>,
    hub: Hub,
    /// What waits to be sent to each node.
    waiting: Vec<VecDeque<Down>>,
    /// A rank has asked for the step to end.
    aborted: bool,
    /// The status `srun` then ends with, which PMIx says and PMI-1 and PMI-2 do not.
    status: Option<i32>,
}

impl Pmi {
    pub(super) fn new(mpi: Mpi) -> Self {
        Self {
            offered: mpi != Mpi::None,
            ..Self::default()
        }
    }

    /// The status `srun` is to end with, if a rank asked for one.
    pub(super) fn status(&self) -> Option<i32> {
        self.status
    }

    pub(super) fn set_nodes(&mut self, nodes: Vec<String>) {
        if !self.offered {
            return;
        }
        self.waiting = nodes.iter().map(|_| VecDeque::new()).collect();
        self.nodes = nodes;
    }
}

impl Session<'_> {
    /// What the PMI server of the node at `link` says.
    pub(super) fn pmi_heard(&mut self, link: usize, said: Up) {
        if let Up::Abort { code, .. } = said {
            return self.pmi_abort(code);
        }
        let name = &self.links[link].node;
        let Some(from) = self.pmi.nodes.iter().position(|n| n == name) else {
            return;
        };
        for (to, down) in self.pmi.hub.hear(from as u32, said) {
            if let Some(queue) = self.pmi.waiting.get_mut(to as usize) {
                queue.push_back(down);
            }
        }
        self.pmi_send();
    }

    /// Sends what waits for the nodes, as far as their connections take it. What is for a node
    /// that is over is answered in its stead.
    pub(super) fn pmi_send(&mut self) {
        for i in 0..self.pmi.waiting.len() {
            if self.pmi.waiting[i].is_empty() {
                continue;
            }
            let name = &self.pmi.nodes[i];
            let Some(link) = self.links.iter_mut().find(|l| l.node == *name) else {
                // Not joined yet: what is for it waits.
                continue;
            };
            let Some(end) = &mut link.end else {
                let gone = i as u32;
                for down in std::mem::take(&mut self.pmi.waiting[i]) {
                    if let Down::From { node, .. } = down
                        && let Some(queue) = self.pmi.waiting.get_mut(node as usize)
                        && node != gone
                    {
                        queue.push_back(Down::Gone { node: gone });
                    }
                }
                continue;
            };
            while end.backlog() < AHEAD
                && let Some(down) = self.pmi.waiting[i].pop_front()
            {
                end.queue(&ToStep::Mpi(down));
                // A full socket is flushed by the loop; a broken one shows when read.
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=poll loop drains socket backlog and surfaces broken link on read
                let _ = end.flush();
            }
        }
    }

    /// Ends the tasks of every node, as Slurm does when a rank aborts.
    pub(super) fn pmi_abort(&mut self, code: Option<i32>) {
        if self.pmi.aborted {
            return;
        }
        self.pmi.aborted = true;
        self.pmi.status = code;
        self.flush_output();
        self.say("Job step aborted: Waiting up to 32 seconds for job step to finish.");
        // Nodes that were not told to start their tasks are not told any more.
        self.held.clear();
        self.forward(Signal::KILL);
        self.after(Timer::Force, FORCE_WAIT);
    }
}
