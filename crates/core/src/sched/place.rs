//! Finding room for a shape: on which nodes, and how many tasks on each.

use std::borrow::Cow;

use super::node::{self, Demand, View};
use super::shape::Shape;
use super::sweep::Sweep;
use super::tops::{Top, Tops};
use super::{NodeIdx, Scheduler, Time};

impl Scheduler {
    /// Finds nodes on which the shape fits into what is free there.
    pub(super) fn place(&mut self, shape: &Shape, view: View) -> Option<Vec<(NodeIdx, Demand)>> {
        let single = shape.is_single_node();
        let all = if single {
            shape.single_candidates()
        } else {
            &shape.candidates
        };
        let nodes = self.worth_a_look(shape, view, all);
        self.spend(nodes.len() + Tops::effort(all));
        let mut low = std::mem::take(&mut self.low);
        let result = if single {
            self.best_node(shape, view, &nodes, &mut low)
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
    ) -> Option<(NodeIdx, Demand)> {
        let mut best: Option<((u32, bool, u32, u32), NodeIdx)> = None;
        for idx in nodes {
            let n = &self.nodes[idx.idx()];
            let Some(own) = n.room(shape, view, low) else {
                continue;
            };
            if n.fits(shape, shape.tasks, low) {
                let hot = n.is_hot(shape, shape.tasks, low);
                let borrowed = n.borrowed(shape, shape.tasks, own);
                let mut score = (n.weight, hot, borrowed, low[node::CORES]);
                if matches!(view, View::Guest(_)) {
                    // Where owners go last, it is least in their way.
                    score.0 = u32::MAX - score.0;
                    score.3 = u32::MAX - score.3;
                }
                if best.is_none_or(|(s, _)| score < s) {
                    best = Some((score, *idx));
                }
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
        for idx in nodes {
            let n = &self.nodes[idx.idx()];
            if n.room(shape, view, low).is_some() {
                let tasks = n.max_tasks(shape, limit, low);
                if tasks >= floor {
                    room.push((*idx, tasks));
                }
            }
        }
        let chosen = self.choose(shape, &room)?;
        let mut out = Vec::with_capacity(chosen.len());
        for (idx, tasks) in chosen {
            let n = &self.nodes[idx.idx()];
            let own = n.room(shape, view, low)?;
            out.push((idx, n.demand(shape, tasks, low, own)));
        }
        Some(out)
    }

    /// Chooses nodes and spreads the tasks over them, given how many fit on each.
    ///
    /// Required nodes come first, then lighter nodes, then nodes with more room, then
    /// lower indices. As few nodes as possible are used beyond the minimum.
    pub(super) fn choose(
        &self,
        shape: &Shape,
        room: &[(NodeIdx, u32)],
    ) -> Option<Vec<(NodeIdx, u32)>> {
        let is_required = |i: &NodeIdx| shape.required.binary_search(i).is_ok();
        if room.iter().filter(|(i, _)| is_required(i)).count() < shape.required.len() {
            return None;
        }
        let pick = |by_room: bool| -> Option<Vec<(NodeIdx, u32)>> {
            let mut order = room.to_vec();
            order.sort_by_key(|(i, tasks)| {
                let weight = if by_room {
                    0
                } else {
                    self.nodes[i.idx()].weight
                };
                (!is_required(i), weight, u32::MAX - tasks, *i)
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
        let mut chosen = pick(false).or_else(|| pick(true))?;
        chosen.sort_unstable_by_key(|(i, _)| *i);
        // Deal the tasks out one at a time, so that nodes get equal shares where they can.
        let mut given = vec![0_u32; chosen.len()];
        let mut left = shape.tasks;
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

    /// The earliest start after `now`, and where.
    pub(super) fn earliest(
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
        let mut best: Option<((Time, u32, u32), NodeIdx)> = None;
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
                let score = (at, n.weight, low[node::CORES]);
                if best.is_none_or(|(s, _)| score < s) {
                    best = Some((score, *idx));
                }
            }
        }
        let ((at, ..), idx) = best?;
        let n = &self.nodes[idx.idx()];
        low.resize(n.capacity.len(), 0);
        n.sky().window_min(at, shape.stay.until(at), low);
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
