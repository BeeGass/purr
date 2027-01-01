//! The scheduler: which job starts where, and when the others can expect to.
//!
//! The whole policy is one rule, applied to the queue in priority order:
//!
//! > Start the job if it fits from now until its time limit without touching anything
//! > planned for a job ahead of it. Otherwise plan it at its earliest possible start.
//!
//! After `reserve_depth` plans, later jobs may still start now but are not planned.
//!
//! Three things make this cheap without changing the outcome:
//!
//! - During a pass free resources only shrink. A shape that could not start stays unable
//!   to start, and so does every shape that is at least as hard to place.
//! - A pass is a fold over the queue. Unless something was freed, a new job behind everyone
//!   else continues the last pass, with the result it would have had if it had been queued
//!   when that pass began. Plans made earlier in the pass keep their nodes.
//! - Passes run only when an event could change the outcome. Time passing cannot.

mod domains;
mod explain;
mod fabric;
mod flexible;
mod group;
mod guests;
mod ledger;
mod license;
mod locality;
mod memory;
mod node;
mod openings;
mod pass;
mod place;
mod queue;
pub mod remote_license;
mod request;
mod routes;
mod shape;
mod skyline;
mod sweep;
mod together;
mod tops;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

pub use explain::{Change, Explanation, Lookups, Shortage};
pub use flexible::longest_grant;
pub use ledger::{Broken, Holding, Ledger, Timed};
pub use locality::Spot;
pub use request::uniform_nodes;
pub use shape::processor_cores;
pub use skyline::Skyline;

use crate::acct::Profile;
use crate::bits::BitSet;
use crate::cluster::{NodeConfig, Params, PartitionConfig, SelectBy};
use crate::ids::{GresIdx, JobId, NodeIdx, PartIdx};
use crate::job::{Alloc, Reason};
use crate::reserve::Period;
use crate::spec::Resources;
use crate::time::{Span, Time};
use crate::topology::Topology;
use fabric::Fabric;
use guests::Guests;
use license::Pool;
use node::{Node, View};
use openings::Openings;
use queue::{Entry, Queue, Rank};
use request::Template;
use shape::{Layout, Shape};
use tops::Tops;

/// The shortest time there is.
const INSTANT: Span = Span(1);

/// The shortest time limit.
pub(crate) const SHORTEST: Span = Span::from_secs(1);

/// Comparing shapes only pays if trying one means looking at more nodes than this.
const COMPARE_ABOVE: usize = 8;

/// Why a request was turned away at submission.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Impossible {
    /// No set of nodes in the partition could ever satisfy it.
    Nodes(String),
    /// No node in the partition has this much memory.
    Memory(String),
    /// Unknown or contradictory generic resources.
    Gres(String),
    /// A node in `--nodelist` or `--exclude` does not exist or is outside the partition.
    NodeName(String),
    /// No node in the cluster has the features that `--constraint` asks for.
    Feature(String),
    /// There is no such reservation, or it has none of the nodes.
    Reservation(String),
    /// There is no such licence, or not so many.
    License(String),
    /// No node has what `--prefer` asks for.
    Prefer(String),
    /// The network cannot hold the job the way it asks for.
    Topology(String),
}

/// A decision to start a job.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Start {
    /// The job.
    pub job: JobId,
    /// The partition it starts in.
    pub part: PartIdx,
    /// What it gets.
    pub alloc: Alloc,
    /// The chosen time for a flexible job. None for an ordinary fixed limit.
    pub cut: Option<Span>,
}

/// Something about a waiting job that changed in a pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Waiting {
    /// The job.
    pub job: JobId,
    /// Why it waits.
    pub reason: Reason,
}

/// Counters for `sdiag`.
#[derive(Clone, Copy, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Stats {
    /// Passes that started from the head of the queue.
    pub full_passes: u64,
    /// Passes that continued the previous one.
    pub continued: u64,
    /// Queue entries looked at.
    pub examined: u64,
    /// Queue entries settled by a remembered failure.
    pub remembered: u64,
    /// Jobs started.
    pub started: u64,
    /// Plans made.
    pub planned: u64,
}

/// A partition as the scheduler sees it.
#[derive(Clone, Debug)]
struct Part {
    nodes: Arc<[NodeIdx]>,
    /// Equal static capacity and weight, in increasing node order. A plain
    /// CPU/memory request needs only one empty-node capacity check here.
    uniform: bool,
    starts: bool,
    down_reason: Reason,
    cfg: PartitionConfig,
}

/// A job that holds resources.
#[derive(Clone, Debug)]
struct Held {
    until: Time,
    nodes: Vec<(NodeIdx, BitSet, Vec<u32>)>,
    throttle: Option<JobId>,
    cores_released: bool,
    holder: Option<u16>,
}

/// State of the current pass, kept so that the next one can continue it.
#[derive(Clone, Debug, Default)]
struct Pass {
    /// False if resources were freed or the queue changed before `next`.
    valid: bool,
    /// Next queue position to look at.
    next: usize,
    /// Distinguishes this pass in `failed_in` and `timeless_in`.
    number: u32,
    /// Plans made.
    plans: u32,
    /// Shapes that could not start, for comparison.
    failed: Vec<u32>,
    /// Planned starts.
    starts: Vec<(JobId, Time)>,
    /// Partitions that already have a job waiting for resources.
    blocked_parts: BTreeSet<PartIdx>,
}

