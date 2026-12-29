//! When a job on several nodes can start for the first time.
//!
//! What fits on a node changes only when something begins or ends there. So every node has a
//! level, which is at least the number of tasks that fit there, and a time until which that holds:
//! then it is looked at again. The search goes from one of these times to the next. If the levels
//! are enough for the job, the nodes that it would use are looked at once more, since less may fit
//! there meanwhile. Either all of them have what their levels say, or some levels sink, and the
//! rest is left alone as soon as what remains is not enough.
//!
//! On a large cluster thousands of jobs may end before the first moment at which enough nodes are
//! free together, and at each of these ends one node has changed and not all.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use super::node::View;
use super::shape::Shape;
use super::{NodeIdx, Scheduler, Time};

/// How many beginnings and ends of reservations are tried at least once no job begins or ends any
/// more. Some that come again and again would keep this going for ever.
const TURNS: usize = 200;

/// The work of looking at one node, beside that of finding out that it is not worth a look.
const LOOK: usize = 4;

/// See the module documentation. Nodes are named by their position among the candidates.
pub(super) struct Sweep<'a> {
    scheduler: &'a Scheduler,
    shape: &'a Shape,
    /// The time that the search has come to, and when a job is over that starts then.
    at: Time,
    until: Time,
    /// Each node that the job uses has so many tasks at least: the others could not take more.
    floor: u32,
    /// And so many at most.
    most: u32,
    levels: Vec<u32>,
    /// When the level was exact.
    exact: Vec<Time>,
    /// When the node is to be looked at again.
    due: Vec<Time>,
    /// All of these times, and some that no longer count.
    events: BinaryHeap<Reverse<(Time, u32)>>,
    /// The nodes that the job must use.
    named: Vec<u32>,
    /// How many of these have room, and for how many tasks.
    named_open: usize,
    named_tasks: u64,
    /// The other nodes that have room, by level, and where each is in its list.
    by_level: Vec<Vec<u32>>,
    place: Vec<u32>,
    others_open: usize,
    others_tasks: u64,
    low: Vec<u32>,
    /// For each count of the constraint, how many nodes with room count for it.
    counted: Vec<usize>,
    /// Which counts each node counts for.
    counts_for: Vec<u32>,
    /// Nodes with room enough in number may not do, so they are tried.
    exact_only: bool,
    /// How much work it is, in nodes looked at.
    looked: &'a mut usize,
}

impl<'a> Sweep<'a> {
    /// A search from `now` on. None if a node that the job must use is never free. The work is
    /// added to `looked`.
    pub(super) fn new(
        scheduler: &'a Scheduler,
        shape: &'a Shape,
        now: Time,
        looked: &'a mut usize,
    ) -> Option<Self> {
        let (floor, most) = (shape.floor(), shape.node_tasks.min(shape.tasks));
        let mut low = Vec::new();
        // Nothing can start before all of these are free.
        let mut at = now;
        for idx in &shape.required {
            let n = &scheduler.nodes[idx.idx()];
            *looked += LOOK;
            let open = n.usable.then(|| n.earliest(shape, floor, now, &mut low));
            at = at.max(open.flatten()?);
        }
        let list = &shape.candidates;
        *looked += list.len() / 8;
        let least = scheduler.least(shape);
        let first = list.iter().map(|idx| {
            // It has too little until something ends there.
            let since = least.map(|least| scheduler.tops.since(*idx, &least));
            since.map_or(at, |since| since.max(at))
        });
        let due: Vec<Time> = first.collect();
        let events = (0..).zip(&due).filter(|(_, at)| !at.is_far());
        let events: Vec<_> = events.map(|(node, at)| Reverse((*at, node))).collect();
        // One side of a matching OR may not have a node that the job must use.
        let named: Option<Vec<usize>> = shape
            .required
            .iter()
            .map(|n| list.binary_search(n).ok())
            .collect();
        let named = named?.into_iter();
        Some(Self {
            scheduler,
            shape,
            at,
            until: shape.stay.until(at),
            floor,
            most,
            levels: vec![0; list.len()],
            exact: vec![Time(i64::MIN); list.len()],
            due,
            events: BinaryHeap::from(events),
            named: named.map(|n| n as u32).collect(),
            named_open: 0,
            named_tasks: 0,
            by_level: vec![Vec::new(); most as usize + 1],
            place: vec![0; list.len()],
            others_open: 0,
            others_tasks: 0,
            low,
            exact_only: shape.counted().is_some() || scheduler.fabric.is_joint(shape),
            counted: vec![0; shape.counted().map_or(0, <[_]>::len)],
            counts_for: shape.counted().map_or_else(Vec::new, |counts| {
                let mask = |node: &NodeIdx| {
                    let terms = (0..).zip(counts);
                    let terms = terms.filter(|(_, (_, list))| list.binary_search(node).is_ok());
                    terms.fold(0, |mask, (i, _): (u32, _)| mask | 1 << i)
                };
                list.iter().map(mask).collect()
            }),
            looked,
        })
    }

