//! What the scheduler knows about one node: its size, its live free resources and
//! its skyline.

mod beside;
mod sockets;

use crate::bits::BitSet;
use crate::cluster::{NodeConfig, SelectBy};
use crate::ids::GresIdx;
use crate::job::{CountAlloc, DeviceAlloc, NodeAlloc};
use crate::reserve::{Period, Stay};
use crate::sched::locality::{Choice, Quality, Spot};
use crate::sched::openings;
use crate::sched::shape::{Shape, ShapeGres, ShapeMem};
use crate::sched::skyline::Skyline;
use crate::sched::tops::Top;
use crate::spec::Per;
use crate::time::{Span, Time};
use beside::Company;

/// Dimension of cores in every resource vector.
pub(super) const CORES: usize = 0;
/// Dimension of memory, in MB.
pub(super) const MEM: usize = 1;

/// A counted resource of a node.
#[derive(Clone, Debug)]
struct CountDim {
    kind: GresIdx,
    model: Option<String>,
}

/// A device of a node.
#[derive(Clone, Debug)]
struct DeviceDim {
    kind: GresIdx,
    model: Option<String>,
    units: u32,
    shared_as: Option<GresIdx>,
}

/// Guests are not put where an owner is planned to start this soon.
pub(super) const GUEST_STAY: Span = Span::from_secs(60);

/// What counts as free on a node, and for whom.
#[derive(Clone, Copy, Debug)]
pub(super) enum View {
    /// For an owner, from one instant to another: what no owner holds or is planned to get.
    Owner(Time, Time),
    /// The same, if it can start at once in spite of the guests that are there. What they hold
    /// matters only at the start, since they leave when anybody needs it later.
    Beside(Time, Time),
    /// The same, if it can start as soon as those guests are gone that were told to leave.
    Soon(Time, Time),
    /// For a guest, now.
    Guest(Time),
}

/// What a job would take on one node.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Demand {
    /// Exact application processors and separate job charge of an override.
    pub(super) specialization: Option<(BitSet, u32)>,
    /// Concrete grant for a socket-aware owner.
    pub(super) placed: Option<BitSet>,
    /// Tasks placed on the node.
    pub(super) tasks: u32,
    /// Amount in each dimension.
    pub(super) amount: Vec<u32>,
    /// Portion of this grant supplied by an external memory attachment.
    pub(super) extra_mib: u32,
    /// Devices behind the device dimensions.
    pub(super) devices: Vec<DeviceAlloc>,
    /// Counted resources behind their dimensions.
    pub(super) counts: Vec<CountAlloc>,
    /// How many of the cores for a guest are those of an owner.
    pub(super) borrowed: u32,
}

/// Rarely populated per-node scheduling fields kept out of [`Node`] so ordinary nodes stay
/// compact and skip them with a single `extras.is_none()` check. Always canonical:
/// [`Node::set_extras`] stores `None` whenever all fields are empty.
#[derive(Clone, Debug, Default)]
pub(super) struct NodeExtras {
    /// Sparse scheduler positions after the permanent site reservation.
    pub(super) ordinary: Option<BitSet>,
    /// Where the devices sit, once the node has said so.
    pub(super) spots: Vec<Spot>,
    /// Devices that are slowed down at the moment.
    pub(super) slowed: Vec<bool>,
    pub(super) pressure: Option<Box<[Option<crate::pairing::Load>]>>,
}

impl NodeExtras {
    /// True if every field is absent or empty.
    pub(super) fn is_empty(&self) -> bool {
        let Self {
            ordinary,
            spots,
            slowed,
            pressure,
        } = self;
        ordinary.is_none() && spots.is_empty() && slowed.is_empty() && pressure.is_none()
    }
}

/// Scheduling state of one node.
// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal flags (usable, expected, planned)
#[derive(Clone, Debug)]
pub(super) struct Node {
    /// The same configured fields seen by a placement filter.
    pub(super) profile: crate::plugin::Profile,
    /// Capacity in each dimension: cores, memory, counted resources, devices.
    pub(super) capacity: Vec<u32>,
    /// Hardware threads that come with each allocated core.
    pub(super) threads: u32,
    /// Configured topology, including physical threads under CPU selection.
    pub(super) configured: crate::spec::NodeMinimum,
    /// Verified physical package per configured device. A missing map
    /// disallows all socket placement, a missing entry disallows that GPU.
    pub(super) packages: Option<Vec<Option<u16>>>,
    /// An enabled, verified site policy. Absent until registration.
    pub(super) specialization: Option<Box<crate::specialization::Policy>>,
    pub(super) weight: u32,
    /// In service and responding.
    pub(super) usable: bool,
    /// It will be so again any moment, as far as anybody knows.
    pub(super) expected: bool,
    /// What `--constraint` chooses by.
    pub(super) features: Vec<String>,
    counts: Vec<CountDim>,
    devices: Vec<DeviceDim>,
    /// Cores that share a last-level cache.
    caches: Vec<BitSet>,
    /// Latest per-device snapshot, only for opt-in MPS placement.
    pub(super) measured: Option<(Time, Vec<Option<crate::msg::GpuState>>)>,
    /// Cores not held by any owner right now.
    pub(super) free_cores: BitSet,
    /// Running jobs only, each until its time limit.
    pub(super) base: Skyline,
    /// Running jobs plus this pass's plans. Only meaningful if `planned`.
    plan: Skyline,
    planned: bool,
    /// Count of suspended owners currently holding non-CPU resources here with cores released.
    pub(super) released_owners: u32,
    company: Company,
    /// When the node is kept for a reservation, and for which.
    pub(super) kept: Vec<(u16, Period)>,
    /// Rarely set optional metadata, absent altogether on ordinary nodes.
    pub(super) extras: Option<Box<NodeExtras>>,
}

/// Maps a resource name to its stable index.
pub(super) type GresLookup<'a> = &'a dyn Fn(&str) -> Option<GresIdx>;