/// A reservation, as far as it decides what starts where.
#[derive(Clone, Debug)]
pub struct Holder {
    /// Its name.
    pub name: String,
    /// When.
    pub period: Period,
    /// The nodes that are kept, in order.
    pub nodes: Arc<[NodeIdx]>,
    /// They are to be worked on, and not to be used.
    pub maintenance: bool,
    /// The reservation is for licences alone: its jobs may run on any nodes.
    pub anywhere: bool,
    /// Licences that are kept for its jobs, by name, and how many of each.
    pub licenses: Vec<(String, u32)>,
    /// Optional per-node reserved physical core counts aligned with `nodes`.
    /// Empty means whole-node reservation.
    pub core_cnt: Vec<u32>,
}

/// The scheduler. All of it can be rebuilt from the cluster state.
// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal flags (select_memory, socket_requests, plain, reclaim_licenses)
#[derive(Clone, Debug, Default)]
pub struct Scheduler {
    nodes: Vec<Node>,
    parts: Vec<Option<Part>>,
    select_memory: bool,
    reserve_depth: u32,
    #[cfg(feature = "reservation-experiment")]
    extra_reservations: Vec<JobId>,
    shapes: Vec<Shape>,
    shape_ids: HashMap<Shape, u32>,
    /// What requests seen before come to; working it out looks at every node.
    templates: HashMap<Resources, Vec<Template>>,
    /// A topology update can change a cached admission or a queued mask.
    socket_requests: bool,
    /// Every list of candidate nodes in use, to share them.
    lists: HashSet<Arc<[NodeIdx]>>,
    /// Nodes that would do for a request on several nodes if they were empty, as shapes name
    /// them. If they are there, nobody has to look for others.
    examples: Vec<Vec<NodeIdx>>,
    /// The most hardware threads in a core of any node.
    threads_most: u32,
    /// What the nodes have free at most, as long as the pass is valid.
    tops: Tops,
    /// Until when the nodes are there, as long as the pass is valid. Not kept up if all of them
    /// are and always will be.
    openings: Openings,
    /// Pass in which a shape last failed to start.
    failed_in: Vec<u32>,
    /// Pass in which no time at all was found for a shape. There is none later in the pass, since
    /// nothing becomes free meanwhile.
    timeless_in: Vec<u32>,
    /// What [`Self::absence`] last said about each shape, in which state of the nodes and when.
    absent_in: Vec<(u64, Time, Option<Reason>)>,
    /// Counts what may change those answers.
    nodes_state: u64,
    /// The nodes that are out of service, in order.
    away: Vec<NodeIdx>,
    queue: Queue,
    /// Queue ranks of each queued job, one for each of its partitions.
    ranks: HashMap<JobId, Vec<Rank>>,
    /// Only unstarted components belong to an admission group.
    groups: HashMap<JobId, crate::spec::Group>,
    held: HashMap<JobId, Held>,
    by_end: BTreeSet<(Time, JobId)>,
    /// Running tasks and the limit, for arrays with a limit.
    throttles: HashMap<JobId, (u32, u32)>,
    pass: Pass,
    guests: Guests,
    /// The reservations, which nodes and shapes name by position.
    holders: Vec<Holder>,
    /// Who holds which licences.
    pool: Pool,
    /// The network.
    fabric: Fabric,
    routes: Option<Box<routes::Routes>>,
    /// What the configuration says of how every job is laid out.
    defaults: Layout,
    /// The longest a job waits for few switches.
    max_switch_wait: Span,
    stats: Stats,
    /// Scratch space for window minima.
    low: Vec<u32>,
    /// Compare shapes only if they have more candidate nodes than this.
    compare_above: usize,
    /// How far a job may exceed its limit; part of how long it is expected to hold things.
    grace: Span,
    /// How long guests may take to leave.
    patience: Span,
    /// Look at every job afresh instead of remembering failures. Used by tests.
    plain: bool,
    /// Whether `Reason::Licenses` may trigger preemption for the head-of-queue job.
    reclaim_licenses: bool,
    /// How much may still be looked at before others get their turn; any amount if none.
    budget: Option<usize>,
    /// Limits of accounts and QOS, and what runs against them.
    ledger: Ledger,
    /// Domain membership and floors for this configuration.
    domains: Vec<crate::budget::Domain>,
    memory: Vec<memory::Binding>,
    /// Only present while a simulation observes decisions in one scheduler pass.
    pub(crate) grant_order: Option<Vec<JobId>>,
}

/// A node as given to [`Scheduler::new`].
#[derive(Clone, Debug)]
pub struct NodeInput {
    /// Configuration; `None` for a node that is no longer configured.
    pub cfg: Option<Arc<NodeConfig>>,
    /// Groups of cores that share a last-level cache.
    pub caches: Vec<BitSet>,
    /// In service and responding.
    pub usable: bool,
}

