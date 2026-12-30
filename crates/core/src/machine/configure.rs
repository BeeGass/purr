//! Taking in a configuration.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use super::{Core, Link, Yardstick};
use crate::bits::BitSet;
use crate::cluster::{ClusterConfig, NodeAdmin, NodeConfig};
use crate::event::{Event, NameKind};
use crate::ids::{JobId, NodeIdx};
use crate::job::{Alloc, DeviceAlloc, EndCause, Job, JobState, NodeAlloc, SuspendCause};
use crate::msg::{NodeReason, NodeStatus};
use crate::sched::{NodeInput, Scheduler};
use crate::time::{Span, Time};

/// What it takes, after the grace time of a guest, to end the rest of it and to hear about it.
const LEAVING: Span = Span::from_secs(2);

/// What running jobs hold on one node.
#[derive(Clone, Debug, Default)]
struct Held {
    /// Cores of jobs that do not lend them.
    kept: BitSet,
    /// For each device how much is held, and whether all of its owners lend.
    devices: BTreeMap<u16, (u32, bool)>,
}

impl Held {
    fn add(&mut self, a: &NodeAlloc, lends: bool) {
        if !lends {
            self.kept.union_with(&a.cores);
        }
        for d in &a.devices {
            let (units, lent) = self.devices.entry(d.device).or_insert((0, true));
            *units += d.units;
            *lent &= lends;
        }
    }

    /// Takes a guest out again.
    fn remove(&mut self, a: &NodeAlloc) {
        for d in &a.devices {
            if let Some((units, _)) = self.devices.get_mut(&d.device) {
                *units -= d.units;
            }
        }
    }

    /// True if a guest has something here that is not lent.
    fn is_borrowed(&self, a: &NodeAlloc, node: Option<&NodeConfig>) -> bool {
        let units = |device: u16| {
            let device = node.and_then(|n| n.devices.get(usize::from(device)));
            device.map_or(u32::MAX, |d| d.units.max(1))
        };
        let exceeded = |d: &DeviceAlloc| {
            let held = self.devices.get(&d.device);
            held.is_some_and(|(held, lent)| !lent && *held > units(d.device))
        };
        a.cores.intersects(&self.kept) || a.devices.iter().any(exceeded)
    }
}

/// What a running job holds on the nodes where it is not over yet.
fn there(job: &Job) -> impl Iterator<Item = &NodeAlloc> {
    let nodes = job.alloc.iter().flat_map(|a| a.nodes.iter().enumerate());
    nodes
        .filter(|(rank, _)| job.active.contains(*rank))
        .map(|(_, a)| a)
}

/// Names that are not registered yet, once each.
fn fresh<'a>(known: &[String], names: impl Iterator<Item = &'a String>) -> Vec<String> {
    let mut seen: std::collections::HashSet<&str> = known.iter().map(String::as_str).collect();
    names.filter(|n| seen.insert(n)).cloned().collect()
}