impl Node {
    pub(super) fn new(
        cfg: &NodeConfig,
        select: SelectBy,
        caches: &[BitSet],
        gres: GresLookup<'_>,
        now: Time,
    ) -> Self {
        let threads = match select {
            SelectBy::Core => u32::from(cfg.threads_per_core.max(1)),
            SelectBy::Cpu => 1,
        };
        let ordinary = (!cfg.specialized.is_empty()).then(|| {
            crate::specialization::Policy {
                geometry: [cfg.sockets, cfg.cores_per_socket, cfg.threads_per_core],
                site: cfg.specialized.clone(),
                allow: false,
                first: false,
            }
            .available(select)
            .unwrap_or_default()
        });
        let cores = cfg.usable_cpus() / threads;
        let mut capacity = vec![cores, u32::try_from(cfg.mem_mb).unwrap_or(u32::MAX)];
        let mut counts = Vec::new();
        for c in &cfg.counts {
            if let Some(kind) = gres(&c.kind) {
                counts.push(CountDim {
                    kind,
                    model: c.model.clone(),
                });
                capacity.push(c.count);
            }
        }
        let mut devices = Vec::new();
        for d in &cfg.devices {
            if let Some(kind) = gres(&d.kind) {
                devices.push(DeviceDim {
                    kind,
                    model: d.model.clone(),
                    units: d.units.max(1),
                    shared_as: d.shared_as.as_deref().and_then(gres),
                });
                capacity.push(d.units.max(1));
            }
        }
        let extras = ordinary.clone().map(|ordinary| {
            Box::new(NodeExtras {
                ordinary: Some(ordinary),
                ..NodeExtras::default()
            })
        });
        Self {
            profile: crate::plugin::Profile::of(cfg),
            packages: None,
            specialization: None,
            threads,
            configured: crate::spec::NodeMinimum {
                sockets: cfg.sockets,
                cores: cfg.cores_per_socket,
                threads: cfg.threads_per_core,
                tmp_mb: cfg.tmp_mb,
            },
            weight: cfg.weight,
            usable: false,
            expected: false,
            features: cfg.features.clone(),
            counts,
            devices,
            caches: caches.to_vec(),
            measured: None,
            free_cores: ordinary.unwrap_or_else(|| BitSet::first(cores as usize)),
            base: Skyline::new(now, &capacity),
            plan: Skyline::default(),
            planned: false,
            released_owners: 0,
            company: Company::nobody(capacity.len()),
            capacity,
            kept: Vec::new(),
            extras,
        }
    }

    /// Changes rarely set optional fields while keeping `extras` canonical (`None` if empty).
    pub(super) fn set_extras(&mut self, change: impl FnOnce(&mut NodeExtras)) {
        let mut extras = self.extras.take().unwrap_or_default();
        change(&mut extras);
        if !extras.is_empty() {
            self.extras = Some(extras);
        }
    }

    pub(super) fn ordinary(&self) -> Option<&BitSet> {
        self.extras.as_deref()?.ordinary.as_ref()
    }

    /// True if jobs have to do without it until somebody looks after it.
    pub(super) const fn is_away(&self) -> bool {
        !self.usable && !self.expected
    }

    /// Until when it is there for jobs without a reservation that start now.
    pub(super) fn open_until(&self, now: Time) -> Time {
        if self.is_away() {
            return openings::NEVER;
        }
        let next = self.kept.iter().filter_map(|k| k.1.next(now));
        next.map(|(from, _)| from).min().unwrap_or(Time::FAR)
    }

    /// The earliest start, not before `at`, from which on reservations leave the node to a
    /// shape for as long as it stays.
    fn opening(&self, holder: Option<u16>, stay: Stay, at: Time) -> Option<Time> {
        // A run in a reservation of licences alone may be on a node that nothing keeps, but it
        // is bound to its time all the same.
        if self.kept.is_empty() && stay.within.is_none() {
            return Some(at);
        }
        let others = self.kept.iter().filter(|k| Some(k.0) != holder);
        stay.opening(others.map(|k| &k.1), at)
    }

    /// True if reservations leave the node to such a shape if it starts now.
    pub(super) fn is_open(&self, holder: Option<u16>, stay: Stay, now: Time) -> bool {
        self.opening(holder, stay, now) == Some(now)
    }

    /// The earliest start, not before `from`, at which so many tasks fit for as long as the
    /// shape stays. `low` receives what is free then.
    pub(super) fn earliest(
        &self,
        shape: &Shape,
        tasks: u32,
        from: Time,
        low: &mut Vec<u32>,
    ) -> Option<Time> {
        if shape.socket.is_some() && self.has_guests() {
            return None;
        }
        low.resize(self.capacity.len(), 0);
        let fits = |free: &[u32]| self.fits(shape, tasks, free);
        let until = |at| shape.stay.until(at);
        let holder = shape.holder();
        let mut at = from;
        loop {
            at = self.sky().earliest_until(at, until, low, fits)?;
            let open = self.opening(holder, shape.stay, at)?;
            if open == at {
                return Some(at);
            }
            at = open;
        }
    }

    /// Writes to `low` what a job of this shape may use in each dimension. Returns how many of
    /// those cores nobody holds, or nothing if the node is out of the question.
    pub(super) fn room(&self, shape: &Shape, view: View, low: &mut Vec<u32>) -> Option<u32> {
        if !self.usable
            || shape.socket.is_some() && self.has_guests()
            || matches!(view, View::Guest(_)) && self.released_owners > 0
            || shape.exclusive && self.released_owners > 0
        {
            return None;
        }
        let (from, until) = match view {
            View::Owner(a, b) | View::Beside(a, b) | View::Soon(a, b) => (a, b),
            View::Guest(now) => (now, now + GUEST_STAY),
        };
        let stay = Stay {
            limit: until - from,
            ..shape.stay
        };
        if !self.is_open(shape.holder(), stay, from) {
            return None;
        }
        low.resize(self.capacity.len(), 0);
        self.sky().window_min(from, until, low);
        match view {
            View::Owner(..) => {}
            View::Beside(..) | View::Soon(..) => self.make_way(shape, view, low),
            View::Guest(_) => return Some(self.room_for_guest(shape, low)),
        }
        Some(low[CORES])
    }

    /// What is free now for a job that is no guest, plans aside.
    pub(super) fn top(&self) -> Top {
        if !self.usable {
            return Top::default();
        }
        let free = self.base.current();
        let (counts, devices) = free[2..].split_at(self.counts.len());
        let untouched = devices.iter().zip(&self.devices);
        let untouched = untouched.filter(|(free, d)| **free >= d.units).count() as u32;
        Top {
            cores: free[CORES],
            mem: free[MEM],
            // GPUs without device files are counted.
            devices: counts
                .iter()
                .fold(untouched, |sum, c| sum.saturating_add(*c)),
            whole: free[CORES] == self.capacity[CORES] && self.released_owners == 0,
            next: self
                .base
                .next_change(self.base.origin())
                .unwrap_or(Time::FAR),
        }
    }