impl Scheduler {
    /// A scheduler for the given nodes and partitions with nothing running or queued.
    /// Positions in `nodes` and `parts` are node and partition indices.
    #[must_use]
    pub fn new(
        nodes: &[NodeInput],
        parts: &[Option<(PartitionConfig, Vec<NodeIdx>)>],
        select: SelectBy,
        select_memory: bool,
        reserve_depth: u32,
        gres: &dyn Fn(&str) -> Option<GresIdx>,
        now: Time,
    ) -> Self {
        let absent = NodeConfig::simple("", 0, 1, 0);
        let cfgs = nodes.iter().map(|n| n.cfg.clone()).collect();
        let nodes: Vec<Node> = nodes
            .iter()
            .map(|n| {
                let cfg = n.cfg.as_deref().unwrap_or(&absent);
                let mut node = Node::new(cfg, select, &n.caches, gres, now);
                node.usable = n.usable && n.cfg.is_some();
                node
            })
            .collect();
        let parts = parts
            .iter()
            .map(|p| {
                p.as_ref().map(|(cfg, members)| Part {
                    nodes: Arc::from(members.as_slice()),
                    uniform: members.windows(2).all(|w| {
                        let (a, b) = (&nodes[w[0].idx()], &nodes[w[1].idx()]);
                        w[0] < w[1]
                            && a.threads == b.threads
                            && a.weight == b.weight
                            && a.capacity[node::CORES] == b.capacity[node::CORES]
                            && a.capacity[node::MEM] == b.capacity[node::MEM]
                    }),
                    starts: cfg.state.starts(),
                    down_reason: if cfg.state == crate::cluster::PartitionState::Inactive {
                        Reason::PartitionInactive
                    } else {
                        Reason::PartitionDown
                    },
                    cfg: cfg.clone(),
                })
            })
            .collect();
        let threads_most = nodes.iter().map(|n| n.threads).max().unwrap_or(1).max(1);
        let away = (0..nodes.len()).filter(|i| nodes[*i].is_away());
        let smallest_core = match select {
            SelectBy::Core => nodes.iter().map(|n| n.threads).min().unwrap_or(1),
            SelectBy::Cpu => 1,
        };
        Self {
            away: away.map(|i| NodeIdx(i as u32)).collect(),
            ledger: Ledger::new(cfgs, smallest_core),
            nodes,
            threads_most,
            parts,
            select_memory,
            reserve_depth: reserve_depth.max(1),
            #[cfg(feature = "reservation-experiment")]
            extra_reservations: Vec::new(),
            compare_above: COMPARE_ABOVE,
            nodes_state: 1,
            pass: Pass {
                number: 1,
                ..Pass::default()
            },
            ..Self::default()
        }
    }

    /// How long a job may run past its limit (`OverTimeLimit`). Set before anything is
    /// queued.
    pub fn set_grace(&mut self, grace: Span) {
        self.grace = grace;
    }

    /// How long guests that were told to leave may take for it.
    pub fn set_patience(&mut self, patience: Span) {
        self.patience = patience;
    }

    /// See [`Self::set_patience`].
    #[must_use]
    pub const fn patience(&self) -> Span {
        self.patience
    }

    /// Takes the network and the settings of how jobs are laid out. The nodes are configured in
    /// the order of `configured`. Set before anything is queued.
    pub fn set_layout(
        &mut self,
        topology: &Topology,
        configured: &[NodeIdx],
        index: &dyn Fn(&str) -> Option<NodeIdx>,
        params: &Params,
    ) {
        self.fabric = Fabric::new(topology, configured, self.nodes.len(), index);
        let metered = params.node.placement_meter.is_some();
        self.routes = (params.node.balance_fabric || metered).then(|| {
            Box::new(routes::Routes::new(
                topology,
                self.nodes.len(),
                index,
                metered,
            ))
        });
        self.defaults = Layout {
            lln: params.lln,
            pack: params.pack_nodes,
            core_per_task: params.one_task_per_core,
            ..Layout::default()
        };
        self.max_switch_wait = params.max_switch_wait;
        self.domains.clone_from(&params.budgets);
        self.configure_memory(params);
    }

    /// Gives the cluster its licences. Set before anything is queued, and before the
    /// reservations.
    pub fn set_licenses(&mut self, configured: &[(String, u32)], allow_over: bool, now: Time) {
        self.pool = Pool::new(configured, allow_over, now);
    }

    /// Enables or disables preempting lower-priority jobs that hold licenses
    /// needed by the head-of-queue job.
    pub(crate) fn set_reclaim_licenses(&mut self, on: bool) {
        self.reclaim_licenses = on;
    }

    /// Keeps nodes and licences for reservations. Set before anything is queued. When one of
    /// them begins or ends, a new scheduler is needed.
    pub fn set_reservations(&mut self, all: Vec<Holder>) {
        for (i, holder) in all.iter().enumerate() {
            for (pos, node) in holder.nodes.iter().enumerate() {
                if let Some(n) = self.nodes.get_mut(node.idx()) {
                    let units = holder
                        .core_cnt
                        .get(pos)
                        .copied()
                        .map_or(0, |c| c.saturating_mul(n.core_units()));
                    n.kept.push((i as u16, holder.period, units));
                }
            }
            self.pool.keep(i as u16, holder.period, &holder.licenses);
        }
        self.holders = all;
    }

