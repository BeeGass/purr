//! Finding room for a shape: on which nodes, and how many tasks on each.

use std::borrow::Cow;

use super::locality::Quality;
use super::node::{self, Demand, View};
use super::shape::Shape;
use super::sweep::Sweep;
use super::tops::{Top, Tops};
use super::{NodeIdx, Scheduler, Time};

/// What speaks against a node for a job that needs one; the smaller the better: its weight,
/// whether it is slowed down, how much it borrows, how many others its switch or block has
/// to offer, and how many cores are free there.
type Score = (u32, bool, u32, u32, u32, u32, u32, Option<Quality>);
type Earliest = (Time, u32, u32, Option<Quality>);

#[derive(Clone, Copy)]
// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=three orthogonal per-call scheduler feature flags (fabric, routes, pairing)
struct PlaceFlags {
    fabric: bool,
    routes: bool,
    pairing: bool,
}

impl Scheduler {
    pub(crate) fn set_pressure(
        &mut self,
        node: NodeIdx,
        readings: Vec<Option<crate::pairing::Load>>,
    ) {
        if let Some(n) = self.nodes.get_mut(node.idx()) {
            let pressure = readings
                .iter()
                .any(Option::is_some)
                .then(|| readings.into_boxed_slice());
            if pressure.is_some() || n.extras.is_some() {
                n.set_extras(|e| e.pressure = pressure);
            }
        }
    }

    /// Preserve the existing fast path for CPU jobs and unknown topologies.
    fn compare_devices(&self, shape: &Shape, nodes: &[NodeIdx]) -> bool {
        shape.gres.iter().any(|g| g.is_gpu)
            && nodes.iter().any(|n| self.nodes[n.idx()].has_routes())
    }

    /// Finds nodes on which the shape fits into what is free there. Of the alternatives of a
    /// matching OR, the first that fits is taken.
    pub(super) fn place(&mut self, shape: &Shape, view: View) -> Option<Vec<(NodeIdx, Demand)>> {
        let Some(alternatives) = shape.alternatives() else {
            return self.place_among(shape, view);
        };
        let mut each = alternatives.iter();
        each.find_map(|list| self.place_among(&shape.only(list), view))
    }

    fn place_among(&mut self, shape: &Shape, view: View) -> Option<Vec<(NodeIdx, Demand)>> {
        let single = shape.is_single_node();
        let all = if single {
            shape.single_candidates()
        } else {
            &shape.candidates
        };
        let nodes = self.worth_a_look(shape, view, all);
        self.spend(nodes.len() + Tops::effort(all));
        let has_fabric = single && self.fabric.has_leaves(shape);
        let has_routes = self.routes.is_some() || shape.dataset().is_some();
        let has_pairing = shape.pairing.is_some();
        let flags = PlaceFlags {
            fabric: has_fabric,
            routes: has_routes,
            pairing: has_pairing,
        };
        let mut low = std::mem::take(&mut self.low);
        let result = if single {
            self.best_node(shape, view, &nodes, &mut low, flags)
                .map(|p| vec![p])
        } else {
            self.best_set(shape, view, &nodes, &mut low)
        };
        self.low = low;
        result
    }

    /// What an owner of this shape takes at least of any node, to compare with the table of what
    /// nodes have free, if that can be believed.
    pub(super) fn least(&self, shape: &Shape) -> Option<Top> {
        (!self.plain && self.pass.valid).then(|| shape.least(self.threads_most))
    }

