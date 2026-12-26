//! Job shapes: everything about a job that decides where and when it can run.
//!
//! Jobs with equal shapes are interchangeable to the scheduler. Shapes are interned, so
//! a decision about one job of a shape is remembered for all of them.

use std::hash::{Hash, Hasher};
use std::ops::Deref;
use std::sync::Arc;

use crate::ids::{GresIdx, NodeIdx, PartIdx};
use crate::job::Reason;
use crate::reserve::Stay;
use crate::sched::node::per_node;
use crate::sched::tops::Top;
use crate::spec::Per;
use crate::time::Time;

/// Memory demand of a shape, in MB.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum ShapeMem {
    /// Memory is not scheduled.
    None,
    PerNode(u32),
    PerCpu(u32),
    PerGpu(u32),
    Whole,
}

/// The nodes that could serve a shape, in increasing order. Equal lists are shared, so that
/// comparing and hashing shapes does not read them: a cluster has thousands of nodes and
/// thousands of shapes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Candidates(pub(super) Arc<[NodeIdx]>);

impl Hash for Candidates {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // Only the outline. Comparing a shared list with itself is free.
        (self.0.len(), self.0.first(), self.0.last()).hash(state);
    }
}

impl Deref for Candidates {
    type Target = [NodeIdx];

    fn deref(&self) -> &[NodeIdx] {
        &self.0
    }
}

/// Where nodes are noted that would do for a shape if they were empty; none if nowhere. That says
/// nothing about the shape, so they are all equal.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Example(pub(super) Option<u32>);

impl PartialEq for Example {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for Example {}

impl Hash for Example {
    fn hash<H: Hasher>(&self, _: &mut H) {}
}

/// A generic resource demand.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct ShapeGres {
    pub(super) kind: GresIdx,
    pub(super) model: Option<String>,
    pub(super) count: u32,
    pub(super) per: Per,
    pub(super) is_gpu: bool,
}

/// See the module documentation.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct Shape {
    pub(super) part: PartIdx,
    /// Nodes that could serve the shape if they were empty, in increasing order: with all of its
    /// tasks if it needs one node, otherwise with at least one task.
    pub(super) candidates: Candidates,
    pub(super) example: Example,
    /// Nodes that must be part of the allocation.
    pub(super) required: Vec<NodeIdx>,
    pub(super) min_nodes: u32,
    pub(super) max_nodes: u32,
    /// Total tasks; at least `min_nodes`.
    pub(super) tasks: u32,
    /// Most tasks on any one node.
    pub(super) node_tasks: u32,
    pub(super) cpus_per_task: u32,
    pub(super) one_thread: bool,
    pub(super) mem: ShapeMem,
    /// Most memory on any one node, in MB.
    pub(super) mem_most: u32,
    pub(super) gres: Vec<ShapeGres>,
    pub(super) exclusive: bool,
    /// Guests may use what a job of this shape holds but does not use.
    pub(super) lends: bool,
    /// The reservation it uses, by position.
    pub(super) holder: Option<u16>,
    pub(super) stay: Stay,
    /// Set if partition policy keeps jobs of this shape from starting at all.
    pub(super) blocked: Option<Reason>,
}

impl Shape {
    /// A placeholder that matches nothing.
    pub(super) fn vacant() -> Self {
        Self {
            part: PartIdx(0),
            candidates: Candidates(Arc::from([])),
            example: Example::default(),
            required: Vec::new(),
            min_nodes: 1,
            max_nodes: 1,
            tasks: 1,
            node_tasks: 1,
            cpus_per_task: 1,
            one_thread: false,
            mem: ShapeMem::None,
            mem_most: u32::MAX,
            gres: Vec::new(),
            exclusive: false,
            lends: false,
            holder: None,
            stay: Stay::default(),
            blocked: None,
        }
    }

    /// Nodes a one-node job may use.
    pub(super) fn single_candidates(&self) -> &[NodeIdx] {
        if self.required.is_empty() {
            &self.candidates
        } else {
            &self.required
        }
    }

    /// Any node that a job uses has at least so many of its tasks, since the others could not have
    /// all of them.
    pub(super) fn floor(&self) -> u32 {
        let others = (self.max_nodes - 1).saturating_mul(self.node_tasks);
        self.tasks.saturating_sub(others).max(1)
    }

    /// The nodes that a job could use if they were empty and there, in order.
    pub(super) fn reach(&self) -> Arc<[NodeIdx]> {
        let no_others = self.is_single_node() || self.max_nodes as usize <= self.required.len();
        if no_others && !self.required.is_empty() {
            Arc::from(&self.required[..])
        } else {
            Arc::clone(&self.candidates.0)
        }
    }

    /// What it takes at least on any node it uses, whatever the node is, if no core has more
    /// than `threads` hardware threads.
    pub(super) fn least(&self, threads: u32) -> Top {
        let tasks = self.floor();
        let cpus = tasks.saturating_mul(self.cpus_per_task);
        let cores = if self.one_thread {
            cpus
        } else {
            cpus.div_ceil(threads)
        };
        let mem = match self.mem {
            ShapeMem::PerNode(m) => m,
            ShapeMem::PerCpu(m) => m.saturating_mul(cpus),
            ShapeMem::None | ShapeMem::PerGpu(_) | ShapeMem::Whole => 0,
        };
        let gpus = self.gres.iter().filter(|g| g.is_gpu);
        Top {
            cores: cores.max(1),
            mem,
            devices: gpus
                .map(|g| per_node(g.count, g.per, tasks))
                .max()
                .unwrap_or(0),
            whole: self.exclusive,
            next: Time::FAR,
        }
    }

    /// True if a node set for this shape always has exactly one node.
    pub(super) fn is_single_node(&self) -> bool {
        self.max_nodes == 1 || (self.min_nodes <= 1 && self.tasks == 1 && self.required.len() <= 1)
    }

    /// True if any place and time that suits `self` also suits `other`. Then, if `other` could
    /// not start in this pass, neither can `self`. Errs on the side of false.
    ///
    /// Relies on what makes a node a candidate of a one-node shape: empty, it has room for the
    /// whole job.
    pub(super) fn at_least_as_hard_as(&self, other: &Self) -> bool {
        self.is_single_node()
            && other.is_single_node()
            && other.blocked.is_none()
            && other.required.is_empty()
            && self.stay.limit >= other.stay.limit
            && self.holder == other.holder
            // One that lends finds room beside guests where others do not.
            && (other.lends || !self.lends)
            && (self.exclusive || !other.exclusive && self.needs_all_that(other))
            && self.candidates == other.candidates
    }

    /// True if room for `self` is room for `other` on every candidate of both. An exclusive job
    /// needs an empty node, where that is certain, so this is about jobs that share.
    fn needs_all_that(&self, other: &Self) -> bool {
        let cpus = |s: &Self| u64::from(s.tasks) * u64::from(s.cpus_per_task);
        self.one_thread == other.one_thread
            && self.mem_most == other.mem_most
            && cpus(self) >= cpus(other)
            && match (self.mem, other.mem) {
                (_, ShapeMem::None) | (ShapeMem::Whole, _) => true,
                (ShapeMem::PerNode(a), ShapeMem::PerNode(b))
                | (ShapeMem::PerCpu(a), ShapeMem::PerCpu(b)) => a >= b,
                _ => false,
            }
            && other.gres.iter().all(|o| {
                self.gres.iter().any(|s| {
                    s.kind == o.kind
                        && s.per == o.per
                        && (o.per != Per::Task || self.tasks >= other.tasks)
                        && s.count >= o.count
                        && (o.model.is_none() || s.model == o.model)
                })
            })
    }
}