    /// Resolves a single reservation name or comma-separated fallback list to a holder index,
    /// preferring a currently active reservation or the earliest upcoming start.
    #[must_use]
    pub(crate) fn holder_of(&self, reservation: Option<&str>, at: Time) -> Option<u16> {
        let names = crate::reserve::parse_list(reservation?)?;
        let mut best_upcoming: Option<(Time, u16)> = None;
        for name in names {
            let Some(pos) = self.holders.iter().position(|h| h.name == name) else {
                continue;
            };
            let Ok(idx) = u16::try_from(pos) else {
                continue;
            };
            let period = self.holders[pos].period;
            if period.is_on(at) {
                return Some(idx);
            }
            if let Some((from, _)) = period.next(at)
                && best_upcoming.is_none_or(|(best_from, _)| from < best_from)
            {
                best_upcoming = Some((from, idx));
            }
        }
        best_upcoming.map(|(_, idx)| idx)
    }

    /// True if any reservation uses sub-node `CoreCnt=` allocation.
    pub(super) fn has_subnode_reservations(&self) -> bool {
        self.holders.iter().any(|h| !h.core_cnt.is_empty())
    }

    /// Builds a fresh `NodeAlloc` on `node` matching `template`'s per-node footprint for live
    /// job expansion without oversubscribing running jobs, plans, or reservations.
    #[must_use]
    pub(crate) fn expand_node_alloc(
        &self,
        node: NodeIdx,
        template: &crate::job::NodeAlloc,
        now: Time,
        until: Time,
        holder: Option<u16>,
        exclusive: bool,
    ) -> Option<crate::job::NodeAlloc> {
        self.nodes
            .get(node.idx())?
            .expand_alloc(node, template, now, until, holder, exclusive)
    }

    /// The reservations that keep nodes now or later.
    #[must_use]
    pub fn reservations(&self) -> &[Holder] {
        &self.holders
    }

    /// Stops remembering failures, so that every job is looked at afresh.
    #[doc(hidden)]
    pub fn set_plain(&mut self, plain: bool) {
        self.plain = plain;
    }

    /// Counters since the scheduler was created.
    #[must_use]
    pub const fn stats(&self) -> Stats {
        self.stats
    }

    /// Jobs waiting in the queue, counting a job once for each of its partitions.
    #[must_use]
    pub fn queued(&self) -> usize {
        self.queue.len()
    }

    /// Makes the next pass start from the head of the queue, after something that no event
    /// said, such as a wait that is over.
    pub fn reconsider(&mut self) {
        self.pass.valid = false;
        self.guests.look_again();
    }

    /// Planned starts from the latest pass, in queue order.
    #[must_use]
    pub fn planned(&self) -> &[(JobId, Time)] {
        &self.pass.starts
    }

    /// True if [`Self::run`] could decide something new.
    #[must_use]
    pub fn is_stale(&self) -> bool {
        !self.pass.valid || self.pass.next < self.queue.slots() || self.guests.is_stale()
    }

    // --- accounting -----------------------------------------------------------------

    /// The limits of accounts and QOS.
    #[must_use]
    pub const fn ledger(&self) -> &Ledger {
        &self.ledger
    }

    /// The same, to say what profiles there are and what was used.
    pub const fn ledger_mut(&mut self) -> &mut Ledger {
        &mut self.ledger
    }

    /// The number of a profile of limits, to queue or hold a job under.
    pub fn profile(&mut self, profile: Profile) -> u32 {
        self.ledger.profile(profile)
    }

    /// Why the least that a request could get in a partition breaks a limit of a profile,
    /// whatever else runs.
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub fn over_alone(
        &self,
        (part, profile): (PartIdx, u32),
        res: &Resources,
        limit: Span,
        one_client: bool,
        gres: &dyn Fn(&str) -> Option<GresIdx>,
        node_name: &dyn Fn(&str) -> Option<NodeIdx>,
    ) -> Option<Reason> {
        let over = self.ledger.over(profile);
        let shape = self.shape_as(part, res, limit, one_client, over, gres, node_name);
        let config = self.parts.get(part.idx()).and_then(Option::as_ref);
        let weights = config.map_or(&[][..], |p| &p.cfg.billing_weights);
        let least = self.ledger.least_of(&shape.ok()?, weights);
        self.ledger.alone(profile, &least, limit)
    }

    /// Counts a job that holds its place against the limits of a profile until `end`.
    pub fn book(&mut self, job: JobId, profile: u32, alloc: &Alloc, end: Time) {
        let amounts = self.ledger.amounts(alloc);
        self.ledger.book(job, profile, amounts, end);
    }

    /// Lets a pass look at everything again, after something but a job or a node changed.
    pub fn look_again(&mut self) {
        self.pass.valid = false;
        self.guests.look_again();
    }

    /// For replay only, allow up to three named jobs to be planned after the
    /// usual depth is exhausted. Unused slots do not transfer to other jobs.
    #[cfg(feature = "reservation-experiment")]
    pub fn set_extra_reservations(&mut self, selected: &[JobId]) {
        let selected = &selected[..selected.len().min(3)];
        if self.extra_reservations != selected {
            self.extra_reservations.clear();
            self.extra_reservations.extend_from_slice(selected);
            self.look_again();
        }
    }

    // --- queue ----------------------------------------------------------------------