    /// The first time at which the job fits.
    pub(super) fn first(&mut self) -> Option<Time> {
        let (mut turns, mut late, mut last) = (0, 0, None);
        loop {
            let (at, _) = self.next()?;
            (self.at, self.until) = (at, self.shape.stay.until(at));
            *self.looked += 1;
            while let Some((due, node)) = self.next()
                && due == at
            {
                self.events.pop();
                self.look(node);
            }
            if self.exact_only {
                if self.confirm_exactly() {
                    return Some(at);
                }
            } else {
                while self.may_fit() {
                    if self.confirm() {
                        return Some(at);
                    }
                }
            }
            turns += 1;
            // Only a long search has to know when that is.
            if turns >= TURNS && at > *last.get_or_insert_with(|| self.last_change()) {
                late += 1;
                if late == TURNS {
                    return None;
                }
            }
        }
    }

    /// The node that is to be looked at next, and when.
    fn next(&mut self) -> Option<(Time, u32)> {
        while let Some(Reverse((due, node))) = self.events.peek().copied() {
            if self.due[node as usize] == due {
                return Some((due, node));
            }
            // It has been looked at since.
            self.events.pop();
        }
        None
    }

    /// When a job ends, or is planned to begin or end, for the last time.
    fn last_change(&self) -> Time {
        let nodes = self.shape.candidates.iter();
        let last = nodes.map(|n| self.scheduler.nodes[n.idx()].sky().last_change());
        last.max().unwrap_or(self.at)
    }

    /// Finds out what fits on a node now, and when more will.
    fn look(&mut self, node: u32) {
        let at = node as usize;
        let n = &self.scheduler.nodes[self.shape.candidates[at].idx()];
        *self.looked += LOOK;
        let view = View::Owner(self.at, self.until);
        let room = n.room(self.shape, view, &mut self.low);
        let fits = room.map_or(0, |_| n.max_tasks(self.shape, self.most, &self.low));
        let level = if fits < self.floor { 0 } else { fits };
        self.set_level(node, level);
        self.exact[at] = self.at;
        let more = (level + 1).max(self.floor);
        let next = if n.usable && more <= self.most {
            n.earliest(self.shape, more, self.at, &mut self.low)
        } else {
            None
        };
        debug_assert!(next.is_none_or(|t| t > self.at), "more fits already");
        self.due[at] = next.unwrap_or(Time::FAR);
        self.events.extend(next.map(|t| Reverse((t, node))));
    }

