//! Job shapes: everything about a job that decides where and when it can run.
//!
//! Jobs with equal shapes are interchangeable to the scheduler. Shapes are interned, so
//! a decision about one job of a shape is remembered for all of them.

use std::borrow::Cow;
use std::hash::{Hash, Hasher};
use std::ops::Deref;
use std::sync::Arc;

use crate::ids::{GresIdx, NodeIdx, PartIdx};
use crate::job::Reason;
use crate::reserve::Stay;
use crate::sched::license::Needs;
use crate::sched::node::{gpus_on_node, per_node};
use crate::sched::together::Together;
use crate::sched::tops::Top;
use crate::spec::Per;
use crate::time::{Span, Time};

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
    /// Keep one logical GPU for task shape and accounting while charging
    /// this many of the physical card's 100 managed MPS units.
    pub(super) mps: Option<(GresIdx, u32, u64, u8)>,
}

/// How the nodes and cores of a job are chosen, beyond what each node has to offer.
// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal flags (contiguous, spread, lln, pack, core_per_task)
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(super) struct Layout {
    /// `--contiguous`: nodes next to each other in the configuration.
    pub(super) contiguous: bool,
    /// `--spread-job`: as many nodes as it may have.
    pub(super) spread: bool,
    /// The least loaded nodes first (`LLN`, `CR_LLN`).
    pub(super) lln: bool,
    /// Tasks fill one node before the next (`CR_Pack_Nodes`).
    pub(super) pack: bool,
    /// A task has whole cores to itself (`CR_ONE_TASK_PER_CORE`).
    pub(super) core_per_task: bool,
    /// `--segment`: so many nodes together in one block; 0 for all of them.
    pub(super) segment: u32,
    /// `--switches`.
    pub(super) switches: Option<SwitchLimit>,
}

/// As a count of switches: any number of them.
pub(super) const ANY_SWITCHES: u32 = u32::MAX;

/// At most so many leaf switches, until the job has waited long enough for that.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct SwitchLimit {
    /// [`ANY_SWITCHES`] once the wait is over: it still asks to be placed by the network.
    pub(super) most: u32,
    pub(super) wait: Span,
    pub(super) until: Time,
}

/// See the module documentation.
// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal flags (socket_plan, one_thread, exclusive, lends)
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct Shape {
    pub(super) part: PartIdx,
    /// Nodes that could serve the shape if they were empty, in increasing order: with all of its
    /// tasks if it needs one node, otherwise with at least one task.
    pub(super) candidates: Candidates,
    pub(super) example: Example,
    /// Populated on a temporary copy only while breaking ties among
    /// feasible GPU offers in a particular scheduling window.
    pub(super) device_ranks: Option<Arc<std::collections::BTreeMap<NodeIdx, u32>>>,
    /// Nodes that must be part of the allocation.
    pub(super) required: Vec<NodeIdx>,
    pub(super) min_nodes: u32,
    pub(super) max_nodes: u32,
    /// Total tasks; at least `min_nodes`.
    pub(super) tasks: u32,
    /// Most tasks on any one node.
    pub(super) node_tasks: u32,
    pub(super) cpus_per_task: u32,
    pub(super) cpus_per_gpu: u32,
    pub(super) min_cpus: u32,
    pub(super) socket: Option<crate::spec::SocketPlacement>,
    pub(super) specialization: Option<crate::specialization::Request>,
    /// A future reservation must remain feasible with arbitrary core fragmentation.
    pub(super) socket_plan: bool,
    pub(super) one_thread: bool,
    pub(super) mem: ShapeMem,
    pub(super) memory: Option<super::memory::Charge>,
    /// Most memory on any one node, in MB.
    pub(super) mem_most: u32,
    pub(super) gres: Vec<ShapeGres>,
    pub(super) exclusive: bool,
    /// Guests may use what a job of this shape holds but does not use.
    pub(super) lends: bool,
    /// The reservation it uses, by position.
    pub(super) holder: Option<u16>,
    pub(super) stay: Stay,
    /// If set, the shortest wall time a backfill grant may have.
    pub(super) minimum: Option<Span>,
    /// Set if partition policy keeps jobs of this shape from starting at all.
    pub(super) blocked: Option<Reason>,
    /// The licences it needs.
    pub(super) licenses: Needs,
    /// What its nodes have to be together.
    pub(super) together: Option<Box<Together>>,
    /// How they are chosen.
    pub(super) layout: Layout,
    /// The same request with what it prefers in place of its constraint.
    pub(super) preferred: Option<Arc<Shape>>,
    /// Learned demand, for ranking otherwise feasible GPU shares.
    pub(super) pairing: Option<crate::pairing::Load>,
    pub(super) dataset: Option<Arc<str>>,
}

/// Smallest whole-core allocation satisfying three independent logical
/// processor bounds. One-thread layouts pass one usable thread per core.
#[must_use]
pub fn processor_cores(tasks: u32, devices: u32, minimum: u32, threads: u32) -> Option<u32> {
    (threads != 0).then(|| tasks.max(devices).max(minimum).div_ceil(threads))
}

impl Shape {
    pub(super) fn device_rank(&self, node: NodeIdx) -> u32 {
        self.device_ranks
            .as_ref()
            .and_then(|r| r.get(&node))
            .copied()
            .unwrap_or(0)
    }

