//! Why a job waits, when it can expect to start, and what would let it start now.
//!
//! The answer comes from the scheduler itself: the next pass is played on a copy up to the
//! job in question, so everything planned for the jobs ahead of it is taken into account.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use super::guests::Place;
use super::ledger::Broken;
use super::node::{Demand, View};
use super::queue::Entry;
use super::shape::ANY_SWITCHES;
use super::{
    GresIdx, INSTANT, JobId, NodeIdx, PartIdx, Reason, Resources, Scheduler, Span, Time, node,
};
use crate::spec::MemReq;

/// A change that would let a job start at once if everything else stayed as it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Change {
    /// A time limit of at most this.
    Limit(Span),
    /// At most this much memory, in the unit of the request.
    Memory(MemReq),
    /// At most this many CPUs for each task.
    CpusPerTask(u32),
    /// At most this many tasks.
    Tasks(u32),
    /// At most this many nodes.
    Nodes(u32),
    /// At most this much of the generic resource at this position of the request, in its unit.
    Gres(u16, u32),
    /// Sharing the node with other jobs.
    Shared,
}

/// What keeps a queued job waiting in one partition.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Explanation {
    /// The partition.
    pub part: PartIdx,
    /// Set if the job cannot start whatever jobs end.
    pub blocked: Option<Reason>,
    /// If that is because nodes are out of service: those of them that it could use.
    pub missing: Vec<NodeIdx>,
    /// The jobs of the partition run on what others leave idle, so nobody can tell when there
    /// will be room.
    pub guest: bool,
    /// Waiting jobs that are considered before it.
    pub ahead: u32,
    /// When it starts if every job takes as long as its time limit allows and no other job is
    /// submitted ahead of it, and where. None if nobody can tell, and for a guest.
    pub start: Option<(Time, Vec<NodeIdx>)>,
    /// Jobs whose end makes that start possible.
    pub after: Vec<JobId>,
    /// Changes of which any single one would let it start now.
    pub changes: Vec<Change>,
    /// The limit that holds it, if one does.
    pub limit: Option<Broken>,
    /// Licences that it needs and that are not there now.
    pub licenses: Vec<Shortage>,
    /// It could start now on more leaf switches than `--switches` asks for, which it does from
    /// this time on: the number it asks for and that time.
    pub switches: Option<(u32, Time)>,
}

/// A licence of which there is less free than a job wants.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shortage {
    /// Its name.
    pub name: String,
    /// How many the job wants.
    pub wanted: u32,
    /// How many it could have now.
    pub free: u32,
    /// How many the cluster has.
    pub total: u32,
}

impl Explanation {
    const fn about(part: PartIdx) -> Self {
        Self {
            part,
            blocked: None,
            missing: Vec::new(),
            guest: false,
            ahead: 0,
            start: None,
            after: Vec::new(),
            changes: Vec::new(),
            limit: None,
            licenses: Vec::new(),
            switches: None,
        }
    }
}

/// Turns a resource name into its index, and a node name into that of the node.
pub type Lookups<'a> = (
    &'a dyn Fn(&str) -> Option<GresIdx>,
    &'a dyn Fn(&str) -> Option<NodeIdx>,
);

/// The largest value below `most` that works, if smaller values are never worse.
fn largest(most: u64, mut works: impl FnMut(u64) -> bool) -> Option<u64> {
    if most <= 1 || !works(1) {
        return None;
    }
    let (mut good, mut bad) = (1, most);
    while bad - good > 1 {
        let middle = good + (bad - good) / 2;
        if works(middle) {
            good = middle;
        } else {
            bad = middle;
        }
    }
    Some(good)
}