    pub(super) fn set_caches(&mut self, caches: Vec<BitSet>) {
        self.caches = caches;
    }

    pub(super) fn set_spots(&mut self, spots: Vec<Spot>) {
        if spots.is_empty() && self.extras.is_none() {
            return;
        }
        self.set_extras(|e| e.spots = spots);
    }

    pub(super) fn set_slowed(&mut self, slowed: Vec<bool>) {
        let slowed = if slowed.contains(&true) {
            slowed
        } else {
            Vec::new()
        };
        if slowed.is_empty() && self.extras.is_none() {
            return;
        }
        self.set_extras(|e| e.slowed = slowed);
    }

    fn shared_score(&self, load: crate::pairing::Load, index: usize) -> (bool, u32) {
        let (live, slowed) = match self.extras.as_deref() {
            None => (None, false),
            Some(extras) => (
                extras
                    .pressure
                    .as_ref()
                    .and_then(|p| p.get(index))
                    .copied()
                    .flatten(),
                extras.slowed.get(index).copied().unwrap_or(false),
            ),
        };
        (slowed, load.interference(live))
    }

    /// Only shares that really fit can influence a node's score.
    pub(super) fn interference(&self, shape: &Shape, low: &[u32]) -> u32 {
        let Some(load) = shape.pairing else { return 0 };
        shape
            .gres
            .iter()
            .filter_map(|g| {
                let count = per_node(g.count, g.per, shape.tasks);
                self.matching_devices(g.kind, g.model.as_deref(), true)
                    .filter(|(_, dim, _)| low[*dim] >= count)
                    .map(|(i, _, _)| self.shared_score(load, i))
                    .min()
                    .map(|p| p.1)
            })
            .max()
            .unwrap_or(0)
    }

    /// True if this many tasks could not avoid a device that is slowed down.
    pub(super) fn is_hot(&self, shape: &Shape, tasks: u32, low: &[u32]) -> bool {
        let Some(extras) = self.extras.as_deref() else {
            return false;
        };
        let slowed = &extras.slowed;
        slowed.contains(&true)
            && shape.gres.iter().any(|g| {
                let count = per_node(g.count, g.per, tasks);
                if let Some((kind, percent, _, _)) = g.mps {
                    return !self.matching_devices(kind, g.model.as_deref(), true).any(
                        |(i, dim, units)| {
                            units == 100
                                && low[dim] >= percent
                                && !slowed.get(i).is_some_and(|s| *s)
                        },
                    );
                }
                let shared = self.matching_devices(g.kind, None, true).next().is_some();
                let devices = self.matching_devices(g.kind, g.model.as_deref(), shared);
                let cool = devices.filter(|(i, dim, units)| {
                    let wanted = if shared { count } else { *units };
                    low[*dim] >= wanted && !slowed.get(*i).is_some_and(|s| *s)
                });
                let needed = if shared { count.min(1) } else { count };
                !self.is_counted(g.kind) && cool.count() < needed as usize
            })
    }

    /// True if this pass planned a job here.
    pub(super) const fn has_plan(&self) -> bool {
        self.planned
    }

    /// The skyline to schedule against: with this pass's plans if there are any here.
    pub(super) fn sky(&self) -> &Skyline {
        if self.planned { &self.plan } else { &self.base }
    }

    /// Forgets this pass's plans.
    pub(super) fn reset_plan(&mut self, now: Time) {
        self.planned = false;
        self.base.advance(now);
    }

    /// Reserves resources for a job that will start later.
    pub(super) fn reserve(&mut self, from: Time, until: Time, amount: &[u32]) {
        if !self.planned {
            self.plan.copy_from(&self.base);
            self.planned = true;
        }
        self.plan.take(from, until, amount);
    }

    /// Takes resources for a job that runs now.
    pub(super) fn start(&mut self, cores: &BitSet, now: Time, until: Time, amount: &[u32]) {
        self.free_cores.subtract(cores);
        // So that the first segment says what is free now.
        self.base.advance(now);
        self.base.take(now, until, amount);
        if self.planned {
            self.plan.take(now, until, amount);
        }
    }

    /// Returns resources a job held until `until`. Plans must be reset afterwards.
    pub(super) fn end(&mut self, cores: &BitSet, now: Time, until: Time, amount: &[u32]) {
        self.free_cores.union_with(cores);
        self.lend_no_more(cores);
        self.base.give(now, until, amount);
    }