impl Core {
    pub(super) fn configure(&mut self, cfg: ClusterConfig) {
        let nodes = fresh(&self.st.node_names, cfg.nodes.iter().map(|n| &n.name));
        let parts = fresh(&self.st.part_names, cfg.partitions.iter().map(|p| &p.name));
        let gres = fresh(&self.st.gres_names, cfg.gres_types.iter());
        for (kind, names) in [
            (NameKind::Node, nodes),
            (NameKind::Partition, parts),
            (NameKind::Gres, gres),
        ] {
            if !names.is_empty() {
                self.emit(Event::Named(kind, names));
            }
        }

        self.node_ids = self
            .st
            .node_names
            .iter()
            .enumerate()
            .map(|(i, n)| (n.clone(), NodeIdx(i as u32)))
            .collect();
        self.links
            .resize_with(self.st.node_names.len(), Link::default);
        self.nodes = vec![None; self.st.node_names.len()];
        for n in &cfg.nodes {
            let Some(node) = self.node_ids.get(&n.name).copied() else {
                continue;
            };
            self.nodes[node.idx()] = Some(Arc::new(n.clone()));
            // State=DOWN or DRAIN in the file counts until the node is first used.
            let record = &self.st.nodes[node.idx()];
            if n.initial != NodeAdmin::Up
                && record.seen.is_none()
                && record.status.admin == NodeAdmin::Up
            {
                let reason = Some(NodeReason {
                    text: n
                        .reason
                        .clone()
                        .unwrap_or_else(|| "configured out of service".into()),
                    uid: 0,
                    at: self.now,
                    silent: false,
                });
                let status = NodeStatus {
                    admin: n.initial,
                    reason,
                };
                self.set_node_status(node, status);
            }
        }

        let all_node_names: Vec<String> = cfg.nodes.iter().map(|n| n.name.clone()).collect();
        self.parts = vec![None; self.st.part_names.len()];
        for p in &cfg.partitions {
            if let Some(i) = self.st.part(&p.name) {
                let mut p = p.clone();
                p.state = self.st.part_states[i.idx()].unwrap_or(p.state);
                // The cluster's default and limit hold where a partition has none.
                p.def_mem = p.def_mem.or(cfg.params.def_mem);
                p.max_mem = p.max_mem.or(cfg.params.max_mem);
                if let Some(ov) = self.st.part_overrides.get(&p.name) {
                    ov.apply_to(&mut p, &all_node_names);
                }
                self.parts[i.idx()] = Some(p);
            }
        }
        let old = std::mem::replace(&mut self.cfg, cfg);
        if old.params.node.slow != self.cfg.params.node.slow {
            for link in &mut self.links {
                link.low_clocks.clear();
            }
        }
        if old.params.node.placement_meter != self.cfg.params.node.placement_meter
            || old.params.node.learn_power != self.cfg.params.node.learn_power
        {
            for i in 0..self.links.len() {
                self.set_placement(NodeIdx(i as u32), None);
            }
        }
        if old.params.node.gpu_pairing != self.cfg.params.node.gpu_pairing {
            for i in 0..self.links.len() {
                self.forget_pressure(NodeIdx(i as u32));
            }
        }
        let params = &mut self.cfg.params;
        params.node.kill_wait = params.kill_wait;
        params.node.over_time = params.over_time;
        params.node.part_over_time = self
            .cfg
            .partitions
            .iter()
            .filter_map(|p| p.over_time.map(|ot| (p.name.clone(), ot)))
            .collect();
        if old.params.node != params.node
            || old.params.allow_spec_resources_usage != params.allow_spec_resources_usage
            || old.params.spec_cores_first != params.spec_cores_first
            || ((params.allow_spec_resources_usage
                || old
                    .nodes
                    .iter()
                    .chain(&self.cfg.nodes)
                    .any(|n| !n.specialized.is_empty()))
                && old.nodes != self.cfg.nodes)
        {
            for node in (0..self.links.len() as u32).map(NodeIdx) {
                if self.links[node.idx()].conn.is_some() {
                    self.welcome(node);
                }
            }
        }
        self.yardstick = Yardstick::of(self.cfg.nodes.iter());
        let open: Vec<JobId> = (self.st.jobs.iter().filter(|j| j.end.is_none()))
            .map(|j| j.id)
            .collect();
        for id in open {
            self.track_scope(id);
        }
        self.rebind_budgets();
        self.rebuild();
        // A changed policy cannot inherit partial passes. Existing jobs may
        // finish, but there are no new starts until fresh qualification.
        for (ticket, cohort) in std::mem::take(&mut self.soaks) {
            self.abort_probe(ticket, &cohort);
        }
        self.soaking = self
            .st
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| n.status.admin == NodeAdmin::Soak)
            .map(|(i, _)| NodeIdx(i as u32))
            .collect();
        if old.params.node.soak != self.cfg.params.node.soak {
            for node in (0..self.links.len() as u32).map(NodeIdx) {
                self.links[node.idx()].health = None;
                if self.cfg.params.node.soak.is_some()
                    && self.nodes[node.idx()].is_some()
                    && self.links[node.idx()].conn.is_some()
                    && self.st.nodes[node.idx()].status.admin == NodeAdmin::Up
                {
                    self.enter_soak(node, 0);
                }
            }
        }
        self.take_back();
        self.arm_priorities();
        self.arm_scron();
    }

    /// Keep operator views, history and placement on the same named charges.
    /// This also runs on startup with a configuration different from the log.
    fn rebind_budgets(&mut self) {
        let domains = &self.cfg.params.budgets;
        let fixes = self
            .st
            .jobs
            .iter()
            .filter(|j| j.holds_resources())
            .filter_map(|job| {
                let held = &job.alloc.as_ref()?.licenses;
                if domains.is_empty()
                    && !held
                        .iter()
                        .any(|(n, _)| n.starts_with(crate::budget::PREFIX))
                {
                    return None;
                }
                let partition = self.st.part_names.get(job.parts.first()?.idx())?;
                let licenses =
                    crate::budget::rebind(domains, partition, job.spec.res.budget(), held);
                (licenses != *held).then_some(Event::Relicensed {
                    job: job.id,
                    licenses,
                })
            })
            .collect::<Vec<_>>();
        for event in fixes {
            self.emit(event);
        }
    }

    /// Builds everything that is derived from the configuration and the state.
    pub(super) fn rebuild(&mut self) {
        let jobs = self.st.jobs.clone();
        self.on_node = vec![BTreeSet::new(); self.nodes.len()];
        for job in jobs.iter() {
            for node in self.active_nodes(job.id) {
                self.on_node[node.idx()].insert(job.id);
            }
        }
        self.settle_nodes();
        let nodes: Vec<NodeInput> = (0..self.nodes.len())
            .map(|i| NodeInput {
                cfg: self.nodes[i].clone(),
                caches: Vec::new(),
                usable: self.is_usable(NodeIdx(i as u32)),
            })
            .collect();
        let parts: Vec<_> = self
            .parts
            .iter()
            .map(|p| {
                let p = p.as_ref()?;
                let ids = p.nodes.iter().filter_map(|n| self.node_ids.get(n).copied());
                let mut ids: Vec<NodeIdx> = ids.collect();
                ids.sort_unstable();
                ids.dedup();
                Some((p.clone(), ids))
            })
            .collect();
        let st = &self.st;
        let params = &self.cfg.params;
        self.sched = Scheduler::new(
            &nodes,
            &parts,
            params.select,
            params.select_memory,
            params.reserve_depth,
            &|n| st.gres(n),
            self.now,
        );
        self.sched.set_grace(params.over_time);
        let mut pools = params.pools();
        for (name, count) in self.st.accounts.effective_licenses() {
            if !pools.iter().any(|(existing, _)| *existing == name) {
                pools.push((name, count));
            }
        }
        self.sched
            .set_licenses(&pools, params.allow_zero_lic, self.now);
        self.sched.set_reclaim_licenses(params.reclaim_licenses);
        if !params.budgets.is_empty()
            || !params.node.memory_pools.is_empty()
            || self.st.accounts.has_resources()
        {
            let active = jobs.iter().filter(|j| j.holds_resources());
            let held = active
                .filter_map(|j| j.alloc.as_ref())
                .flat_map(|a| &a.licenses);
            self.sched.guard_debt(held, self.now);
        }
        let configured = self.cfg.nodes.iter();
        let configured: Vec<NodeIdx> = configured
            .filter_map(|n| self.node_ids.get(&n.name).copied())
            .collect();
        let ids = &self.node_ids;
        let index = |n: &str| ids.get(n).copied();
        self.sched
            .set_layout(&self.cfg.topology, &configured, &index, params);
        self.sched.memory_barriers(&self.st);
        if params.node.placement_meter.is_some() {
            for (i, link) in self.links.iter().enumerate() {
                if let Some((until, sample)) = &link.placement
                    && *until > self.now
                {
                    self.sched
                        .placement_sample(NodeIdx(i as u32), Some(*sample.clone()));
                }
            }
        }
        self.addresses = self.cfg.topology.addresses();
        // The guests that will come, and those that are there.
        let spare = parts.iter().flatten().filter(|(p, _)| p.sharing.spare);
        let held = jobs.iter().filter(|j| j.holds_resources());
        let there = held.filter_map(|j| j.alloc.as_ref()).filter(|a| a.guest);
        let graces = spare.map(|(p, _)| p.sharing.grace);
        let longest = graces.chain(there.map(|a| a.grace)).max();
        let patience = longest.map_or(Span(0), |grace| grace + LEAVING);
        self.sched.set_patience(patience);
        self.sched.set_reservations(self.kept());
        for node in (0..self.nodes.len() as u32).map(NodeIdx) {
            self.update_topology(node);
            let expected = !self.is_usable(node) && self.is_expected(node);
            self.sched.set_expected(node, expected);
        }
        self.start_accounting();
        self.dependents.clear();
        self.singletons.clear();
        let mut deferred_released = Vec::new();
        for job in jobs.iter() {
            if let Some(alloc) = job.alloc.as_ref().filter(|_| job.holds_resources()) {
                // Nothing is accounted on a node whose jobs do not fit its configuration, but
                // they are not over there, which the array limit has to know.
                let active = job.active.iter().filter_map(|i| alloc.nodes.get(i));
                let held = Alloc {
                    nodes: active
                        .map(|a| {
                            if self.unsettled.contains_key(&a.node) {
                                NodeAlloc {
                                    node: a.node,
                                    ..NodeAlloc::default()
                                }
                            } else {
                                a.clone()
                            }
                        })
                        .collect(),
                    ..Alloc::clone(alloc)
                };
                if matches!(
                    job.effective_suspend_cause(),
                    Some(SuspendCause::Preempt | SuspendCause::AdminWhileReleased)
                ) {
                    deferred_released.push((job, held));
                    continue;
                }
                let until = self.expected_end(job);
                let throttle = self.throttle(job);
                let holder = self
                    .sched
                    .holder_of(job.spec.res.reservation.as_deref(), self.now);
                self.sched
                    .hold_in_reservation(job.id, &held, holder, self.now, until, throttle);
                self.book(job);
                if self.lends(job) {
                    self.sched.lend(job.id);
                }
            } else if job.state == JobState::Pending {
                self.index_dependency(job);
            }
        }
        // Re-insert CPU-released suspended jobs after active owners so released cores
        // stay available to the replacement owners that currently occupy them.
        for (job, held) in deferred_released {
            let until = self.expected_end(job);
            let throttle = self.throttle(job);
            self.sched
                .hold_cpu_released(job.id, &held, self.now, until, throttle);
            self.book(job);
        }
        for job in jobs.iter().filter(|j| j.state == JobState::Pending) {
            self.refresh(job.id);
        }
    }

    /// Sends guests away from what its holder does not lend any more. The last to come go first,
    /// and nobody who then has nothing left that is not lent.
    fn take_back(&mut self) {
        let mut held = vec![Held::default(); self.nodes.len()];
        let mut guests = Vec::new();
        for job in self.st.jobs.iter() {
            let is_guest = job.alloc.as_ref().is_some_and(|a| a.guest);
            if is_guest && job.ending.is_some() {
                continue;
            }
            // An owner that is to end keeps what it has until it is gone.
            let lends = is_guest || self.lends(job);
            for a in there(job) {
                held[a.node.idx()].add(a, lends);
            }
            if is_guest && job.holds_resources() {
                guests.push(job);
            }
        }
        guests.sort_by_key(|j| (j.start, j.id));
        let borrows = |held: &[Held], job: &Job| {
            there(job).any(|a| {
                let node = self.nodes[a.node.idx()].as_deref();
                held[a.node.idx()].is_borrowed(a, node)
            })
        };
        let mut leaving = Vec::new();
        for job in guests.into_iter().rev() {
            if borrows(&held, job) {
                there(job).for_each(|a| held[a.node.idx()].remove(a));
                leaving.push(job);
            }
        }
        // Whoever was chosen while an earlier one was still counted may stay after all.
        let mut ends = Vec::new();
        for job in leaving.into_iter().rev() {
            there(job).for_each(|a| held[a.node.idx()].add(a, true));
            if borrows(&held, job) {
                there(job).for_each(|a| held[a.node.idx()].remove(a));
                ends.push(Arc::clone(job));
            }
        }
        for job in ends {
            self.end(&job, EndCause::Yield);
        }
    }

    /// Finds the nodes whose jobs do not fit the present configuration, and adopts that of the
    /// nodes without jobs.
    fn settle_nodes(&mut self) {
        let mut layouts = Vec::new();
        let earlier = std::mem::take(&mut self.unsettled);
        for i in 0..self.nodes.len() {
            let node = NodeIdx(i as u32);
            if self.on_node[i].is_empty() {
                if let Some(cfg) = &self.nodes[i] {
                    let layout = cfg.layout(self.cfg.params.select);
                    if self.st.nodes[i].layout != layout {
                        layouts.push((node, layout));
                    }
                }
            } else if !self.is_settled(node) {
                // Also a node that was taken out of the configuration with jobs on it.
                let since = earlier.get(&node).copied();
                if since.is_none() {
                    let name = &self.st.node_names[i];
                    self.log(format!(
                        "node {name} gets no new jobs until the running ones fit its new configuration"
                    ));
                }
                self.unsettled.insert(node, since.unwrap_or(self.now));
            }
        }
        if !layouts.is_empty() {
            self.emit(Event::Layouts(layouts));
        }
    }

    /// When the resources of a job that holds some are expected back.
    pub(super) fn expected_end(&self, job: &Job) -> Time {
        // As soon as its processes are gone, or it is past its limit.
        let soon = self.now + Span(1);
        if job.ending.is_some() {
            return soon;
        }
        if job.suspended.is_some() {
            return Time::FAR;
        }
        let start = job.start.unwrap_or(self.now);
        let due = start + job.suspended_for + job.limit + self.cfg.params.over_time;
        // A guest that counts as gone is no longer told to leave. One past its limit is only
        // as good as gone for owners, whose places nobody can take from them anyway.
        let guest = job.alloc.as_ref().is_some_and(|a| a.guest);
        due.max(if guest { soon + Span(1) } else { soon })
    }

    /// The array of a task and how many of its tasks may run at once. Tasks of an array
    /// without a limit are counted too, so that a limit set later counts those that run.
    pub(super) fn throttle(&self, job: &Job) -> Option<(JobId, u32)> {
        let base = job.array?.base;
        let max = self.st.arrays.get(&base)?.max_running;
        Some((base, max.unwrap_or(u32::MAX)))
    }
}