impl Scheduler {
    /// Explains why a queued job waits, for each partition it could run in. `res`, `limit` and
    /// `one_client` are what it was queued with. Empty if it is not queued.
    #[must_use]
    pub fn explain(
        &self,
        job: JobId,
        res: &Resources,
        limit: Span,
        one_client: bool,
        lookups: Lookups<'_>,
        now: Time,
    ) -> Vec<Explanation> {
        if let Some((part, nodes)) = self.destination(job, now + INSTANT) {
            // It has its place.
            return vec![Explanation {
                after: self.leaving(&nodes),
                start: Some((now + INSTANT, nodes)),
                ..Explanation::about(part)
            }];
        }
        let mut left = self.ranks.get(&job).map_or(0, Vec::len);
        let mut s = self.clone();
        s.begin_pass(now);
        // GUARDRAIL-ALLOW(DA-RS-UNTRUSTED-PREALLOC): owner=ALLOC-AUDIT reason=left is self.ranks.get(&job).map_or(0, Vec::len)
        let mut out = Vec::with_capacity(left);
        let mut ahead = HashSet::new();
        // When the jobs planned in this pass would be over.
        let mut planned: Vec<(JobId, Time)> = Vec::new();
        for slot in 0..s.queue.slots() {
            if left == 0 {
                break;
            }
            let entry = *s.queue.get(slot);
            if !entry.is_live() {
                continue;
            }
            if entry.job == job {
                left -= 1;
                let asked = (res, limit, one_client);
                let own = s.pool.set_aside(job);
                out.push(s.look_at(&entry, asked, ahead.len(), &planned, lookups, now));
                s.pool.put_back(job, own);
            }
            let plans = s.pass.starts.len();
            if s.consider(slot, now).is_err() && entry.job != job {
                ahead.insert(entry.job);
            }
            for (job, at) in &s.pass.starts[plans..] {
                let planned_shape = &s.shapes[entry.shape as usize];
                let mut stay = planned_shape.stay;
                if let Some(minimum) = planned_shape.minimum() {
                    stay.limit = minimum + s.grace;
                }
                planned.push((*job, stay.until(*at)));
            }
        }
        if s.guests.is_queued(job) {
            s.begin_guests();
            let mut ahead = 0;
            for slot in 0..s.guests.queue().slots() {
                let entry = *s.guests.queue().get(slot);
                if !entry.is_live() {
                    continue;
                }
                if entry.job == job {
                    let asked = (res, limit, one_client);
                    out.push(s.look_at(&entry, asked, ahead, &planned, lookups, now));
                }
                ahead += usize::from(s.consider_guest(slot, now).is_err());
            }
        }
        out
    }