    /// True if at least one suspended owner holds non-CPU resources here with cores released.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn has_released_owners(&self) -> bool {
        self.released_owners > 0
    }

    /// Takes non-CPU resources (`MEM`, counts, devices) for a suspended owner whose cores
    /// are already released, leaving `free_cores` untouched and blocking exclusive/full-node
    /// placement until the owner resumes or exits.
    pub(crate) fn hold_cpu_released(&mut self, now: Time, until: Time, amount: &[u32]) {
        let rest = zero_cores(amount);
        self.released_owners = self.released_owners.saturating_add(1);
        self.base.advance(now);
        self.base.take(now, until, &rest);
        if self.planned {
            self.plan.take(now, until, &rest);
        }
    }

    /// Releases only the CPU cores of a running owner for policy or gang suspension while
    /// keeping its memory, counted resources, and devices deducted in `base`.
    pub(crate) fn release_cores_for_suspend(
        &mut self,
        cores: &BitSet,
        now: Time,
        until: Time,
        amount: &[u32],
    ) {
        debug_assert_eq!(amount[CORES], cores.len() as u32);
        let slice = only_cores(amount, self.capacity.len());
        self.free_cores.union_with(cores);
        self.lend_no_more(cores);
        self.released_owners = self.released_owners.saturating_add(1);
        self.base.advance(now);
        self.base.give(now, until, &slice);
        self.planned = false;
    }

    /// True if every core in `cores` is currently unoccupied by both owners and guests.
    #[must_use]
    pub(crate) fn cores_free_for_resume(&self, cores: &BitSet) -> bool {
        cores.common(&self.free_cores) == cores.len()
            && !self.guests_on(cores)
            && self.base.current()[CORES] >= cores.len() as u32
    }

    /// Reclaims the original cores of a CPU-released suspended owner if every one of them
    /// is currently free, leaving non-CPU reservations untouched.
    pub(crate) fn reclaim_cores_for_resume(
        &mut self,
        cores: &BitSet,
        now: Time,
        until: Time,
        amount: &[u32],
    ) -> bool {
        if until <= now || amount[CORES] != cores.len() as u32 || !self.cores_free_for_resume(cores)
        {
            return false;
        }
        let slice = only_cores(amount, self.capacity.len());
        self.free_cores.subtract(cores);
        self.released_owners = self.released_owners.saturating_sub(1);
        self.base.advance(now);
        self.base.take(now, until, &slice);
        self.planned = false;
        true
    }

    /// Returns what a job holds on this node, skipping `CORES` when they were already
    /// released by CPU-only suspension so cores are never double-freed.
    pub(crate) fn free_node_with_released(
        &mut self,
        cores: &BitSet,
        now: Time,
        until: Time,
        amount: &[u32],
        cores_released: bool,
    ) {
        if cores_released {
            self.released_owners = self.released_owners.saturating_sub(1);
            let rest = zero_cores(amount);
            self.base.give(now, until, &rest);
            self.planned = false;
        } else {
            self.end(cores, now, until, amount);
        }
    }

    /// Adjusts `base` when a held job's expected end moves from `old` to `until`,
    /// zeroing `CORES` while the job's cores are released.
    pub(crate) fn adjust_end(
        &mut self,
        now: Time,
        old: Time,
        until: Time,
        amount: &[u32],
        cores_released: bool,
    ) {
        let rest;
        let slice = if cores_released {
            rest = zero_cores(amount);
            rest.as_slice()
        } else {
            amount
        };
        if until > old {
            self.base.take(old.max(now), until, slice);
        } else {
            self.base.give(until.max(now), old, slice);
        }
    }

    fn cores_for(&self, shape: &Shape, tasks: u32) -> u32 {
        if shape.extras.is_none() && self.extras.is_none() {
            let cpus = tasks.saturating_mul(shape.cpus_per_task);
            let needed = if shape.one_thread {
                cpus
            } else if shape.layout.core_per_task {
                tasks.saturating_mul(shape.cpus_per_task.div_ceil(self.threads))
            } else if self.threads == 0 {
                u32::MAX
            } else {
                cpus.div_ceil(self.threads)
            };
            // Nobody is without a core, so whoever gets them all has the devices alone too.
            let least = if shape.exclusive {
                self.capacity[CORES]
            } else {
                1
            };
            return needed.max(least);
        }
        let (spec, cpus_per_gpu, min_cpus) = match shape.extras.as_deref() {
            None => (false, 0, 0),
            Some(e) => (e.specialization.is_some(), e.cpus_per_gpu, e.min_cpus),
        };
        if spec {
            // The whole schedulable pool is held even if the application
            // can use only part of it, or reclaims some site-reserved cores.
            return self.capacity[CORES];
        }
        let gpu_cpus = if cpus_per_gpu == 0 {
            0
        } else {
            cpus_per_gpu.saturating_mul(gpus_on_node(shape, tasks))
        };
        let needed = if !shape.one_thread && shape.layout.core_per_task {
            tasks
                .saturating_mul(shape.cpus_per_task.div_ceil(self.threads))
                .max(gpu_cpus.max(min_cpus).div_ceil(self.threads))
        } else {
            super::processor_cores(
                tasks.saturating_mul(shape.cpus_per_task),
                gpu_cpus,
                min_cpus,
                if shape.one_thread { 1 } else { self.threads },
            )
            .unwrap_or(u32::MAX)
        };
        // Nobody is without a core, so whoever gets them all has the devices alone too.
        let least = if shape.exclusive {
            self.capacity[CORES]
        } else {
            1
        };
        needed.max(least)
    }

    /// True if the node could serve the shape if it were empty: with all of its tasks if the
    /// shape needs one node, otherwise with at least one task.
    pub(super) fn could_hold(&self, shape: &Shape) -> bool {
        let tasks = if shape.is_single_node() {
            shape.tasks
        } else {
            1
        };
        self.fits(shape, tasks, &self.capacity)
    }

    /// True if one of these resources is a share of a device here and the other the device.
    pub(super) fn is_shared_as(&self, a: GresIdx, b: GresIdx) -> bool {
        self.devices.iter().any(|d| {
            (d.kind == a && d.shared_as == Some(b)) || (d.kind == b && d.shared_as == Some(a))
        })
    }

    /// True if `tasks` tasks of `shape` fit into `low`. Monotone in `low` and antitone in
    /// `tasks`.
    pub(super) fn fits(&self, shape: &Shape, tasks: u32, low: &[u32]) -> bool {
        let (specialization, attached, cpus_per_gpu, min_cpus) = match shape.extras.as_deref() {
            None => (None, 0, 0, 0),
            Some(e) => (
                e.specialization,
                e.memory.map_or(0, |m| m.each),
                e.cpus_per_gpu,
                e.min_cpus,
            ),
        };
        if let Some(request) = specialization {
            let Some(policy) = &self.specialization else {
                return false;
            };
            if !shape.exclusive
                || low[CORES] < self.capacity[CORES]
                || !policy.fits(
                    request,
                    tasks,
                    shape.cpus_per_task,
                    min_cpus.max(cpus_per_gpu.saturating_mul(gpus_on_node(shape, tasks))),
                    shape.one_thread,
                    shape.layout.core_per_task,
                )
            {
                return false;
            }
        }
        let cores = if shape.socket.is_some() {
            let Some(grant) = self.socket_grant(shape, tasks, low) else {
                return false;
            };
            grant.cores.len() as u32
        } else {
            self.cores_for(shape, tasks)
        };
        if low[CORES] < cores {
            return false;
        }
        let mem = self.mem_for(shape, tasks, cores, attached);
        if low[MEM] < mem.min(self.capacity[MEM])
            || mem > self.capacity[MEM].saturating_add(attached)
            || mem > shape.mem_most
        {
            return false;
        }
        shape.gres.iter().all(|g| {
            let count = per_node(g.count, g.per, tasks);
            if count == 0 {
                true
            } else if let Some((kind, percent, memory, busy)) = g.mps {
                count == 1
                    && self.matching_devices(kind, g.model.as_deref(), true).any(
                        |(i, dim, units)| {
                            self.devices[i].kind == g.kind
                                && units == 100
                                && low[dim] >= percent
                                && self.has_headroom(i, low[dim], memory, busy)
                        },
                    )
            } else if self.is_counted(g.kind) {
                let free = self.matching_counts(g.kind, g.model.as_deref());
                free.map(|(_, dim)| u64::from(low[dim])).sum::<u64>() >= u64::from(count)
            } else {
                self.devices_fit(g, count, low)
            }
        })
    }

    /// Empty-device feasibility is static. Co-locating on a partly used
    /// device needs evidence in the current generation as well as the
    /// broker's stricter, transactional check at actual launch.
    fn has_headroom(&self, index: usize, available: u32, mb: u64, busy: u8) -> bool {
        if available == 100 {
            return true;
        }
        let Some((_, devices)) = &self.measured else {
            return false;
        };
        let Some(Some(gpu)) = devices.get(index) else {
            return false;
        };
        !gpu.slowed
            && gpu.mem_mb.saturating_sub(gpu.used_mb) >= mb
            && u16::from(gpu.owners) + u16::from(gpu.guests) <= u16::from(busy)
    }

    fn mem_for(&self, shape: &Shape, tasks: u32, cores: u32, attached: u32) -> u32 {
        match shape.mem {
            ShapeMem::None => 0,
            ShapeMem::PerNode(m) => m,
            ShapeMem::PerCpu(m) => m.saturating_mul(cores.saturating_mul(self.threads)),
            ShapeMem::PerGpu(m) => m.saturating_mul(gpus_on_node(shape, tasks)),
            ShapeMem::Whole => self.capacity[MEM]
                .saturating_add(attached)
                .min(shape.mem_most),
        }
    }

    fn is_counted(&self, kind: GresIdx) -> bool {
        self.counts.iter().any(|c| c.kind == kind)
    }

    /// Counted resources that can serve a request, as (position, dimension). Without a model
    /// it is served from all of them together.
    fn matching_counts<'a>(
        &'a self,
        kind: GresIdx,
        model: Option<&'a str>,
    ) -> impl Iterator<Item = (usize, usize)> + 'a {
        let right =
            move |c: &CountDim| c.kind == kind && (model.is_none() || c.model.as_deref() == model);
        let counts = self.counts.iter().enumerate();
        counts.filter_map(move |(i, c)| right(c).then_some((i, 2 + i)))
    }

    /// Devices that can serve a request, as (position, dimension, units).
    fn matching_devices<'a>(
        &'a self,
        kind: GresIdx,
        model: Option<&'a str>,
        shared: bool,
    ) -> impl Iterator<Item = (usize, usize, u32)> + 'a {
        let first = 2 + self.counts.len();
        self.devices.iter().enumerate().filter_map(move |(i, d)| {
            let right_kind = if shared {
                d.shared_as == Some(kind)
            } else {
                d.kind == kind
            };
            let right_model = model.is_none() || d.model.as_deref() == model;
            (right_kind && right_model).then_some((i, first + i, d.units))
        })
    }

    fn devices_fit(&self, g: &ShapeGres, count: u32, low: &[u32]) -> bool {
        if self.matching_devices(g.kind, None, true).next().is_some() {
            // A share: all of it on one device.
            self.matching_devices(g.kind, g.model.as_deref(), true)
                .any(|(_, dim, _)| low[dim] >= count)
        } else {
            let free = self
                .matching_devices(g.kind, g.model.as_deref(), false)
                .filter(|(_, dim, units)| low[*dim] == *units)
                .count();
            free >= count as usize
        }
    }

    /// The most tasks of `shape`, up to `limit`, that fit into `low`.
    pub(super) fn max_tasks(&self, shape: &Shape, limit: u32, low: &[u32]) -> u32 {
        if limit == 0 || !self.fits(shape, 1, low) {
            return 0;
        }
        if limit == 1 {
            return 1;
        }
        // With fixed memory and no devices, additional tasks consume only
        // processor slots. Use the same rounding as cores_for. Fall through
        // to the general search at the saturation boundary.
        if shape.gres.is_empty()
            && shape.socket.is_none()
            && shape
                .extras
                .as_deref()
                .is_none_or(|e| e.specialization.is_none() && e.cpus_per_gpu == 0)
            && !matches!(shape.mem, ShapeMem::PerCpu(_) | ShapeMem::PerGpu(_))
        {
            let cores = low[CORES];
            let cpus = shape.cpus_per_task;
            let (slots, per) = if shape.one_thread {
                (cores, cpus)
            } else if shape.layout.core_per_task {
                (cores, cpus.div_ceil(self.threads))
            } else {
                (cores.saturating_mul(self.threads), cpus)
            };
            if slots < u32::MAX && per > 0 {
                return limit.min(slots / per);
            }
        }
        if self.fits(shape, limit, low) {
            return limit;
        }
        let (mut good, mut bad) = (1, limit);
        while bad - good > 1 {
            let mid = good + (bad - good) / 2;
            if self.fits(shape, mid, low) {
                good = mid;
            } else {
                bad = mid;
            }
        }
        good
    }

    pub(super) fn has_routes(&self) -> bool {
        let Some(extras) = self.extras.as_deref() else {
            return false;
        };
        extras
            .spots
            .iter()
            .any(|s| s.hca.is_some() || s.routes.iter().any(|r| r.known()))
    }

    /// Compare actual eligible device sets. If the final task count changes
    /// after a multi-node deal, demand is recomputed for that allocation.
    pub(super) fn device_quality(
        &self,
        shape: &Shape,
        tasks: u32,
        low: &[u32],
        own: u32,
    ) -> Quality {
        let demand = self.demand(shape, tasks, low, own);
        let chosen: Vec<_> = demand
            .devices
            .iter()
            .filter(|d| shape.gres.iter().any(|g| g.is_gpu && g.kind == d.kind))
            .map(|d| usize::from(d.device))
            .collect();
        let (spots, slowed) = self.extras.as_deref().map_or((&[][..], &[][..]), |e| {
            (e.spots.as_slice(), e.slowed.as_slice())
        });
        let choice = Choice {
            spots,
            slowed,
            free_cores: &self.free_cores,
            cores: demand.amount[CORES],
        };
        choice.badness(&chosen, &[])
    }

    /// What `tasks` tasks take, given that they fit into `low`, where `own` cores are nobody's.
    pub(super) fn demand(&self, shape: &Shape, tasks: u32, low: &[u32], own: u32) -> Demand {
        let (specialization, attached) = match shape.extras.as_deref() {
            None => (None, 0),
            Some(e) => (e.specialization, e.memory.map_or(0, |m| m.each)),
        };
        let socket = shape
            .socket
            .and_then(|_| self.socket_grant(shape, tasks, low));
        debug_assert!(shape.socket.is_none() || socket.is_some());
        let cores = socket
            .as_ref()
            .map_or_else(|| self.cores_for(shape, tasks), |s| s.cores.len() as u32);
        let mut amount = vec![0; self.capacity.len()];
        amount[CORES] = cores;
        let mem = self.mem_for(shape, tasks, cores, attached);
        amount[MEM] = mem.min(self.capacity[MEM]);
        let mut devices = Vec::new();
        let mut counts = Vec::new();
        let (spots, slowed) = self.extras.as_deref().map_or((&[][..], &[][..]), |e| {
            (e.spots.as_slice(), e.slowed.as_slice())
        });
        let choice = Choice {
            spots,
            slowed,
            free_cores: &self.free_cores,
            cores,
        };
        if shape.exclusive {
            for (i, d) in self.devices.iter().enumerate() {
                amount[2 + self.counts.len() + i] = d.units;
                devices.push(DeviceAlloc {
                    kind: d.kind,
                    device: i as u16,
                    units: d.units,
                });
            }
        }
        if let Some(grant) = &socket
            && !shape.exclusive
        {
            for &i in &grant.devices {
                let d = &self.devices[i];
                amount[2 + self.counts.len() + i] = d.units;
                devices.push(DeviceAlloc {
                    kind: d.kind,
                    device: i as u16,
                    units: d.units,
                });
            }
        }
        for g in &shape.gres {
            if g.is_gpu && shape.socket.is_some_and(|s| s.gpu_sockets != 0) {
                continue;
            }
            let count = per_node(g.count, g.per, tasks);
            let model = g.model.as_deref();
            if count == 0 {
                continue;
            }
            if let Some((kind, percent, memory, busy)) = g.mps {
                let best = self
                    .matching_devices(kind, model, true)
                    .filter(|&(i, dim, units)| {
                        self.devices[i].kind == g.kind
                            && units == 100
                            && low[dim] >= percent
                            && self.has_headroom(i, low[dim], memory, busy)
                    })
                    .min_by_key(|(i, dim, _)| {
                        (
                            slowed.get(*i).copied().unwrap_or(false),
                            low[*dim],
                            choice.badness(&[*i], &[]),
                        )
                    });
                if let Some((i, dim, _)) = best {
                    amount[dim] = percent;
                    devices.push(DeviceAlloc {
                        kind: g.kind,
                        device: i as u16,
                        units: percent,
                    });
                }
            } else if self.is_counted(g.kind) {
                let mut left = count;
                for (i, dim) in self.matching_counts(g.kind, model) {
                    let units = left.min(low[dim]);
                    if units > 0 {
                        left -= units;
                        amount[dim] = units;
                        counts.push(CountAlloc {
                            kind: g.kind,
                            item: i as u16,
                            units,
                        });
                    }
                }
            } else if shape.exclusive {
                // Covered above.
            } else if self.matching_devices(g.kind, None, true).next().is_some() {
                // The device with the least room that is still enough, to keep others whole.
                let best = self
                    .matching_devices(g.kind, model, true)
                    .filter(|(_, dim, _)| low[*dim] >= count)
                    .min_by_key(|(i, dim, _)| {
                        let overlap = shape.pairing.map(|load| self.shared_score(load, *i));
                        (overlap, low[*dim], choice.badness(&[*i], &[]))
                    });
                if let Some((i, dim, _)) = best {
                    amount[dim] = count;
                    devices.push(DeviceAlloc {
                        kind: g.kind,
                        device: i as u16,
                        units: count,
                    });
                }
            } else {
                let free: Vec<usize> = self
                    .matching_devices(g.kind, model, false)
                    .filter(|(_, dim, units)| low[*dim] == *units)
                    .map(|(i, ..)| i)
                    .collect();
                for i in choice.pick(&free, count as usize) {
                    let units = self.devices[i].units;
                    amount[2 + self.counts.len() + i] = units;
                    devices.push(DeviceAlloc {
                        kind: g.kind,
                        device: i as u16,
                        units,
                    });
                }
            }
        }
        Demand {
            specialization: specialization.and_then(|s| self.specialization.as_ref()?.grant(s)),
            placed: socket.map(|grant| grant.cores),
            extra_mib: mem.saturating_sub(self.capacity[MEM]),
            tasks,
            amount,
            devices,
            counts,
            borrowed: self.borrowed(shape, tasks, own),
        }
    }

    /// What a job that already holds `alloc` takes in each dimension.
    pub(super) fn amount_of(&self, alloc: &NodeAlloc) -> Vec<u32> {
        let mut amount = vec![0; self.capacity.len()];
        amount[CORES] = alloc.cores.len() as u32;
        amount[MEM] = u32::try_from(alloc.mem_mb)
            .unwrap_or(u32::MAX)
            .min(self.capacity[MEM]);
        let counts = alloc
            .counts
            .iter()
            .map(|c| (2 + usize::from(c.item), c.units));
        let first = 2 + self.counts.len();
        let devices = alloc.devices.iter();
        let devices = devices.map(|d| (first + usize::from(d.device), d.units));
        for (dim, units) in counts.chain(devices) {
            if let Some(a) = amount.get_mut(dim) {
                *a += units;
            }
        }
        amount
    }

    /// Cores next to these devices.
    fn next_to(&self, devices: &[DeviceAlloc]) -> (BitSet, BitSet) {
        let Some(extras) = self.extras.as_deref() else {
            return (BitSet::new(), BitSet::new());
        };
        if extras.spots.is_empty() {
            return (BitSet::new(), BitSet::new());
        }
        let mut near = BitSet::new();
        let mut joint = BitSet::new();
        for d in devices {
            if let Some(spot) = extras.spots.get(usize::from(d.device)) {
                near.union_with(&spot.cores);
                if !spot.hca_cores.is_empty() {
                    let mut both = spot.cores.clone();
                    both.keep(&spot.hca_cores);
                    joint.union_with(&both);
                }
            }
        }
        (joint, near)
    }

    /// Prefer cores next to both the GPU and port, then the GPU, then the
    /// rest of this permitted pool. No locality preference widens the pool.
    fn pick_near(&self, pool: &BitSet, count: u32, near: &(BitSet, BitSet)) -> BitSet {
        let mut close = pool.clone();
        let joint = !near.0.is_empty() && pool.common(&near.0) >= count as usize;
        close.keep(if joint { &near.0 } else { &near.1 });
        let enough = close.len() >= count as usize;
        self.pick_from(if enough { &close } else { pool }, count)
    }

    /// Picks `count` of the cores in `free` that share as few last-level caches as possible.
    ///
    /// If one cache group has room for all of them, the tightest such group is used, which
    /// keeps larger groups whole for larger jobs. Otherwise the emptiest groups are filled first.
    fn pick_from(&self, free: &BitSet, count: u32) -> BitSet {
        let mut need = count as usize;
        let mut picked = BitSet::new();
        let free_in = |g: &BitSet, picked: &BitSet| {
            g.iter()
                .filter(|c| free.contains(*c) && !picked.contains(*c))
                .count()
        };
        while need > 0 {
            let groups = self
                .caches
                .iter()
                .map(|g| (free_in(g, &picked), g))
                .filter(|(n, _)| *n > 0);
            let group = groups
                .clone()
                .filter(|(n, _)| *n >= need)
                .min_by_key(|(n, _)| *n)
                .or_else(|| groups.max_by_key(|(n, _)| *n));
            let Some((_, group)) = group else {
                break;
            };
            for c in group.iter() {
                if need == 0 {
                    break;
                }
                if free.contains(c) && !picked.contains(c) {
                    picked.insert(c);
                    need -= 1;
                }
            }
        }
        // Cores without cache information, or none known at all.
        for c in free.iter() {
            if need == 0 {
                break;
            }
            if !picked.contains(c) {
                picked.insert(c);
                need -= 1;
            }
        }
        picked
    }
}

