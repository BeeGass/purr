//! From a request to a shape: what it comes to in a partition, whether it could ever run
//! there, and the numbers under which passes know the shapes.

use std::collections::HashMap;
use std::sync::Arc;

use super::node::{self, Node};
use super::shape::{Candidates, Example, Shape, ShapeGres, ShapeMem};
use super::{INSTANT, Impossible, SHORTEST, Scheduler};
use crate::acct::Overrides;
use crate::ids::{GresIdx, NodeIdx, PartIdx};
use crate::job::Reason;
use crate::reserve::Stay;
use crate::spec::{MemReq, Per, Resources};
use crate::time::{Span, Time};

/// Whoever asked for more does not start in a reservation that is over sooner than this, unless
/// all of it is no longer.
const LEAST: Span = Span::from_mins(1);

/// How many different requests are remembered before starting over.
const TEMPLATES_KEPT: usize = 4096;

/// How many shapes there are at least before those are forgotten that no waiting job has. Few in
/// tests, for that to happen.
pub(super) const SHAPES_KEPT: usize = if cfg!(test) { 8 } else { 4096 };

/// What a request comes to in a partition, whatever its time limit.
#[derive(Clone, Debug)]
pub(super) struct Template {
    part: PartIdx,
    one_client: bool,
    /// The shape without a limit, its `blocked` saying only what is wrong at any limit, or
    /// why the request can never run there.
    shape: Result<Shape, Impossible>,
    /// The longest limit the partition allows.
    max_time: Span,
    /// Whether the request asks for more nodes than it allows, and for fewer.
    outside: (bool, bool),
    /// Nodes that would do if they were empty.
    example: Vec<NodeIdx>,
}

impl Template {
    /// The shape with a time limit, under the partition limits that `over` does not set aside.
    fn limited(&self, limit: Span, grace: Span, over: Overrides) -> Result<Shape, Impossible> {
        let mut shape = self.shape.clone()?;
        if shape.blocked.is_none() {
            let (more, fewer) = self.outside;
            shape.blocked = if limit > self.max_time && !over.time {
                Some(Reason::PartitionTimeLimit)
            } else {
                let outside = more && !over.max_nodes || fewer && !over.min_nodes;
                outside.then_some(Reason::PartitionNodeLimit)
            };
        }
        // A job without any duration would not keep others away from what it uses, and one
        // may run past its limit by the grace time before it is ended.
        let limit = limit.max(INSTANT);
        shape.stay.limit = limit + grace;
        shape.stay.least = limit.min(LEAST) + grace;
        shape.stay.short = LEAST + grace;
        shape.stay.floor = limit.min(SHORTEST) + grace;
        Ok(shape)
    }
}

impl Scheduler {
    /// The shape of a request in a partition, or why it can never run there.
    pub(super) fn shape(
        &self,
        part: PartIdx,
        res: &Resources,
        limit: Span,
        one_client: bool,
        gres: &dyn Fn(&str) -> Option<GresIdx>,
        node_name: &dyn Fn(&str) -> Option<NodeIdx>,
    ) -> Result<Shape, Impossible> {
        let over = Overrides::default();
        self.shape_as(part, res, limit, one_client, over, gres, node_name)
    }