    /// Explains one entry of a queue, with the pass at just this point.
    fn look_at(
        &mut self,
        entry: &Entry,
        (res, limit, one_client): (&Resources, Span, bool),
        ahead: usize,
        planned: &[(JobId, Time)],
        lookups: Lookups<'_>,
        now: Time,
    ) -> Explanation {
        let mut shape = self.shapes[entry.shape as usize].at(now).into_owned();
        shape.use_minimum(self.grace);
        let throttle = entry.throttle.and_then(|a| self.throttles.get(&a));
        let throttled = throttle.is_some_and(|(running, max)| running >= max);
        let mut told = Explanation {
            blocked: shape
                .blocked
                .or(throttled.then_some(Reason::JobArrayTaskLimit)),
            guest: self.is_spare(shape.part),
            ahead: ahead as u32,
            ..Explanation::about(shape.part)
        };
        if now > entry.latest {
            told.blocked = Some(Reason::Deadline);
        }
        if told.blocked.is_some() {
            return told;
        }
        if let Some(reason) = self.over_limit(entry.profile, entry.shape, now) {
            told.blocked = Some(reason);
            told.limit = self.limit_broken(entry.profile, entry.shape, now);
            // Asking for less may be within the limit.
            let asked = (shape.part, entry.profile);
            told.changes = self.changes(asked, res, limit, one_client, lookups, now);
            return told;
        }
        if shape.memory().is_some_and(|m| !self.connected(m)) {
            told.blocked = Some(Reason::ReqNodeNotAvail);
            return told;
        }
        let licensed = self.licenses_now(&shape, now, Span(0)).is_some();
        if !licensed {
            let needed = self.pool.shortage(&shape.licenses, shape.holder(), now);
            let short = needed
                .into_iter()
                .filter(|(_, wanted, free, _)| free < wanted);
            told.licenses = short
                .map(|(name, wanted, free, total)| Shortage {
                    name,
                    wanted,
                    free,
                    total,
                })
                .collect();
        }
        if self.absence(entry.shape as usize, now) == Some(Reason::ReqNodeNotAvail) {
            told.blocked = Some(Reason::ReqNodeNotAvail);
            let mut missing = shape.reach().to_vec();
            missing.retain(|n| self.away.binary_search(n).is_ok());
            told.missing = missing;
            // Something smaller may find room on the nodes that are left.
            let asked = (shape.part, entry.profile);
            told.changes = self.changes(asked, res, limit, one_client, lookups, now);
            return told;
        }
        let names = |places: Vec<(NodeIdx, Demand)>| -> Vec<NodeIdx> {
            places.into_iter().map(|(n, _)| n).collect()
        };
        let bounded = self.bounded_width(&shape, now, shape.stay.until(now));
        let place = if !licensed {
            None
        } else if told.guest {
            let preferred = self.place_preferred(&shape, entry.profile, now);
            let places = preferred.or_else(|| self.place(&shape, View::Guest(now)));
            places.map(Place::Free)
        } else if let Some(ref shape) = bounded {
            let preferred = self
                .place_preferred(shape, entry.profile, now)
                .map(Place::Free);
            preferred
                .or_else(|| self.place_owner(shape, now))
                .or_else(|| self.place_owner(shape.preferred.as_deref()?, now))
        } else {
            None
        };
        // Whole nodes and rounded CPU counts can cost more than the minimum
        // checked above. The explanation must agree with the actual start.
        if entry.profile != 0
            && let Some(Place::Free(places) | Place::Occupied(places)) = &place
        {
            let waits = matches!(place, Some(Place::Occupied(_)));
            let (alloc, _) = self.allocate(places.clone(), shape.part, waits);
            if let Err(reason) = self.within_limits(entry.profile, &alloc, &shape, now) {
                let taken = self.ledger.amounts(&alloc);
                told.blocked = Some(reason);
                told.limit = self.ledger.broken(entry.profile, &taken, limit, now);
                let asked = (shape.part, entry.profile);
                told.changes = self.changes(asked, res, limit, one_client, lookups, now);
                return told;
            }
        }
        match place {
            Some(Place::Free(places)) => told.start = Some((now, names(places))),
            Some(Place::Occupied(_)) if now + INSTANT > entry.latest => {}
            Some(Place::Occupied(places)) => {
                self.make_room(
                    shape.lends,
                    places.iter().map(|(n, d)| (*n, d.amount.as_slice())),
                );
                let nodes = names(places);
                told.after = self.leaving(&nodes);
                told.start = Some((now + INSTANT, nodes));
            }
            None => {
                if let Some(limit) = shape.layout.switches
                    && limit.most != ANY_SWITCHES
                    && !told.guest
                    && self.has_place(&shape.relaxed(), now)
                {
                    told.switches = Some((limit.most, limit.until));
                }
                if !told.guest {
                    let Some((at, _, places, _)) =
                        self.plan(&shape, now).filter(|p| p.0 <= entry.latest)
                    else {
                        return told;
                    };
                    let nodes = names(places);
                    told.after = self.ending(at, &nodes);
                    let licensed = self.pool.ending(at, &shape.licenses);
                    let more: Vec<JobId> = licensed.filter(|j| !told.after.contains(j)).collect();
                    told.after.extend(more);
                    let before = planned.iter().filter(|(_, end)| *end == at);
                    told.after.extend(before.map(|p| p.0));
                    told.start = Some((at, nodes));
                }
                let asked = (shape.part, entry.profile);
                told.changes = self.changes(asked, res, limit, one_client, lookups, now);
            }
        }
        told
    }

    /// Jobs on these nodes that are expected to end at a certain time.
    fn ending(&self, at: Time, nodes: &[NodeIdx]) -> Vec<JobId> {
        let ends = self.by_end.range((at, JobId(0))..=(at, JobId(u32::MAX)));
        let here = |job: &JobId| {
            let mut held = self.held[job].nodes.iter();
            held.any(|(n, ..)| nodes.contains(n))
        };
        ends.map(|(_, job)| *job).filter(here).collect()
    }