    /// A placeholder that matches nothing.
    pub(super) fn vacant() -> Self {
        Self {
            part: PartIdx(0),
            candidates: Candidates(Arc::from([])),
            example: Example::default(),
            device_ranks: None,
            required: Vec::new(),
            min_nodes: 1,
            max_nodes: 1,
            tasks: 1,
            node_tasks: 1,
            cpus_per_task: 1,
            cpus_per_gpu: 0,
            min_cpus: 0,
            socket: None,
            specialization: None,
            socket_plan: false,
            one_thread: false,
            mem: ShapeMem::None,
            memory: None,
            mem_most: u32::MAX,
            gres: Vec::new(),
            exclusive: false,
            lends: false,
            holder: None,
            stay: Stay::default(),
            minimum: None,
            blocked: None,
            licenses: Vec::new(),
            together: None,
            layout: Layout::default(),
            preferred: None,
            pairing: None,
            dataset: None,
        }
    }

    /// The shape as it is at a time: a job that has waited long enough for few switches takes
    /// any.
    pub(super) fn at(&self, now: Time) -> Cow<'_, Self> {
        if self.layout.switches.is_none_or(|s| s.until > now) {
            return Cow::Borrowed(self);
        }
        self.relaxed()
    }

    /// The same with any number of switches, which says whether it could ever run.
    pub(super) fn relaxed(&self) -> Cow<'_, Self> {
        let Some(limit) = self.layout.switches.filter(|s| s.most != ANY_SWITCHES) else {
            return Cow::Borrowed(self);
        };
        let mut free = self.clone();
        free.layout.switches = Some(SwitchLimit {
            most: ANY_SWITCHES,
            ..limit
        });
        Cow::Owned(free)
    }

    /// Counts the wait for few switches from when the job could first have started.
    pub(super) fn waiting_since(&mut self, since: Time) {
        if let Some(limit) = &mut self.layout.switches {
            limit.until = since + limit.wait;
        }
        if let Some(preferred) = &mut self.preferred {
            Arc::make_mut(preferred).waiting_since(since);
        }
    }

    /// What an alternative of its licences is made of; nothing if it needs none.
    pub(super) fn license_list(&self, alternative: usize) -> &[(u16, u32)] {
        self.licenses.get(alternative).map_or(&[], Vec::as_slice)
    }

    /// The lists of `[a|b]`, if it has a matching OR.
    pub(super) fn alternatives(&self) -> Option<&[Candidates]> {
        let all = self.together.as_ref()?.alternatives.as_ref();
        (!all.is_empty()).then_some(all)
    }

    /// The counts of its constraint, if it has any.
    pub(super) fn counted(&self) -> Option<&[(u32, Candidates)]> {
        let all = self.together.as_ref()?.counts.as_slice();
        (!all.is_empty()).then_some(all)
    }

    /// The same for one of the alternatives of its matching OR.
    pub(super) fn only(&self, list: &Candidates) -> Self {
        let mut one = self.clone();
        one.candidates = list.clone();
        if let Some(together) = &mut one.together {
            together.alternatives = Arc::from([]);
        }
        one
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
        // A permitted override can reclaim CPUs outside the normal pool.
        // Only an empty node is necessary in the aggregate index.
        if self.specialization.is_some() {
            return Top {
                cores: 1,
                whole: true,
                ..Top::default()
            };
        }
        let tasks = self.floor();
        let mut cpus = tasks.saturating_mul(self.cpus_per_task).max(self.min_cpus);
        if self.cpus_per_gpu > 0 {
            cpus = cpus.max(self.cpus_per_gpu.saturating_mul(gpus_on_node(self, tasks)));
        }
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
        // A partial MPS placement need not have an untouched card.
        let gpus = self.gres.iter().filter(|g| g.is_gpu && g.mps.is_none());
        Top {
            cores: cores.max(1),
            mem: mem.saturating_sub(self.attached()),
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
            && self.memory == other.memory
            && self.specialization.is_none() && other.specialization.is_none()
            && self.socket.is_none() && other.socket.is_none()
            && other.is_single_node()
            && other.blocked.is_none()
            && other.required.is_empty()
            && self.stay.limit >= other.stay.limit
            && self.needs_licenses_of(other)
            && self.holder == other.holder
            // One that lends finds room beside guests where others do not.
            && (other.lends || !self.lends)
            && (self.exclusive || !other.exclusive && self.needs_all_that(other))
            && self.candidates == other.candidates
    }

    /// True if licences for `self` are licences for `other`.
    fn needs_licenses_of(&self, other: &Self) -> bool {
        let (mine, theirs) = (&self.licenses, &other.licenses);
        let covers = |a: &[(u16, u32)], b: &[(u16, u32)]| {
            let held = |(l, n): &(u16, u32)| a.iter().any(|(m, k)| m == l && k >= n);
            b.iter().all(held)
        };
        theirs.is_empty()
            || mine == theirs
            || matches!((mine.as_slice(), theirs.as_slice()), ([a], [b]) if covers(a, b))
    }

    /// True if room for `self` is room for `other` on every candidate of both. An exclusive job
    /// needs an empty node, where that is certain, so this is about jobs that share.
    fn needs_all_that(&self, other: &Self) -> bool {
        let cpus = |s: &Self| u64::from(s.tasks) * u64::from(s.cpus_per_task);
        self.one_thread == other.one_thread
            && self.cpus_per_gpu >= other.cpus_per_gpu
            && self.min_cpus >= other.min_cpus
            && self.layout.core_per_task == other.layout.core_per_task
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
                        && s.mps == o.mps
                        && s.per == o.per
                        && (o.per != Per::Task || self.tasks >= other.tasks)
                        && s.count >= o.count
                        && (o.model.is_none() || s.model == o.model)
                })
            })
    }
}