    /// The nodes of a list that may have room. The others are known to have too little then.
    fn worth_a_look<'a>(
        &self,
        shape: &Shape,
        view: View,
        all: &'a [NodeIdx],
    ) -> Cow<'a, [NodeIdx]> {
        let at = match view {
            View::Owner(at, _) | View::Beside(at, _) | View::Soon(at, _) => at,
            // Guests also use what owners lend.
            View::Guest(_) => return Cow::Borrowed(all),
        };
        match self.least(shape) {
            Some(least) => Cow::Owned(self.tops.open(all, &least, at)),
            None => Cow::Borrowed(all),
        }
    }

    fn best_node(
        &self,
        shape: &Shape,
        view: View,
        nodes: &[NodeIdx],
        low: &mut Vec<u32>,
        flags: PlaceFlags,
    ) -> Option<(NodeIdx, Demand)> {
        let mut best: Option<(Score, NodeIdx)> = None;
        let compare = self.compare_devices(shape, nodes);
        let mut better = |score: Score, idx: NodeIdx| {
            if best.is_none_or(|(s, _)| score < s) {
                best = Some((score, idx));
            }
        };
        // With a network, the switch or block with the fewest nodes to offer is filled first,
        // which has to be counted before anything is compared.
        let mut offers = Vec::new();
        let mut crowd = if flags.fabric {
            vec![0_u32; self.fabric.units()]
        } else {
            Vec::new()
        };
        for idx in nodes {
            let n = &self.nodes[idx.idx()];
            let Some(own) = n.room(shape, view, low) else {
                continue;
            };
            if n.fits(shape, shape.tasks, low) {
                let hot = n.is_hot(shape, shape.tasks, low);
                let borrowed = n.borrowed(shape, shape.tasks, own);
                let quality = compare.then(|| n.device_quality(shape, shape.tasks, low, own));
                let route_cost = if flags.routes {
                    self.route_cost(shape, *idx)
                } else {
                    0
                };
                let interference = if flags.pairing {
                    n.interference(shape, low)
                } else {
                    0
                };
                let mut score = (
                    n.weight,
                    hot,
                    borrowed,
                    route_cost,
                    0,
                    interference,
                    low[node::CORES],
                    quality,
                );
                if shape.layout.lln {
                    score.6 = u32::MAX - score.6;
                }
                if matches!(view, View::Guest(_)) {
                    // Where owners go last, it is least in their way.
                    score.0 = u32::MAX - score.0;
                    score.6 = u32::MAX - score.6;
                }
                if flags.fabric
                    && let Some(leaf) = self.fabric.leaf_for(shape, *idx)
                {
                    crowd[leaf] += 1;
                    offers.push((score, *idx, leaf));
                } else {
                    better(score, *idx);
                }
            }
        }
        if flags.fabric {
            for (mut score, idx, leaf) in offers {
                score.4 = crowd[leaf];
                better(score, idx);
            }
        }
        let (_, idx) = best?;
        let n = &self.nodes[idx.idx()];
        let own = n.room(shape, view, low)?;
        Some((idx, n.demand(shape, shape.tasks, low, own)))
    }

    pub(super) fn best_set(
        &self,
        shape: &Shape,
        view: View,
        nodes: &[NodeIdx],
        low: &mut Vec<u32>,
    ) -> Option<Vec<(NodeIdx, Demand)>> {
        let limit = shape.node_tasks.min(shape.tasks);
        let floor = shape.floor();
        let mut room = Vec::new();
        let compare = self.compare_devices(shape, nodes);
        let mut qualities = Vec::new();
        for idx in nodes {
            let n = &self.nodes[idx.idx()];
            if let Some(own) = n.room(shape, view, low) {
                let tasks = n.max_tasks(shape, limit, low);
                if tasks >= floor {
                    room.push((*idx, tasks));
                    if compare {
                        qualities.push((n.device_quality(shape, tasks, low, own), *idx));
                    }
                }
            }
        }
        let chosen = if qualities.is_empty() {
            self.choose(shape, &room)?
        } else {
            // Existing switch/block requirements, node weight and capacity
            // still come first. Equal quality always keeps node-index order.
            qualities.sort_unstable();
            let mut offer = shape.clone();
            let order = qualities
                .into_iter()
                .enumerate()
                .map(|(rank, (_, node))| (node, rank as u32));
            offer.set_extras(|e| e.device_ranks = Some(std::sync::Arc::new(order.collect())));
            self.choose(&offer, &room)?
        };
        // GUARDRAIL-ALLOW(DA-RS-UNTRUSTED-PREALLOC): owner=ALLOC-AUDIT reason=bounded by chosen.len()
        let mut out = Vec::with_capacity(chosen.len());
        for (idx, tasks) in chosen {
            let n = &self.nodes[idx.idx()];
            let own = n.room(shape, view, low)?;
            out.push((idx, n.demand(shape, tasks, low, own)));
        }
        Some(out)
    }

    /// Chooses as [`Self::choose`] does, from the first alternative of a matching OR that
    /// will do.
    pub(super) fn choose_any(
        &self,
        shape: &Shape,
        room: &[(NodeIdx, u32)],
    ) -> Option<Vec<(NodeIdx, u32)>> {
        let Some(alternatives) = shape.alternatives() else {
            return self.choose(shape, room);
        };
        let mut each = alternatives.iter();
        each.find_map(|list| {
            let listed = |(i, _): &&(NodeIdx, u32)| list.binary_search(i).is_ok();
            let room: Vec<_> = room.iter().filter(listed).copied().collect();
            self.choose(&shape.only(list), &room)
        })
    }

    /// Chooses nodes and spreads the tasks over them, given how many fit on each.
    ///
    /// Required nodes come first, then lighter nodes, then those of lower rank, then nodes
    /// with more room, then lower indices; with `LLN` those with more idle cores come before
    /// the rank. As few nodes as possible are used beyond the minimum.
    pub(super) fn choose_flat(
        &self,
        shape: &Shape,
        room: &[(NodeIdx, u32)],
        rank: &dyn Fn(NodeIdx) -> u32,
    ) -> Option<Vec<(NodeIdx, u32)>> {
        if let Some(counts) = shape.counted() {
            return self.choose_counted(shape, counts, room, rank);
        }
        let is_required = |i: &NodeIdx| shape.required.binary_search(i).is_ok();
        if room.iter().filter(|(i, _)| is_required(i)).count() < shape.required.len() {
            return None;
        }
        let has_routes = self.routes.is_some() || shape.dataset().is_some();
        let pick = |by_room: bool| -> Option<Vec<(NodeIdx, u32)>> {
            let mut order = room.to_vec();
            // If the preferences cannot make it, nodes are taken by their room alone.
            order.sort_by_key(|(i, tasks)| {
                let preference = if by_room {
                    (0, 0, 0, 0)
                } else {
                    (
                        self.nodes[i.idx()].weight,
                        if has_routes {
                            self.route_cost(shape, *i)
                        } else {
                            0
                        },
                        self.busy(shape, *i),
                        rank(*i),
                    )
                };
                (
                    !is_required(i),
                    preference,
                    u32::MAX - tasks,
                    shape.device_rank(*i),
                    *i,
                )
            });
            let mut taken = 0;
            let mut total = 0_u32;
            for (_, tasks) in &order {
                if taken >= shape.min_nodes && total >= shape.tasks {
                    break;
                }
                if taken == shape.max_nodes {
                    return None;
                }
                taken += 1;
                total = total.saturating_add(*tasks);
            }
            if taken < shape.min_nodes || total < shape.tasks {
                return None;
            }
            order.truncate(taken as usize);
            Some(order)
        };
        let chosen = pick(false).or_else(|| pick(true))?;
        Self::deal(shape, chosen)
    }

    /// How busy a node is, for jobs that go to the least loaded nodes first; 0 for others.
    pub(super) fn busy(&self, shape: &Shape, node: NodeIdx) -> u32 {
        if shape.layout.lln {
            u32::MAX - self.nodes[node.idx()].base.current()[node::CORES]
        } else {
            0
        }
    }

    /// Spreads the tasks of a shape over the nodes chosen, given how many fit on each.
    pub(super) fn deal(
        shape: &Shape,
        mut chosen: Vec<(NodeIdx, u32)>,
    ) -> Option<Vec<(NodeIdx, u32)>> {
        chosen.sort_unstable_by_key(|(i, _)| *i);
        // Deal the tasks out one at a time, so that nodes get equal shares where they can. With
        // `CR_Pack_Nodes` each node is filled before the next, which leaves one task for each.
        let mut given = vec![0_u32; chosen.len()];
        let mut left = shape.tasks;
        if shape.layout.pack {
            let mut after = u32::try_from(chosen.len()).unwrap_or(u32::MAX);
            for (g, (_, room)) in given.iter_mut().zip(&chosen) {
                after -= 1;
                *g = left.saturating_sub(after).min(*room);
                left -= *g;
            }
        }
        while left > 0 {
            let before = left;
            for (g, (_, room)) in given.iter_mut().zip(&chosen) {
                if left > 0 && *g < *room {
                    *g += 1;
                    left -= 1;
                }
            }
            if left == before {
                return None;
            }
        }
        Some(
            chosen
                .into_iter()
                .zip(given)
                .map(|((i, _), g)| (i, g))
                .collect(),
        )
    }

    /// The earliest start after `now`, and where. With a matching OR, that of the alternative
    /// that allows it first.
    pub(super) fn earliest(
        &mut self,
        shape: &Shape,
        now: Time,
    ) -> Option<(Time, Vec<(NodeIdx, Demand)>)> {
        // Projected aggregate counts alone cannot identify future free
        // cores on each package. Only reserve a proven empty CPU interval.
        let mut planned;
        let shape = if shape.socket.is_some() {
            planned = shape.clone();
            planned.set_extras(|e| e.socket_plan = true);
            &planned
        } else {
            shape
        };
        let Some(alternatives) = shape.alternatives() else {
            return self.earliest_among(shape, now);
        };
        let each = alternatives.iter();
        let found = each.filter_map(|list| self.earliest_among(&shape.only(list), now));
        found.min_by_key(|(at, _)| *at)
    }

    fn earliest_among(
        &mut self,
        shape: &Shape,
        now: Time,
    ) -> Option<(Time, Vec<(NodeIdx, Demand)>)> {
        let mut low = std::mem::take(&mut self.low);
        let mut looked = 0;
        let result = if shape.is_single_node() {
            self.earliest_node(shape, now, &mut low, &mut looked)
        } else {
            self.earliest_set(shape, now, &mut low, &mut looked)
        };
        self.low = low;
        self.spend(looked);
        result
    }

    fn earliest_node(
        &self,
        shape: &Shape,
        now: Time,
        low: &mut Vec<u32>,
        looked: &mut usize,
    ) -> Option<(Time, Vec<(NodeIdx, Demand)>)> {
        let least = self.least(shape);
        let mut best: Option<(Earliest, NodeIdx)> = None;
        let compare = self.compare_devices(shape, shape.single_candidates());
        *looked += Tops::effort(shape.single_candidates());
        for idx in shape.single_candidates() {
            // One that has too little until then cannot be better.
            let soonest = best.map_or(Time::FAR, |((at, ..), _)| at);
            if least.is_some_and(|l| !self.tops.may_do(*idx, &l, soonest)) {
                continue;
            }
            let n = &self.nodes[idx.idx()];
            if !n.usable {
                continue;
            }
            *looked += 1;
            if let Some(at) = n.earliest(shape, shape.tasks, now, low) {
                let quality =
                    compare.then(|| n.device_quality(shape, shape.tasks, low, low[node::CORES]));
                let score = (at, n.weight, low[node::CORES], quality);
                if best.is_none_or(|(s, _)| score < s) {
                    best = Some((score, *idx));
                }
            }
        }
        let ((at, ..), idx) = best?;
        let n = &self.nodes[idx.idx()];
        low.resize(n.capacity.len(), 0);
        n.sky().window_min(at, shape.stay.until(at), low);
        if n.has_subnode_kept() && !shape.exclusive {
            low[node::CORES] = n.min_cores_withheld(shape.holder(), at, shape.stay.until(at));
        }
        let own = low[node::CORES];
        Some((at, vec![(idx, n.demand(shape, shape.tasks, low, own))]))
    }

    pub(super) fn earliest_set(
        &self,
        shape: &Shape,
        now: Time,
        low: &mut Vec<u32>,
        looked: &mut usize,
    ) -> Option<(Time, Vec<(NodeIdx, Demand)>)> {
        let at = Sweep::new(self, shape, now, looked)?.first()?;
        let view = View::Owner(at, shape.stay.until(at));
        let nodes = self.worth_a_look(shape, view, &shape.candidates);
        *looked += nodes.len();
        let places = self.best_set(shape, view, &nodes, low);
        debug_assert!(places.is_some(), "there is room, but not for the job");
        places.map(|places| (at, places))
    }
}