    /// Changes of which any single one lets a job of a profile start now.
    fn changes(
        &mut self,
        (part, profile): (PartIdx, u32),
        res: &Resources,
        limit: Span,
        one_client: bool,
        (gres, node_name): Lookups<'_>,
        now: Time,
    ) -> Vec<Change> {
        let guest = self.is_spare(part);
        let over = self.ledger.over(profile);
        single_changes(res, limit, self.largest_memory(), |res, limit| {
            let shape = self.shape_as(part, res, limit, one_client, over, gres, node_name);
            let shape = shape.ok().filter(|s| s.blocked.is_none());
            shape.is_some_and(|s| {
                if self.licenses_now(&s, now, Span(0)).is_none() {
                    return false;
                }
                let Some(s) = self.bounded_width(&s, now, s.stay.until(now)) else {
                    return false;
                };
                if self.place_preferred(&s, profile, now).is_some() {
                    return true;
                }
                let place = if guest {
                    self.place(&s, View::Guest(now)).map(Place::Free)
                } else {
                    self.place_owner(&s, now)
                };
                let (places, waits) = match place {
                    Some(Place::Free(places)) => (places, false),
                    Some(Place::Occupied(places)) => (places, true),
                    None => return false,
                };
                if profile == 0 {
                    return true;
                }
                let (alloc, _) = self.allocate(places, part, waits);
                self.within_limits(profile, &alloc, &s, now).is_ok()
            })
        })
    }

    /// Changes of which any single one makes a request acceptable in a partition.
    #[must_use]
    pub fn remedies(
        &self,
        part: PartIdx,
        res: &Resources,
        limit: Span,
        one_client: bool,
        (gres, node_name): Lookups<'_>,
    ) -> Vec<Change> {
        single_changes(res, limit, self.largest_memory(), |res, limit| {
            let checked = self.check(part, res, limit, one_client, gres, node_name);
            checked.is_ok_and(|blocked| blocked.is_none())
        })
    }

    fn largest_memory(&self) -> u32 {
        let each = self.nodes.iter().map(|n| n.capacity[node::MEM]);
        each.max().unwrap_or(0)
    }
}

/// Changes to a request of which any single one is enough for `works`. For each kind of change
/// that is the smallest one.
fn single_changes(
    res: &Resources,
    limit: Span,
    largest_node: u32,
    mut works: impl FnMut(&Resources, Span) -> bool,
) -> Vec<Change> {
    let mut found = Vec::new();

    let year = Span::from_mins(366 * 24 * 60);
    let limit_secs = limit.min(year).secs() as u64;
    let secs = |s: u64| Span::from_secs(s as i64);
    found.extend(largest(limit_secs, |s| works(res, secs(s))).map(|s| Change::Limit(secs(s))));

    let (most, unit): (u64, fn(u64) -> MemReq) = match res.mem {
        Some(MemReq::PerNode(m)) => (m, MemReq::PerNode),
        Some(MemReq::PerCpu(m)) => (m, MemReq::PerCpu),
        Some(MemReq::PerGpu(m)) => (m, MemReq::PerGpu),
        // The whole node, or whatever is the default here.
        None | Some(MemReq::WholeNode) => (largest_node.into(), MemReq::PerNode),
    };
    let mem = largest(most, |m| {
        let mem = Some(unit(m));
        works(&Resources { mem, ..res.clone() }, limit)
    });
    found.extend(mem.map(|m| Change::Memory(unit(m))));

    let mut count = |most: u32, set: &dyn Fn(&mut Resources, u32)| {
        let fewer = largest(most.into(), |n| {
            let mut less = res.clone();
            set(&mut less, n as u32);
            works(&less, limit)
        });
        fewer.map(|n| n as u32)
    };
    let cpus = count(res.cpus_per_task.unwrap_or(1), &|r, n| {
        r.cpus_per_task = Some(n);
    });
    found.extend(cpus.map(Change::CpusPerTask));
    // Tasks cannot be fewer than nodes.
    let tasks = count(res.ntasks.unwrap_or(1), &|r, n| r.ntasks = Some(n));
    found.extend(tasks.filter(|n| *n >= res.min_nodes).map(Change::Tasks));
    let nodes = count(res.min_nodes, &|r, n| {
        (r.min_nodes, r.max_nodes) = (n, Some(n));
    });
    found.extend(nodes.map(Change::Nodes));
    for (i, g) in res.gres.iter().enumerate() {
        let fewer = count(g.count, &|r, n| r.gres[i].count = n);
        found.extend(fewer.map(|n| Change::Gres(i as u16, n)));
    }
    if res.exclusive {
        let shared = Resources {
            exclusive: false,
            ..res.clone()
        };
        found.extend(works(&shared, limit).then_some(Change::Shared));
    }
    found
}