    /// [`Self::shape`] for a job whose QOS sets partition limits aside.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn shape_as(
        &self,
        part: PartIdx,
        res: &Resources,
        limit: Span,
        one_client: bool,
        over: Overrides,
        gres: &dyn Fn(&str) -> Option<GresIdx>,
        node_name: &dyn Fn(&str) -> Option<NodeIdx>,
    ) -> Result<Shape, Impossible> {
        match self.known(part, res, one_client) {
            Some(t) => t.limited(limit, self.grace, over),
            None => self
                .template(part, res, one_client, gres, node_name)
                .limited(limit, self.grace, over),
        }
    }

    fn known(&self, part: PartIdx, res: &Resources, one_client: bool) -> Option<&Template> {
        let all = self.templates.get(res)?;
        all.iter()
            .find(|t| t.part == part && t.one_client == one_client)
    }

    /// Remembers what a request comes to, for the next job that asks the same.
    pub(super) fn learn(
        &mut self,
        part: PartIdx,
        res: &Resources,
        one_client: bool,
        gres: &dyn Fn(&str) -> Option<GresIdx>,
        node_name: &dyn Fn(&str) -> Option<NodeIdx>,
    ) {
        if self.known(part, res, one_client).is_some() {
            return;
        }
        let mut new = self.template(part, res, one_client, gres, node_name);
        if let Ok(shape) = &mut new.shape {
            let list = &mut shape.candidates.0;
            match self.lists.get(&**list) {
                Some(shared) => *list = Arc::clone(shared),
                None => {
                    self.lists.insert(Arc::clone(list));
                }
            }
            if !shape.is_single_node() {
                shape.example = Example(Some(self.examples.len() as u32));
                self.examples.push(std::mem::take(&mut new.example));
            }
        }
        if self.templates.len() >= TEMPLATES_KEPT {
            self.templates.clear();
        }
        self.templates.entry(res.clone()).or_default().push(new);
    }

    fn template(
        &self,
        part: PartIdx,
        res: &Resources,
        one_client: bool,
        gres: &dyn Fn(&str) -> Option<GresIdx>,
        node_name: &dyn Fn(&str) -> Option<NodeIdx>,
    ) -> Template {
        let refused = |why| Template {
            part,
            one_client,
            shape: Err(why),
            max_time: Span::UNLIMITED,
            outside: (false, false),
            example: Vec::new(),
        };
        let found = self.work_out(part, res, one_client, gres, node_name);
        found.unwrap_or_else(refused)
    }

    fn work_out(
        &self,
        part: PartIdx,
        res: &Resources,
        one_client: bool,
        gres: &dyn Fn(&str) -> Option<GresIdx>,
        node_name: &dyn Fn(&str) -> Option<NodeIdx>,
    ) -> Result<Template, Impossible> {
        let Some(p) = self.parts.get(part.idx()).and_then(Option::as_ref) else {
            return Err(Impossible::Nodes("the partition no longer exists".into()));
        };
        let names = |list: &[String]| -> Result<Vec<NodeIdx>, Impossible> {
            let mut out = Vec::with_capacity(list.len());
            for name in list {
                out.push(node_name(name).ok_or_else(|| Impossible::NodeName(name.clone()))?);
            }
            out.sort_unstable();
            out.dedup();
            Ok(out)
        };
        let required = names(&res.nodelist)?;
        let excluded = names(&res.exclude)?;
        if let Some(i) = required.iter().find(|i| !p.nodes.contains(i)) {
            let name = res
                .nodelist
                .iter()
                .find(|n| node_name(n) == Some(*i))
                .cloned();
            return Err(Impossible::NodeName(name.unwrap_or_default()));
        }

        let mut min_nodes = res.min_nodes.max(1).max(required.len() as u32);
        let per_node = res.ntasks_per_node.unwrap_or(u32::MAX).max(1);
        let tasks = match (res.ntasks, res.ntasks_per_node) {
            (Some(n), _) => n.max(1),
            (None, Some(per)) => per.max(1).saturating_mul(min_nodes),
            (None, None) => min_nodes,
        };
        if tasks < min_nodes && one_client {
            // srun -N4 -n2 runs on two nodes.
            min_nodes = tasks.max(required.len() as u32);
        }
        let tasks = tasks.max(min_nodes);
        let max_nodes = res.max_nodes.unwrap_or(u32::MAX).max(min_nodes).min(tasks);

        let mut mem = match res.mem.or(p.cfg.def_mem) {
            _ if !self.select_memory => ShapeMem::None,
            None | Some(MemReq::WholeNode) => ShapeMem::Whole,
            Some(MemReq::PerNode(m)) => ShapeMem::PerNode(mb(m)),
            Some(MemReq::PerCpu(m)) => ShapeMem::PerCpu(mb(m)),
            Some(MemReq::PerGpu(m)) => ShapeMem::PerGpu(mb(m)),
        };

        let mut cpus_per_task = res.cpus_per_task.unwrap_or(1).max(1);
        let mut mem_most = u32::MAX;
        match p.cfg.max_mem {
            // More CPUs make up for more memory than one may have.
            Some(MemReq::PerCpu(most)) => {
                let most = mb(most).max(1);
                if let ShapeMem::PerCpu(m) = &mut mem
                    && *m > most
                {
                    let task = m.saturating_mul(cpus_per_task);
                    cpus_per_task = task.div_ceil(most);
                    *m = task.div_ceil(cpus_per_task);
                } else if let ShapeMem::PerNode(m) = mem {
                    let here = tasks.div_ceil(min_nodes).min(per_node);
                    cpus_per_task = cpus_per_task.max(m.div_ceil(most).div_ceil(here));
                }
            }
            Some(MemReq::PerNode(most)) => mem_most = mb(most),
            _ => {}
        }

        let gres = self.shape_gres(res, min_nodes, max_nodes, gres)?;
        let blocked = if !p.starts {
            Some(p.down_reason)
        } else if matches!(mem, ShapeMem::PerNode(m) if m > mem_most) {
            Some(Reason::MaxMemPerLimit)
        } else {
            None
        };
        let outside = (
            p.cfg.max_nodes.is_some_and(|m| min_nodes > m),
            max_nodes < p.cfg.min_nodes,
        );

        let mut shape = Shape {
            part,
            candidates: Candidates(Arc::from([])),
            example: Example::default(),
            required,
            min_nodes,
            max_nodes: max_nodes.min(p.cfg.max_nodes.unwrap_or(u32::MAX).max(min_nodes)),
            tasks,
            node_tasks: per_node,
            cpus_per_task,
            one_thread: res.one_thread_per_core,
            mem,
            // A limit that may be raised is no reason to refuse a job for ever.
            mem_most: if blocked == Some(Reason::MaxMemPerLimit) {
                u32::MAX
            } else {
                mem_most
            },
            gres,
            exclusive: res.exclusive || p.cfg.exclusive,
            lends: p.cfg.sharing.lends(res),
            holder: None,
            stay: Stay::default(),
            blocked,
        };
        if let Some(name) = &res.reservation {
            let Some(position) = self.holders.iter().position(|h| h.name == *name) else {
                return Err(Impossible::Reservation(name.clone()));
            };
            shape.holder = Some(position as u16);
            shape.stay.within = Some(self.holders[position].period);
        }
        let suits = |n: &Node| {
            let constraint = res.constraint.as_ref();
            let kept = |h| n.kept.iter().any(|k| k.0 == h);
            constraint.is_none_or(|c| c.matches(&n.features)) && shape.holder.is_none_or(kept)
        };
        if let Some(constraint) = res
            .constraint
            .as_ref()
            .filter(|_| !self.nodes.iter().any(suits))
        {
            let why = format!("no node in the cluster has \"{constraint}\"");
            return Err(Impossible::Feature(why));
        }
        let wanted =
            |i: &NodeIdx| excluded.binary_search(i).is_err() && suits(&self.nodes[i.idx()]);
        let in_principle: Vec<NodeIdx> = p.nodes.iter().copied().filter(wanted).collect();
        shape.candidates = Candidates(
            in_principle
                .iter()
                .copied()
                .filter(|i| self.nodes[i.idx()].could_hold(&shape))
                .collect(),
        );
        let (example, most) = self.check_possible(&shape, &in_principle)?;
        // No node ever has more, whatever is allowed.
        shape.node_tasks = shape.node_tasks.min(most);
        Ok(Template {
            part,
            one_client,
            shape: Ok(shape),
            max_time: p.cfg.max_time,
            outside,
            example,
        })
    }

    fn shape_gres(
        &self,
        res: &Resources,
        min_nodes: u32,
        max_nodes: u32,
        gres: &dyn Fn(&str) -> Option<GresIdx>,
    ) -> Result<Vec<ShapeGres>, Impossible> {
        let mut out: Vec<ShapeGres> = Vec::new();
        for g in res.gres.iter().filter(|g| g.count > 0) {
            let kind = gres(&g.kind).ok_or_else(|| {
                Impossible::Gres(format!("no node in the cluster has \"{}\"", g.kind))
            })?;
            let (count, per) = match g.per {
                Per::Job if max_nodes > 1 => {
                    if min_nodes != max_nodes || g.count % min_nodes != 0 {
                        return Err(Impossible::Gres(format!(
                            "a job-wide count of \"{}\" needs a fixed node count that divides it; \
                             use a count per node",
                            g.kind
                        )));
                    }
                    (g.count / min_nodes, Per::Node)
                }
                Per::Job => (g.count, Per::Node),
                per => (g.count, per),
            };
            let same = |o: &ShapeGres| {
                o.kind == kind && (o.model.is_none() || g.model.is_none() || o.model == g.model)
            };
            // A whole device and a share of one could turn out to be the same device.
            let shared = |o: &ShapeGres| self.nodes.iter().any(|n| n.is_shared_as(kind, o.kind));
            if out.iter().any(|o| same(o) || shared(o)) {
                return Err(Impossible::Gres(format!(
                    "\"{}\" is requested in two ways that could overlap",
                    g.kind
                )));
            }
            out.push(ShapeGres {
                kind,
                model: g.model.clone(),
                count,
                per,
                is_gpu: g.kind == "gpu",
            });
        }
        out.sort_by(|a, b| (a.kind, &a.model).cmp(&(b.kind, &b.model)));
        Ok(out)
    }

    /// Checks a shape against empty nodes, whatever state they are in. Returns some that would
    /// do, and how many tasks any of them has room for at most.
    fn check_possible(
        &self,
        shape: &Shape,
        in_principle: &[NodeIdx],
    ) -> Result<(Vec<NodeIdx>, u32), Impossible> {
        let whole: Vec<(NodeIdx, u32)> = shape
            .candidates
            .iter()
            .map(|i| {
                let n = &self.nodes[i.idx()];
                let limit = shape.node_tasks.min(shape.tasks);
                (*i, n.max_tasks(shape, limit, &n.capacity))
            })
            .collect();
        if let Some(chosen) = self.choose(shape, &whole) {
            let most = whole.iter().map(|w| w.1).max().unwrap_or(1);
            return Ok((chosen.into_iter().map(|c| c.0).collect(), most));
        }
        // Name the resource without which there would be a candidate, if there is one.
        let nodes = || in_principle.iter().map(|i| &self.nodes[i.idx()]);
        let without = |change: fn(&mut Shape)| {
            let mut less = shape.clone();
            change(&mut less);
            nodes().any(|n| n.could_hold(&less))
        };
        if shape.candidates.is_empty() {
            let cpus = nodes().map(|n| n.capacity[node::CORES] * n.threads).max();
            let cpus = cpus.unwrap_or(0);
            if shape.cpus_per_task > cpus {
                return Err(Impossible::Nodes(format!(
                    "{} CPUs per task requested, the largest node has {cpus}",
                    shape.cpus_per_task
                )));
            }
            if without(|s| s.mem = ShapeMem::None) {
                let most = nodes().map(|n| n.capacity[node::MEM]).max().unwrap_or(0);
                let want = match shape.mem {
                    ShapeMem::PerCpu(m) => format!("{m} MB per CPU"),
                    ShapeMem::PerGpu(m) => format!("{m} MB per GPU"),
                    ShapeMem::PerNode(m) => format!("{m} MB per node"),
                    ShapeMem::None | ShapeMem::Whole => "too much memory".into(),
                };
                return Err(Impossible::Memory(format!(
                    "{want} requested, the largest node has {most} MB"
                )));
            }
            if without(|s| s.gres.clear()) {
                return Err(Impossible::Gres(
                    "no single node has the requested generic resources".into(),
                ));
            }
        }
        if !shape.required.iter().all(|i| in_principle.contains(i)) {
            let why = "a node of --nodelist is excluded or does not meet the --constraint";
            return Err(Impossible::Nodes(why.into()));
        }
        Err(Impossible::Nodes(format!(
            "{} task(s) on {} node(s) do not fit into this partition even when it is empty",
            shape.tasks, shape.min_nodes
        )))
    }

    pub(super) fn intern(&mut self, shape: Shape) -> u32 {
        if let Some(id) = self.shape_ids.get(&shape) {
            return *id;
        }
        let id = self.shapes.len() as u32;
        self.shapes.push(shape.clone());
        self.failed_in.push(0);
        self.timeless_in.push(0);
        self.absent_in.push((0, Time(0), None));
        self.shape_ids.insert(shape, id);
        id
    }

    /// Forgets the shapes that no waiting job has any more once they are most of them. A site
    /// where every job has a time limit of its own would collect them for ever. Only between
    /// two passes.
    pub(super) fn forget_shapes(&mut self) {
        let waiting = self.queue.len() + self.guests.queue().len();
        if self.shapes.len() + self.examples.len() < SHAPES_KEPT.max(8 * waiting) {
            return;
        }
        let shapes = std::mem::take(&mut self.shapes);
        let mut examples = std::mem::take(&mut self.examples);
        self.shape_ids.clear();
        self.failed_in.clear();
        self.timeless_in.clear();
        self.absent_in.clear();
        // Requests are worked out again when somebody makes them.
        self.templates.clear();
        self.lists.clear();
        self.ledger.forget_shapes();
        let mut queue = std::mem::take(&mut self.queue);
        let mut guests = std::mem::take(self.guests.queue_mut());
        let mut numbers: HashMap<u32, u32> = HashMap::new();
        let mut moved: HashMap<u32, u32> = HashMap::new();
        let mut new = |old: u32| {
            *numbers.entry(old).or_insert_with(|| {
                let mut shape = shapes[old as usize].clone();
                self.lists.insert(Arc::clone(&shape.candidates.0));
                if let Some(at) = &mut shape.example.0 {
                    let nodes = &mut examples[*at as usize];
                    *at = *moved.entry(*at).or_insert_with(|| {
                        self.examples.push(std::mem::take(nodes));
                        self.examples.len() as u32 - 1
                    });
                }
                self.intern(shape)
            })
        };
        queue.renumber(&mut new);
        guests.renumber(&mut new);
        self.queue = queue;
        *self.guests.queue_mut() = guests;
    }

    /// Checks whether a request could ever run in a partition.
    ///
    /// # Errors
    /// Says what rules it out.
    pub fn check(
        &self,
        part: PartIdx,
        res: &Resources,
        limit: Span,
        one_client: bool,
        gres: &dyn Fn(&str) -> Option<GresIdx>,
        node_name: &dyn Fn(&str) -> Option<NodeIdx>,
    ) -> Result<Option<Reason>, Impossible> {
        self.shape(part, res, limit, one_client, gres, node_name)
            .map(|s| s.blocked)
    }

    /// [`Self::check`] for a job of a profile, whose QOS may set partition limits aside.
    ///
    /// # Errors
    /// Says what rules it out.
    #[allow(clippy::too_many_arguments)]
    pub fn check_as(
        &self,
        (part, profile): (PartIdx, u32),
        res: &Resources,
        limit: Span,
        one_client: bool,
        gres: &dyn Fn(&str) -> Option<GresIdx>,
        node_name: &dyn Fn(&str) -> Option<NodeIdx>,
    ) -> Result<Option<Reason>, Impossible> {
        let over = self.ledger.over(profile);
        self.shape_as(part, res, limit, one_client, over, gres, node_name)
            .map(|s| s.blocked)
    }
}

const fn mb(m: u64) -> u32 {
    if m > u32::MAX as u64 {
        u32::MAX
    } else {
        m as u32
    }
}