pub(super) fn per_node(count: u32, per: Per, tasks: u32) -> u32 {
    match per {
        Per::Task => count.saturating_mul(tasks),
        // A job-wide count reaches this point only for one-node shapes or already divided.
        Per::Node | Per::Job => count,
    }
}

pub(super) fn gpus_on_node(shape: &Shape, tasks: u32) -> u32 {
    shape
        .gres
        .iter()
        .filter(|g| g.is_gpu)
        .map(|g| per_node(g.count, g.per, tasks))
        .fold(0, u32::saturating_add)
}

/// Returns a copy of `amount` with the core dimension zeroed.
fn zero_cores(amount: &[u32]) -> Vec<u32> {
    let mut rest = amount.to_vec();
    if let Some(cores) = rest.get_mut(CORES) {
        *cores = 0;
    }
    rest
}

/// Returns a vector of length `len` containing only the core dimension from `amount`.
fn only_cores(amount: &[u32], len: usize) -> Vec<u32> {
    let mut slice = vec![0; len];
    if let (Some(dst), Some(src)) = (slice.get_mut(CORES), amount.get(CORES)) {
        *dst = *src;
    }
    slice
}

impl super::Scheduler {
    /// Records a suspended owner holding only non-CPU resources (`MEM`, counts, devices)
    /// while its cores remain released, used during two-phase `rebuild()`.
    pub(crate) fn hold_cpu_released(
        &mut self,
        job: crate::ids::JobId,
        alloc: &crate::job::Alloc,
        now: Time,
        until: Time,
        throttle: Option<(crate::ids::JobId, u32)>,
    ) {
        let licenses = self.pool.positions(&alloc.licenses);
        if let Some(routes) = &mut self.routes {
            routes.add(job, alloc);
        }
        self.pool.take(job, &licenses, now, until);
        // GUARDRAIL-ALLOW(DA-RS-UNTRUSTED-PREALLOC): owner=ALLOC-AUDIT reason=bounded by alloc.nodes.len()
        let mut nodes = Vec::with_capacity(alloc.nodes.len());
        for a in &alloc.nodes {
            let Some(n) = self.nodes.get_mut(a.node.idx()) else {
                continue;
            };
            let amount = n.amount_of(a);
            n.hold_cpu_released(now, until, &amount);
            nodes.push((a.node, a.cores.clone(), amount));
        }
        self.track(job, nodes, until, throttle);
        if let Some(held) = self.held.get_mut(&job) {
            held.cores_released = true;
        }
    }