    fn set_level(&mut self, node: u32, level: u32) {
        let at = node as usize;
        let old = std::mem::replace(&mut self.levels[at], level);
        if old == level {
            return;
        }
        let (was, is) = (usize::from(old > 0), usize::from(level > 0));
        if let Some(mask) = self.counts_for.get(at) {
            for (i, open) in (0..).zip(&mut self.counted) {
                if mask & (1_u32 << i) != 0 {
                    *open = *open - was + is;
                }
            }
        }
        let tasks = |sum: u64| sum - u64::from(old) + u64::from(level);
        if !self.named.is_empty() && self.named.contains(&node) {
            self.named_open = self.named_open - was + is;
            self.named_tasks = tasks(self.named_tasks);
            return;
        }
        self.others_open = self.others_open - was + is;
        self.others_tasks = tasks(self.others_tasks);
        if was > 0 {
            let list = &mut self.by_level[old as usize];
            let place = self.place[at] as usize;
            list.swap_remove(place);
            if let Some(moved) = list.get(place) {
                self.place[*moved as usize] = place as u32;
            }
        }
        if is > 0 {
            let list = &mut self.by_level[level as usize];
            self.place[at] = list.len() as u32;
            list.push(node);
        }
    }

    /// How many nodes there can be beside those that the job must use.
    fn others(&self) -> usize {
        self.shape.max_nodes as usize - self.named.len()
    }

    /// True if the job fits, provided that all nodes have what their levels say.
    fn may_fit(&self) -> bool {
        let tasks = u64::from(self.shape.tasks);
        if self.named_open < self.named.len()
            || self.named_open + self.others_open < self.shape.min_nodes as usize
            || self.named_tasks + self.others_tasks < tasks
        {
            return false;
        }
        if self.others_open <= self.others() {
            return true;
        }
        // Not all of them can be used, so it takes those with the most room.
        let (mut left, mut sum) = (self.others(), self.named_tasks);
        for (level, list) in self.by_level.iter().enumerate().rev() {
            let used = list.len().min(left);
            sum += used as u64 * level as u64;
            left -= used;
            if sum >= tasks || left == 0 {
                break;
            }
        }
        sum >= tasks
    }

    /// Looks again at the nodes with the most room, as many as it takes. False if one of them had
    /// less than its level. Ends as soon as it is clear that the job does not fit.
    fn confirm(&mut self) -> bool {
        let mut all = true;
        for i in 0..self.named.len() {
            if !self.holds(self.named[i]) {
                all = false;
                if !self.may_fit() {
                    return false;
                }
            }
        }
        let mut nodes = self.named.len();
        let mut tasks = self.named_tasks;
        for level in (1..=self.most as usize).rev() {
            let mut i = 0;
            while let Some(node) = self.by_level[level].get(i).copied() {
                let enough = nodes >= self.shape.min_nodes as usize;
                if enough && tasks >= u64::from(self.shape.tasks) {
                    return all;
                }
                if self.holds(node) {
                    nodes += 1;
                    tasks += level as u64;
                    i += 1;
                } else {
                    // Another one is in its place now.
                    all = false;
                    if !self.may_fit() {
                        return false;
                    }
                }
            }
        }
        all
    }

    /// True if a job that counts, or whose nodes have to go together, fits now. Looks at every
    /// node with room, since which of them it would use depends on what they are to each other.
    fn confirm_exactly(&mut self) -> bool {
        let enough = |s: &Self| {
            let counts = s.shape.counted().unwrap_or_default();
            s.may_fit()
                && counts
                    .iter()
                    .zip(&s.counted)
                    .all(|((n, _), open)| *open >= *n as usize)
        };
        if !enough(self) {
            return false;
        }
        for node in 0..self.levels.len() as u32 {
            if self.levels[node as usize] > 0 {
                self.holds(node);
            }
        }
        if !enough(self) {
            return false;
        }
        let nodes = self.shape.candidates.iter().zip(&self.levels);
        let room: Vec<_> = nodes
            .filter(|(_, level)| **level > 0)
            .map(|(node, level)| (*node, *level))
            .collect();
        self.scheduler.choose(self.shape, &room).is_some()
    }

    /// True if a node has what its level says. If not, the level sinks.
    fn holds(&mut self, node: u32) -> bool {
        let at = node as usize;
        if self.exact[at] == self.at {
            return true;
        }
        let level = self.levels[at];
        self.look(node);
        debug_assert!(self.levels[at] <= level, "more fits than until it was due");
        self.levels[at] == level
    }
}

#[cfg(test)]
mod tests;