    /// Adds an eligible job. `throttle` names its array and how many tasks may run at once.
    /// `since` is when it could first have started. Partitions in which the job can no longer run
    /// are skipped.
    #[allow(clippy::too_many_arguments)]
    pub fn enqueue(
        &mut self,
        job: JobId,
        priority: u32,
        parts: &[PartIdx],
        res: &Resources,
        limit: Span,
        one_client: bool,
        throttle: Option<(JobId, u32)>,
        since: Time,
        gres: &dyn Fn(&str) -> Option<GresIdx>,
        node_name: &dyn Fn(&str) -> Option<NodeIdx>,
    ) {
        self.enqueue_as(
            job,
            priority,
            parts,
            &[],
            res,
            limit,
            one_client,
            throttle,
            since,
            gres,
            node_name,
        );
    }

    /// [`Self::enqueue`] for a job that limits hold for: `profiles` names those of each of
    /// `parts`, see [`Self::profile`].
    #[allow(clippy::too_many_arguments)]
    pub fn enqueue_as(
        &mut self,
        job: JobId,
        priority: u32,
        parts: &[PartIdx],
        profiles: &[u32],
        res: &Resources,
        limit: Span,
        one_client: bool,
        throttle: Option<(JobId, u32)>,
        since: Time,
        gres: &dyn Fn(&str) -> Option<GresIdx>,
        node_name: &dyn Fn(&str) -> Option<NodeIdx>,
    ) {
        self.enqueue_until(
            job,
            priority,
            parts,
            profiles,
            res,
            limit,
            one_client,
            throttle,
            since,
            Time::FAR,
            None,
            gres,
            node_name,
        );
    }