    /// Releases only the CPU cores of a running owner for policy or gang suspension,
    /// leaving its memory, counted resources, and devices deducted in every node skyline.
    pub(crate) fn release_cores_for_suspend(&mut self, job: crate::ids::JobId, now: Time) -> bool {
        let Some(held) = self.held.get_mut(&job) else {
            return false;
        };
        if held.cores_released {
            return false;
        }
        held.cores_released = true;
        let until = held.until;
        for (idx, cores, amount) in &held.nodes {
            let node = &mut self.nodes[idx.idx()];
            node.release_cores_for_suspend(cores, now, until, amount);
            self.tops.lower(*idx, node.top());
        }
        self.pass.valid = false;
        true
    }

    /// True if all original cores of a held job are currently free across every active node.
    #[must_use]
    pub(crate) fn cores_free_for_resume(&self, job: crate::ids::JobId) -> bool {
        let Some(held) = self.held.get(&job) else {
            return false;
        };
        if !held.cores_released {
            return true;
        }
        held.nodes.iter().all(|(idx, cores, amount)| {
            self.nodes.get(idx.idx()).is_some_and(|node| {
                amount[CORES] == cores.len() as u32 && node.cores_free_for_resume(cores)
            })
        })
    }

    /// Atomically reclaims all original cores of a CPU-released suspended owner if every
    /// active node has all of its original cores free, updating `held.until` to `until`.
    pub(crate) fn reclaim_cores_for_resume(
        &mut self,
        job: crate::ids::JobId,
        now: Time,
        until: Time,
    ) -> bool {
        if until <= now {
            return false;
        }
        let Some(held) = self.held.get(&job) else {
            return false;
        };
        if !held.cores_released || held.until <= now {
            return false;
        }
        let ready = held.nodes.iter().all(|(idx, cores, amount)| {
            self.nodes.get(idx.idx()).is_some_and(|node| {
                amount[CORES] == cores.len() as u32 && node.cores_free_for_resume(cores)
            })
        });
        if !ready {
            return false;
        }
        let Some(held) = self.held.get_mut(&job) else {
            return false;
        };
        let old_until = held.until;
        for (idx, cores, amount) in &held.nodes {
            let node = &mut self.nodes[idx.idx()];
            let ok = node.reclaim_cores_for_resume(cores, now, old_until, amount);
            debug_assert!(ok);
            if !ok {
                return false;
            }
        }
        held.cores_released = false;
        self.set_end(job, now, until);
        self.pass.valid = false;
        if let Some(held) = self.held.get(&job) {
            for (idx, ..) in &held.nodes {
                self.tops.lower(*idx, self.nodes[idx.idx()].top());
            }
        }
        true
    }