    /// As `enqueue_as`, with an inclusive latest start for deadline-aware plans.
    /// Returns whether at least one partition could represent this request.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn enqueue_until(
        &mut self,
        job: JobId,
        priority: u32,
        parts: &[PartIdx],
        profiles: &[u32],
        res: &Resources,
        limit: Span,
        one_client: bool,
        throttle: Option<(JobId, u32)>,
        since: Time,
        latest: Time,
        pairing: Option<crate::pairing::Load>,
        gres: &dyn Fn(&str) -> Option<GresIdx>,
        node_name: &dyn Fn(&str) -> Option<NodeIdx>,
    ) -> bool {
        if let Some((array, max)) = throttle {
            self.throttles.entry(array).or_insert((0, max)).1 = max;
        }
        // GUARDRAIL-ALLOW(DA-RS-UNTRUSTED-PREALLOC): owner=ALLOC-AUDIT reason=bounded by caller parts.len()
        let mut ranks = Vec::with_capacity(parts.len());
        let mut accepted = false;
        for (i, part) in parts.iter().enumerate() {
            let profile = profiles.get(i).copied().unwrap_or(0);
            let over = self.ledger.over(profile);
            self.learn(*part, res, one_client, gres, node_name);
            let found = self.shape_as(*part, res, limit, one_client, over, gres, node_name);
            let Ok(mut shape) = found else {
                continue;
            };
            accepted = true;
            shape.waiting_since(since);
            if let Some(load) = pairing
                && self.parts[part.idx()]
                    .as_ref()
                    .is_some_and(|p| p.cfg.gpu_pairing)
                && shape.is_single_node()
                && !shape.exclusive
            {
                shape.pairing = Some(load);
                if let Some(preferred) = &mut shape.preferred {
                    Arc::make_mut(preferred).pairing = Some(load);
                }
            }
            let tier = self.parts[part.idx()]
                .as_ref()
                .map_or(1, |p| p.cfg.priority_tier);
            let shape = self.intern(shape);
            let rank = Rank::new(tier, priority, job);
            let mut entry = Entry::new(rank, job, shape, throttle.map(|t| t.0));
            entry.profile = profile;
            entry.latest = latest;
            if self.is_spare(*part) {
                self.guests.enqueue(entry);
                continue;
            }
            let at = self.queue.insert(entry);
            if at < self.pass.next {
                self.pass.valid = false;
            }
            ranks.push(rank);
        }
        self.ranks.insert(job, ranks);
        accepted
    }

    /// True if the jobs of a partition are guests.
    fn is_spare(&self, part: PartIdx) -> bool {
        let part = self.parts.get(part.idx()).and_then(Option::as_ref);
        part.is_some_and(|p| p.cfg.sharing.spare)
    }

    /// When and where a job would start if it were queued now, and how many hardware threads
    /// it would get. For a guest nobody can tell, unless there is room for it now. A job of a
    /// profile has its partition limits set aside as that says; other limits of it, which
    /// running jobs decide, are not looked at.
    #[allow(clippy::too_many_arguments)]
    pub fn estimate(
        &mut self,
        (part, profile): (PartIdx, u32),
        res: &Resources,
        limit: Span,
        one_client: bool,
        gres: &dyn Fn(&str) -> Option<GresIdx>,
        node_name: &dyn Fn(&str) -> Option<NodeIdx>,
        now: Time,
    ) -> Option<(Time, Vec<NodeIdx>, u32)> {
        if now.is_far() {
            return None;
        }
        let over = self.ledger.over(profile);
        let mut shape = self
            .shape_as(part, res, limit, one_client, over, gres, node_name)
            .ok()
            .filter(|s| s.blocked.is_none())?;
        shape.waiting_since(now);
        shape.use_minimum(self.grace);
        self.pool.stretch_overdue(now);
        let (at, places) = if self.is_spare(part) {
            self.licenses_now(&shape, now, Span(0))?;
            let preferred = self.place_preferred(&shape, profile, now);
            (
                now,
                preferred.or_else(|| self.place(&shape, View::Guest(now)))?,
            )
        } else {
            let preferred = self.licenses_now(&shape, now, Span(0)).and_then(|_| {
                let bound = self.bounded_width(&shape, now, shape.stay.until(now))?;
                self.place_preferred(&bound, profile, now).or_else(|| {
                    bound
                        .socket
                        .and_then(|_| self.place(&bound, View::Owner(now, bound.stay.until(now))))
                })
            });
            if let Some(places) = preferred {
                (now, places)
            } else {
                let (at, places, _) = self.earliest_switched(&shape, now)?;
                (at, places)
            }
        };
        let cpus = places
            .iter()
            .map(|(n, d)| {
                d.specialization.as_ref().map_or_else(
                    || d.amount[node::CORES] * self.nodes[n.idx()].threads,
                    |(_, n)| *n,
                )
            })
            .sum();
        Some((at, places.into_iter().map(|p| p.0).collect(), cpus))
    }

    /// True if a job is in the queue.
    #[must_use]
    pub fn is_queued(&self, job: JobId) -> bool {
        self.ranks.contains_key(&job) || self.guests.is_queued(job) || self.is_arriving(job)
    }

    /// The first ordinary job that could be helped by reclaiming resources. Do not
    /// jump an earlier queue entry or an owner already waiting for a guest.
    pub(crate) fn preemptor(&self) -> Option<(JobId, PartIdx, &[NodeIdx])> {
        let entry = self.queue.iter().next()?;
        if self.groups.contains_key(&entry.job) {
            return None;
        }
        let eligible = entry.reason == Reason::Resources
            || (self.reclaim_licenses && entry.reason == Reason::Licenses);
        if !eligible {
            return None;
        }
        let shape = &self.shapes[entry.shape as usize];
        Some((entry.job, shape.part, &shape.candidates))
    }

    /// Shared resources that could make an otherwise unrelated holder relevant.
    /// Restricts license preemption to non-`purr.budget.` pools and non-`OR`
    /// requests (`shape.licenses.len() == 1`).
    pub(crate) fn pools_for_first(&self) -> BTreeSet<String> {
        let Some(entry) = self.queue.iter().next() else {
            return BTreeSet::new();
        };
        let shape = &self.shapes[entry.shape as usize];
        if shape.licenses.len() != 1 {
            return BTreeSet::new();
        }
        shape
            .licenses
            .iter()
            .flat_map(|list| self.pool.named(list))
            .map(|p| p.0)
            .filter(|name| !name.starts_with(crate::budget::PREFIX))
            .collect()
    }

    /// Why a queued job waits. If it could run in several partitions that is said of the one in
    /// which the least is missing. None if no pass has come to it yet.
    #[must_use]
    pub fn reason(&self, job: JobId) -> Option<Reason> {
        let ranks = self.ranks.get(&job).map_or(&[][..], Vec::as_slice);
        let owner = ranks.iter().flat_map(|r| self.queue.reasons(*r));
        let guest = self.guests.ranks(job).iter();
        let guest = guest.flat_map(|r| self.guests.queue().reasons(*r));
        owner.chain(guest).min_by_key(|r| r.distance())
    }

    /// The current reason of each waiting owner entry, before combining
    /// alternative partitions into a single displayed reason.
    pub fn owner_reasons(&self) -> impl Iterator<Item = (JobId, PartIdx, Reason)> + '_ {
        self.queue
            .iter()
            .map(|e| (e.job, self.shapes[e.shape as usize].part, e.reason))
    }

    /// Removes a job from the queue. Returns false if it was not queued.
    pub fn dequeue(&mut self, job: JobId) -> bool {
        if self.groups.remove(&job).is_some() {
            self.pass.valid = false;
        }
        if self.turn_back(job) {
            return true;
        }
        self.guests.dequeue(job);
        let Some(ranks) = self.ranks.remove(&job) else {
            return false;
        };
        for rank in ranks {
            let Some(slot) = self.queue.remove(rank).filter(|s| *s < self.pass.next) else {
                continue;
            };
            let planned = self.pass.starts.iter().any(|(j, _)| *j == job);
            // Its plan is void, which may let others start. Or it was the first to wait for
            // resources, which another one is now.
            if planned || self.queue.get(slot).reason == Reason::Resources {
                self.pass.valid = false;
            }
        }
        true
    }

    /// Gives queued jobs other priorities. Much cheaper than queueing each again when many
    /// change, as with fair share.
    pub fn reprioritize(&mut self, new: &HashMap<JobId, u32>) {
        self.queue.rerank(new);
        self.guests.queue_mut().rerank(new);
        for (job, priority) in new {
            for rank in self.ranks.get_mut(job).into_iter().flatten() {
                *rank = rank.with_priority(*priority);
            }
            self.guests.reprioritize(*job, *priority);
        }
        self.pass.valid = false;
        self.guests.look_again();
    }

    /// Changes how many tasks of an array may run at once.
    pub fn set_throttle(&mut self, array: JobId, max: u32) {
        if let Some(t) = self.throttles.get_mut(&array) {
            t.1 = max;
            self.pass.valid = false;
        }
    }

    // --- running jobs ---------------------------------------------------------------

    /// Records that a job holds resources, while rebuilding after a restart. The caller has
    /// made sure that the node still has everything that its jobs hold.
    pub fn hold(
        &mut self,
        job: JobId,
        alloc: &Alloc,
        now: Time,
        until: Time,
        throttle: Option<(JobId, u32)>,
    ) {
        self.hold_in_reservation(job, alloc, None, now, until, throttle);
    }

    /// Like [`Self::hold`], also attributing held cores to `holder` for sub-node `CoreCnt=`
    /// reservation accounting.
    pub(crate) fn hold_in_reservation(
        &mut self,
        job: JobId,
        alloc: &Alloc,
        holder: Option<u16>,
        now: Time,
        until: Time,
        throttle: Option<(JobId, u32)>,
    ) {
        let licenses = self.pool.positions(&alloc.licenses);
        if let Some(routes) = &mut self.routes {
            routes.add(job, alloc);
        }
        self.pool.take(job, &licenses, now, until);
        if alloc.guest {
            self.hold_guest(job, alloc, throttle);
            return self.set_end(job, now, until);
        }
        // GUARDRAIL-ALLOW(DA-RS-UNTRUSTED-PREALLOC): owner=ALLOC-AUDIT reason=bounded by alloc.nodes.len()
        let mut nodes = Vec::with_capacity(alloc.nodes.len());
        for a in &alloc.nodes {
            let Some(n) = self.nodes.get_mut(a.node.idx()) else {
                continue;
            };
            let amount = n.amount_of(a);
            n.start(&a.cores, now, until, &amount);
            if let Some(h) = holder {
                n.add_holder_job(job, h, a.cores.len() as u32, until);
            }
            nodes.push((a.node, a.cores.clone(), amount));
        }
        self.track(job, nodes, until, throttle);
        if let Some(held) = self.held.get_mut(&job) {
            held.holder = holder;
        }
    }

    /// Lets guests use what a running job holds but does not use.
    pub fn lend(&mut self, job: JobId) {
        for (n, cores, _) in self.held.get(&job).iter().flat_map(|h| &h.nodes) {
            self.nodes[n.idx()].lend(cores);
        }
    }

    fn track(
        &mut self,
        job: JobId,
        nodes: Vec<(NodeIdx, BitSet, Vec<u32>)>,
        until: Time,
        throttle: Option<(JobId, u32)>,
    ) {
        if let Some((array, max)) = throttle {
            self.throttles.entry(array).or_insert((0, max)).0 += 1;
        }
        self.by_end.insert((until, job));
        self.held.insert(
            job,
            Held {
                until,
                nodes,
                throttle: throttle.map(|t| t.0),
                cores_released: false,
                holder: None,
            },
        );
    }

    /// Returns what a job holds on one node.
    pub fn free_node(&mut self, job: JobId, node: NodeIdx, now: Time) {
        if let Some(routes) = &mut self.routes {
            routes.release(job, node);
        }
        if self.free_guest(job, node) {
            if !self.guests.runs(job) {
                self.pool.free(job, now);
            }
            return;
        }
        let Some(held) = self.held.get_mut(&job) else {
            return;
        };
        if let Some(i) = held.nodes.iter().position(|(n, ..)| *n == node) {
            let (n, cores, amount) = held.nodes.swap_remove(i);
            let node_entry = &mut self.nodes[n.idx()];
            node_entry.free_node_with_released(
                &cores,
                now,
                held.until,
                &amount,
                held.cores_released,
            );
            if held.holder.is_some() {
                node_entry.remove_holder_job(job);
            }
            self.pass.valid = false;
        }
        if held.nodes.is_empty() {
            let (until, throttle) = (held.until, held.throttle);
            self.held.remove(&job);
            self.pool.free(job, now);
            self.by_end.remove(&(until, job));
            self.ledger.release(job);
            if let Some(t) = throttle.and_then(|a| self.throttles.get_mut(&a)) {
                t.0 = t.0.saturating_sub(1);
            }
        }
    }

    /// Changes when a running job is expected to end. For guests it only matters whether that
    /// is at once.
    pub fn set_end(&mut self, job: JobId, now: Time, until: Time) {
        // A stopped job has no end; its limits count what it had left.
        if until < Time::FAR {
            self.ledger.set_end(job, until);
        }
        if self.pool.set_end(job, now, until) {
            self.pass.valid = false;
        }
        let Some(held) = self.held.get_mut(&job) else {
            if until <= now + INSTANT {
                self.guest_leaves(job);
            }
            return;
        };
        let old = held.until;
        if old == until {
            return;
        }
        for (n, _, amount) in &held.nodes {
            let node = &mut self.nodes[n.idx()];
            node.adjust_end(now, old, until, amount, held.cores_released);
            if held.holder.is_some() {
                node.adjust_holder_job(job, until);
            }
            self.tops.lower(*n, node.top());
        }
        held.until = until;
        self.by_end.remove(&(old, job));
        self.by_end.insert((until, job));
        self.pass.valid = false;
    }

    // --- nodes ----------------------------------------------------------------------

    /// Marks a node as in or out of service.
    pub fn set_usable(&mut self, node: NodeIdx, usable: bool) {
        self.change_service(node, |n| n.usable = usable);
    }

    /// Says that a node which is out of service will be back any moment. Nothing starts there
    /// until then, but jobs are told that they wait for it as for a busy one.
    pub fn set_expected(&mut self, node: NodeIdx, expected: bool) {
        self.change_service(node, |n| n.expected = expected);
    }

    fn change_service(&mut self, node: NodeIdx, change: impl Fn(&mut Node)) {
        let Some(n) = self.nodes.get_mut(node.idx()) else {
            return;
        };
        let before = (n.usable, n.expected);
        change(n);
        if before == (n.usable, n.expected) {
            return;
        }
        self.pass.valid = false;
        self.nodes_state += 1;
        match (n.is_away(), self.away.binary_search(&node)) {
            (true, Err(at)) => self.away.insert(at, node),
            (false, Ok(at)) => _ = self.away.remove(at),
            _ => {}
        }
    }

    /// The nodes on which nothing can start because they are down, drained, not answering or no
    /// longer configured, in order.
    #[must_use]
    pub fn out_of_service(&self) -> &[NodeIdx] {
        &self.away
    }

    /// True if no node is out of service or kept for anybody.
    fn all_there(&self) -> bool {
        self.away.is_empty() && self.holders.is_empty()
    }

    /// The nodes that each job could use which waits because too many of them are out of service
    /// or kept for others, in order and once for each partition where that is so. Many of the
    /// lists are the same one.
    #[must_use]
    pub fn reaches(&self) -> Vec<(JobId, Arc<[NodeIdx]>)> {
        if self.all_there() {
            return Vec::new();
        }
        let queues = [&self.queue, self.guests.queue()];
        let waiting = queues.into_iter().flat_map(Queue::iter);
        let waiting = waiting.filter(|e| e.reason.is_for_absent_nodes());
        let reach = |e: &Entry| (e.job, self.shapes[e.shape as usize].reach());
        waiting.map(reach).collect()
    }

    /// Sets which cores of a node share a last-level cache. Only new placements are affected.
    pub fn set_caches(&mut self, node: NodeIdx, caches: Vec<BitSet>) {
        if let Some(n) = self.nodes.get_mut(node.idx()) {
            n.set_caches(caches);
        }
    }

    /// Sets where the devices of a node sit, by position. Only new placements are affected.
    pub fn set_spots(&mut self, node: NodeIdx, spots: Vec<Spot>) {
        if let Some(n) = self.nodes.get_mut(node.idx()) {
            n.set_spots(spots);
        }
    }

    /// Recheck pending specialization requests after changes in executable
    /// topology or enforcement. No ordinary request uses this cache entry.
    pub(crate) fn specialization_evidence(
        &mut self,
        node: NodeIdx,
        policy: Option<crate::specialization::Policy>,
    ) -> bool {
        let Some(n) = self.nodes.get_mut(node.idx()) else {
            return false;
        };
        if n.specialization.as_deref() == policy.as_ref() {
            return false;
        }
        n.specialization = policy.map(Box::new);
        if self.socket_requests {
            self.templates
                .retain(|res, _| res.specialization().is_none());
        }
        self.socket_requests
    }

    /// An unverified or changed package map never reuses a cached admission.
    pub(crate) fn socket_evidence(
        &mut self,
        node: NodeIdx,
        packages: Option<Vec<Option<u16>>>,
    ) -> bool {
        let Some(n) = self.nodes.get_mut(node.idx()) else {
            return false;
        };
        if n.packages == packages {
            return false;
        }
        n.packages = packages;
        if self.socket_requests {
            self.templates
                .retain(|res, _| res.socket_placement().is_none());
        }
        self.socket_requests
    }

    /// Says which devices of a node are slowed down. Others are preferred.
    pub fn set_slowed(&mut self, node: NodeIdx, slowed: Vec<bool>) {
        if let Some(n) = self.nodes.get_mut(node.idx()) {
            n.set_slowed(slowed);
        }
    }

    /// Measurements never enlarge a physical capacity, only veto packing
    /// on a busy card. Forget them on daemon loss and fresh registration.
    pub(crate) fn mps_sample(
        &mut self,
        node: NodeIdx,
        at: Time,
        sample: Option<&[Option<crate::msg::GpuState>]>,
    ) -> Option<Time> {
        let n = self.nodes.get_mut(node.idx())?;
        let arm = n.measured.is_none() && sample.is_some();
        let expires = at + Span(5001);
        n.measured = sample.map(|s| (expires, s.to_vec()));
        if self.queued() > 0 {
            self.reconsider();
        }
        arm.then_some(expires)
    }

    /// An append-only skyline need not advance while jobs are idle. Use a
    /// real controller wakeup to age samples even during such intervals.
    pub(crate) fn expire_mps(&mut self, node: NodeIdx, now: Time) -> Option<Time> {
        let n = self.nodes.get_mut(node.idx())?;
        let expires = n.measured.as_ref()?.0;
        if now < expires {
            return Some(expires);
        }
        n.measured = None;
        if self.queued() > 0 {
            self.reconsider();
        }
        None
    }

    /// True if a waiting job is planned to use the node.
    #[must_use]
    pub fn is_planned(&self, node: NodeIdx) -> bool {
        self.nodes.get(node.idx()).is_some_and(Node::has_plan)
    }

    /// Free cores, free memory in MB, and the free units of every other dimension.
    #[must_use]
    pub fn free_now(&self, node: NodeIdx) -> Option<&[u32]> {
        self.nodes.get(node.idx()).map(|n| n.base.current())
    }
}

#[cfg(test)]
mod tests;