    /// Re-runs normal placement on a clone after fully releasing `release` victims and
    /// releasing only CPU cores of `suspend` victims (keeping RAM, counts, and devices held).
    pub(crate) fn would_start_mixed(
        &self,
        now: Time,
        job: crate::ids::JobId,
        part: crate::ids::PartIdx,
        release: impl Iterator<Item = (crate::ids::JobId, crate::ids::NodeIdx)>,
        suspend: impl Iterator<Item = crate::ids::JobId>,
    ) -> bool {
        let mut trial = self.clone();
        for (victim, node) in release {
            trial.free_node(victim, node, now);
        }
        for victim in suspend {
            if !trial.release_cores_for_suspend(victim, now) {
                return false;
            }
        }
        trial.reconsider();
        trial.refill(1);
        let mut starts = Vec::new();
        trial.run(now, 1, &mut starts, &mut Vec::new());
        starts.iter().any(|s| s.job == job && s.part == part)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(cores: u16, groups: &[&[usize]]) -> Node {
        let caches: Vec<BitSet> = groups.iter().map(|g| g.iter().copied().collect()).collect();
        Node::new(
            &NodeConfig::simple("n", cores, 2, 1000),
            SelectBy::Core,
            &caches,
            &|_| None,
            Time(0),
        )
    }

    fn picked(n: &Node, count: u32) -> Vec<usize> {
        n.pick_cores(count, &[], false).iter().collect()
    }

    #[test]
    fn cores_come_from_the_tightest_cache_that_fits() {
        let mut n = node(8, &[&[0, 1, 2, 3], &[4, 5, 6, 7]]);
        n.free_cores.remove(0);
        n.free_cores.remove(1);
        assert_eq!(picked(&n, 2), [2, 3], "fills the partly used cache");
        assert_eq!(picked(&n, 3), [4, 5, 6], "stays within one cache");
        assert_eq!(
            picked(&n, 5),
            [2, 4, 5, 6, 7],
            "spans as little as possible"
        );
        assert_eq!(picked(&n, 6), [2, 3, 4, 5, 6, 7]);
    }

    #[test]
    fn cores_are_found_without_cache_information() {
        let n = node(4, &[]);
        assert_eq!(picked(&n, 3), [0, 1, 2]);
    }

    #[test]
    fn released_owners_block_exclusive_and_socket_plan_and_never_double_free() {
        use crate::spec::SocketPlacement;

        let mut cfg = NodeConfig::simple("n", 4, 1, 1000);
        cfg.sockets = 2;
        cfg.cores_per_socket = 2;
        let mut n = Node::new(&cfg, SelectBy::Core, &[], &|_| None, Time(0));
        n.usable = true;
        n.packages = Some(Vec::new());
        let cores: BitSet = [0, 1].into_iter().collect();
        let zero_mem = [2_u32, 0];

        n.hold_cpu_released(Time(0), Time::FAR, &zero_mem);
        assert!(n.has_released_owners());
        assert_eq!(n.base.current(), &[4, 1000]);
        assert!(!n.top().whole);

        let mut excl = Shape::vacant();
        excl.exclusive = true;
        // Static empty-node capacity check still accepts the job into the queue,
        // while `room()` blocks placement until released owners leave or resume.
        assert!(n.could_hold(&excl));
        let mut low = Vec::new();
        assert!(
            n.room(&excl, View::Owner(Time(0), Time(100)), &mut low)
                .is_none()
        );

        let mut socket = Shape::vacant();
        socket.socket = Some(SocketPlacement {
            tasks: 2,
            gpu_sockets: 0,
            bind_cores: false,
        });
        socket.set_extras(|e| e.socket_plan = true);
        assert!(n.socket_grant(&socket, 1, n.base.current()).is_none());

        // Freeing a CPU-released owner must not double-free cores.
        n.free_node_with_released(&cores, Time(10), Time::FAR, &zero_mem, true);
        assert!(!n.has_released_owners());
        assert_eq!(n.base.current(), &[4, 1000]);
        assert!(n.top().whole);
        assert!(n.fits(&excl, 1, n.base.current()));
        assert!(n.socket_grant(&socket, 1, n.base.current()).is_some());

        // Start, suspend (releasing cores and stopping lending), reclaim, and exit.
        let held = [2_u32, 300];
        n.start(&cores, Time(20), Time(100), &held);
        n.lend(&cores);
        n.release_cores_for_suspend(&cores, Time(30), Time(100), &held);
        n.adjust_end(Time(30), Time(100), Time::FAR, &held, true);
        assert!(n.has_released_owners());
        assert_eq!(n.base.current(), &[4, 700]);
        assert_eq!(n.free_cores.len(), 4);
        assert!(n.cores_free_for_resume(&cores));
        assert!(n.reclaim_cores_for_resume(&cores, Time(40), Time::FAR, &held));
        n.adjust_end(Time(40), Time::FAR, Time(150), &held, false);
        assert!(!n.has_released_owners());
        assert_eq!(n.base.current(), &[2, 700]);
        n.free_node_with_released(&cores, Time(50), Time(150), &held, false);
        n.base.advance(Time(50));
        assert_eq!(n.base.current(), &[4, 1000]);
        assert_eq!(n.base.segments(), 1);
    }
}
