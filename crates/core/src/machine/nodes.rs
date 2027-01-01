//! Nodes that come, go and report.

use std::collections::BTreeMap;
use std::sync::Arc;

use super::{Core, Effect, Timer};
use crate::cluster::{CountConfig, NodeAdmin, NodeConfig};
use crate::event::Event;
use crate::ids::{ConnId, NodeIdx, Run};
use crate::job::{EndCause, Job, JobState, NodeAlloc, NodeEnd};
use crate::msg::{
    CtlMsg, GpuReport, GpuState, Hardware, NodeHello, NodeMsg, NodeReason, NodeStatus, Report,
};
use crate::sched::Spot;
use crate::time::Span;

/// How long a node that went away is expected back any moment, so that jobs hear that they wait
/// for resources and not that something is broken. Its daemon is started again in less.
const MISSED: Span = Span::from_secs(10);

/// Compares a node with its configuration. More than configured is fine.
pub(super) fn shortfall(cfg: &NodeConfig, hw: &Hardware) -> Option<String> {
    let cores = u32::from(hw.sockets) * u32::from(hw.cores_per_socket);
    let cpus = cores * u32::from(hw.threads_per_core);
    if cpus < cfg.cpus() {
        let want = cfg.cpus();
        return Some(format!("Low CPUs (reported:{cpus} < configured:{want})"));
    }
    (hw.mem_mb < cfg.mem_mb).then(|| {
        let (have, want) = (hw.mem_mb, cfg.mem_mb);
        format!("Low RealMemory (reported:{have} < 100.00% of configured:{want})")
    })
}

/// Where the configured devices of a node sit, going by the GPUs that it found: the one with
/// the configured file, or else the next one.
fn configured_gpus(cfg: &NodeConfig, hardware: &Hardware) -> Vec<Option<usize>> {
    let found = &hardware.gpus;
    let mut gpus = 0;
    let which = cfg.devices.iter().map(|d| {
        if d.kind != "gpu" {
            return None;
        }
        gpus += 1;
        match &d.file {
            Some(file) => found.iter().position(|g| g.file == *file),
            None => (gpus <= found.len()).then_some(gpus - 1),
        }
    });
    which.collect()
}

/// Socket placement needs the exact package-major layout that the
/// shepherd uses, even if the node reports more CPUs than configured.
fn packages(cfg: &NodeConfig, hw: &Hardware) -> Option<Vec<Option<u16>>> {
    if !hw.socket_topology
        || hw.sockets == 0
        || hw.cores_per_socket == 0
        || hw.threads_per_core == 0
        || (cfg.sockets, cfg.cores_per_socket, cfg.threads_per_core)
            != (hw.sockets, hw.cores_per_socket, hw.threads_per_core)
    {
        return None;
    }
    let width = usize::from(hw.cores_per_socket);
    let package = |d: &crate::cluster::DeviceConfig| {
        let file = d.file.as_deref().filter(|f| f.starts_with('/'))?;
        if d.kind != "gpu"
            || !hw.enforcement.devices
            || cfg
                .devices
                .iter()
                .filter(|other| other.file == d.file)
                .count()
                != 1
        {
            return None;
        }
        let mut matches = hw.gpus.iter().filter(|g| g.file == file);
        let gpu = matches.next()?;
        let at = gpu.cores.iter().next()? / width;
        if matches.next().is_some()
            || at >= usize::from(hw.sockets)
            || gpu.cores.iter().any(|c| c / width != at)
        {
            return None;
        }
        Some(at as u16)
    };
    Some(cfg.devices.iter().map(package).collect())
}

fn spots(cfg: &NodeConfig, hardware: &Hardware) -> Vec<Spot> {
    let found = &hardware.gpus;
    let topology = &hardware.io_topology;
    let which = configured_gpus(cfg, hardware);
    let spot = |at: &Option<usize>| {
        let Some(gpu) = at.and_then(|at| found.get(at)) else {
            return Spot::default();
        };
        let link = |other: &Option<usize>| other.and_then(|o| gpu.links.get(o)).copied();
        let location = topology.gpus.get(&gpu.file);
        let nearest = topology.nearest(&[gpu.file.as_str()], &gpu.cores, |_| true);
        let routes = location.map_or_else(Vec::new, |from| {
            which
                .iter()
                .map(|i| {
                    i.and_then(|i| found.get(i))
                        .and_then(|g| topology.gpus.get(&g.file))
                        .map(|to| from.distance(to))
                        .unwrap_or_default()
                })
                .collect()
        });
        let hca = nearest.map(|port| {
            location
                .map(|p| p.distance(&port.endpoint))
                .unwrap_or_default()
        });
        Spot {
            cores: gpu.cores.clone(),
            links: which.iter().map(|o| link(o).unwrap_or(0)).collect(),
            routes,
            hca,
            hca_cores: nearest.map(|port| port.cores.clone()).unwrap_or_default(),
        }
    };
    which.iter().map(spot).collect()
}

impl Core {
    /// Resolve only the devices of the actual grant using the same mapping
    /// as placement. Later registry changes cannot rewrite the record.
    pub(super) fn assigned_accelerators(
        &self,
        alloc: &crate::job::Alloc,
    ) -> Vec<crate::trace::Accelerator> {
        let bounded = |s: &str| {
            s.chars()
                .filter(|c| c.is_ascii_graphic() || *c == ' ')
                .take(100)
                .collect::<String>()
        };
        let mut views = Vec::new();
        for (rank, grant) in alloc.nodes.iter().enumerate() {
            if grant.devices.is_empty() {
                continue;
            }
            let Some(cfg) = self.node_config(grant.node) else {
                continue;
            };
            let Some(hw) = self
                .st
                .nodes
                .get(grant.node.idx())
                .and_then(|r| r.hardware.as_deref())
            else {
                continue;
            };
            let positions = configured_gpus(cfg, hw);
            for held in &grant.devices {
                if views.len() >= crate::trace::INVENTORIES {
                    return views;
                }
                let Some(gpu) = positions
                    .get(usize::from(held.device))
                    .copied()
                    .flatten()
                    .and_then(|i| hw.gpus.get(i))
                else {
                    continue;
                };
                let pci = hw
                    .io_topology
                    .gpus
                    .get(&gpu.file)
                    .and_then(|p| p.path.last())
                    .map(|s| bounded(s));
                let driver = hw
                    .device_drivers
                    .get(&gpu.file)
                    .map_or_else(String::new, |s| bounded(s));
                views.push(crate::trace::Accelerator {
                    rank: rank as u32,
                    device: held.device,
                    model: bounded(&gpu.model),
                    memory_mib: gpu.mem_mb,
                    pci,
                    driver,
                });
            }
        }
        views
    }

    pub(super) fn is_link(&self, conn: ConnId, node: NodeIdx) -> bool {
        self.link(node).and_then(|l| l.conn) == Some(conn)
    }

    pub(super) fn is_usable(&self, node: NodeIdx) -> bool {
        !self.doubt
            && self.nodes[node.idx()].is_some()
            && !self.st.backing.get(&node).is_some_and(|h| h.returning)
            && !self
                .st
                .reboots
                .get(&node)
                .is_some_and(crate::reboot::Record::blocks)
            && self.links[node.idx()].conn.is_some()
            && self.links[node.idx()].resting_until <= self.now
            && self.links[node.idx()].strays.is_empty()
            && self.st.nodes[node.idx()].status.admin == NodeAdmin::Up
            && !self.unsettled.contains_key(&node)
            && self.managed_inventory(node)
            && self.node_config(node).is_some_and(|cfg| {
                cfg.specialized.is_empty()
                    || self.cfg.params.node.constrain_cores
                        && self.st.nodes[node.idx()]
                            .hardware
                            .as_ref()
                            .is_some_and(|hw| {
                                hw.enforcement.cores
                                    && hw.socket_topology
                                    && (hw.sockets, hw.cores_per_socket, hw.threads_per_core)
                                        == (cfg.sockets, cfg.cores_per_socket, cfg.threads_per_core)
                            })
            })
    }

    fn managed_inventory(&self, node: NodeIdx) -> bool {
        if self.cfg.params.node.gpu_pools.is_empty() {
            return true;
        }
        let Some(cfg) = self.node_config(node) else {
            return false;
        };
        if !self
            .cfg
            .params
            .node
            .gpu_pools
            .values()
            .any(|pool| pool.nodes.contains(&cfg.name))
        {
            return true;
        }
        let Some(hw) = self.st.nodes[node.idx()].hardware.as_ref() else {
            return false;
        };
        let mut devices = cfg.devices.iter().filter(|d| d.kind == "gpu");
        hw.enforcement.devices
            && !hw.gpus.is_empty()
            && devices.clone().count() == hw.gpus.len()
            && devices.all(|d| hw.gpus.iter().any(|g| Some(&g.file) == d.file.as_ref()))
    }

    /// True if the present configuration of a node has everything that its jobs hold.
    pub(super) fn is_settled(&self, node: NodeIdx) -> bool {
        if self.on_node[node.idx()].is_empty() {
            return true;
        }
        let Some(cfg) = &self.nodes[node.idx()] else {
            return false;
        };
        // Cores and devices are never given to two jobs, so only amounts can be exceeded.
        let mut mem = 0;
        let mut counts = vec![0; cfg.counts.len()];
        let jobs = || self.jobs_on(node).filter_map(|id| self.st.jobs.get(id));
        let policy = crate::specialization::Policy::for_node(cfg, &self.cfg.params);
        for job in jobs().filter(|j| j.spec.res.specialization().is_some()) {
            let here = job
                .alloc
                .iter()
                .flat_map(|a| &a.nodes)
                .find(|a| a.node == node);
            if !self.cfg.params.node.constrain_cores
                || !policy.as_ref().zip(here).is_some_and(|(policy, grant)| {
                    policy.accepts(self.cfg.params.select, job.spec.res.specialization(), grant)
                })
            {
                return false;
            }
        }
        if jobs().any(|job| {
            let managed = self
                .partition_of(job)
                .is_some_and(|p| matches!(p.gpu_mode, crate::gpu_mode::Rule::Packed(_)));
            let consent = job.spec.res.gpu_consent();
            (managed || consent.is_some())
                && !self
                    .partition_of(job)
                    .is_some_and(|p| p.gpu_mode.permits(consent))
        }) {
            return false;
        }
        let held = jobs().filter_map(|j| j.alloc.as_ref());
        for alloc in held {
            let Some(a) = alloc.nodes.iter().find(|a| a.node == node) else {
                continue;
            };
            let attached = crate::equipment::per_node(alloc).unwrap_or(0);
            mem += a.mem_mb.saturating_sub(u64::from(attached));
            for c in &a.counts {
                if let Some(units) = counts.get_mut(usize::from(c.item)) {
                    *units += u64::from(c.units);
                }
            }
        }
        let enough = |(held, c): (u64, &CountConfig)| held <= u64::from(c.count);
        self.st.nodes[node.idx()].layout == cfg.layout(self.cfg.params.select)
            && mem <= cfg.mem_mb
            && counts.into_iter().zip(&cfg.counts).all(enough)
    }

    /// The state of a node as others should see it: a node that waits for its jobs to end is
    /// draining, whether an administrator wants that or a new configuration does.
    #[must_use]
    pub fn node_status(&self, node: NodeIdx) -> NodeStatus {
        let record = self.st.nodes.get(node.idx());
        let status = record.map(|r| r.status.clone()).unwrap_or_default();
        if status.admin == NodeAdmin::Up
            && let Some(reboot) = self.st.reboots.get(&node).filter(|r| r.blocks())
        {
            return NodeStatus {
                admin: NodeAdmin::Drain,
                reason: Some(NodeReason {
                    uid: reboot.uid,
                    text: reboot.order.reason.clone(),
                    at: self.now,
                    silent: false,
                }),
            };
        }
        match self.unsettled.get(&node) {
            Some(since) if status.admin == NodeAdmin::Up => NodeStatus {
                admin: NodeAdmin::Drain,
                reason: Some(NodeReason {
                    text: "running jobs do not fit the new configuration".into(),
                    uid: 0,
                    at: *since,
                    silent: false,
                }),
            },
            _ => status,
        }
    }

    /// Tells a node that it is registered, and the settings it goes by from now on.
    pub(super) fn welcome(&mut self, node: NodeIdx) {
        self.expect_health(node);
        let mut params = self.cfg.params.node.clone();
        params.specialization = self
            .node_config(node)
            .and_then(|cfg| crate::specialization::Policy::for_node(cfg, &self.cfg.params));
        // The node only needs to know its own membership.
        if let Some(name) = self.st.node_names.get(node.idx()) {
            for pool in params.gpu_pools.values_mut() {
                pool.nodes.retain(|n| n == name);
            }
        }
        let welcome = CtlMsg::Welcome {
            node,
            cluster: self.cfg.name.clone(),
            params: Box::new(params),
        };
        self.effect(Effect::ToNode(node, welcome));
        self.check_memory_release(node);
    }

    pub(super) fn check_memory_release(&mut self, node: NodeIdx) {
        if let Some(hold) = self.st.backing.get(&node)
            && hold.returning
            && self.links[node.idx()].conn.is_some()
            && self.st.nodes[node.idx()].epoch == hold.epoch
        {
            let run = hold.run;
            self.effect(Effect::ToNode(node, CtlMsg::CheckMemory(run)));
            // A lost answer, cleanup in progress, or a brief lock conflict
            // must not require a fresh daemon connection to make progress.
            let due = self.now + Span::from_secs(2);
            if let Some((at, old)) = self.links[node.idx()].memory_retry.replace((due, run)) {
                self.timers.remove(&(at, Timer::MemoryRelease(node, old)));
            }
            self.timer(due, Timer::MemoryRelease(node, run));
        }
    }

    /// Tells the scheduler where things sit in a node.
    pub(super) fn update_topology(&mut self, node: NodeIdx) {
        let hardware = self.st.nodes[node.idx()].hardware.clone();
        let (Some(hardware), Some(cfg)) = (hardware, &self.nodes[node.idx()]) else {
            return;
        };
        let spots = spots(cfg, &hardware);
        let mut verified = packages(cfg, &hardware);
        if !self.cfg.params.node.constrain_devices
            && let Some(gpus) = &mut verified
        {
            gpus.fill(None);
        }
        let policy = crate::specialization::Policy::for_node(cfg, &self.cfg.params).filter(|p| {
            p.allow
                && verified.is_some()
                && self.cfg.params.node.constrain_cores
                && hardware.enforcement.cores
        });
        let cpu_changed = self.sched.specialization_evidence(node, policy);
        let changed = self.sched.socket_evidence(node, verified);
        self.sched.set_caches(node, hardware.caches.clone());
        self.sched.set_spots(node, spots);
        if changed || cpu_changed {
            // Admissions depend on hard locality. Rebuild just these queue
            // entries after a reconnect gains or loses verified evidence.
            let affected = self
                .st
                .jobs
                .iter()
                .filter(|j| {
                    j.state == crate::job::JobState::Pending
                        && (j.spec.res.socket_placement().is_some()
                            || j.spec.res.specialization().is_some())
                })
                .map(|j| j.id)
                .collect::<Vec<_>>();
            for id in affected {
                self.refresh(id);
            }
        }
    }

    /// True if a node that is not usable will be so again any moment, as far as anybody knows:
    /// its daemon has just gone away, or it is getting rid of runs that were given up, or rests.
    pub(super) fn is_expected(&self, node: NodeIdx) -> bool {
        let link = &self.links[node.idx()];
        self.nodes[node.idx()].is_some()
            && self.st.nodes[node.idx()].status.admin == NodeAdmin::Up
            && !self.unsettled.contains_key(&node)
            && (link.conn.is_some() || self.now < link.expected_until)
    }

    pub(super) fn update_usable(&mut self, node: NodeIdx) {
        let usable = self.is_usable(node);
        self.sched.set_usable(node, usable);
        let expected = !usable && self.is_expected(node);
        self.sched.set_expected(node, expected);
        if !usable {
            // Nobody can start there any more, not even whoever has a place already.
            for job in self.sched.arriving_on(node) {
                self.refresh(job);
            }
        }
    }

    /// There is no connection to a node, or not any more. For a moment it is expected back.
    pub(super) fn miss(&mut self, node: NodeIdx) {
        self.fell_silent(node);
        let until = self.now + MISSED;
        self.links[node.idx()].expected_until = until;
        self.timer(until, Timer::Rested(node));
        self.update_usable(node);
    }

    /// Gives a node nothing new for a moment. It has lost a run although it answers, most likely
    /// because the machine is being shut down, and would lose the next one too.
    fn rest(&mut self, node: NodeIdx) {
        let until = self.now + MISSED;
        self.links[node.idx()].resting_until = until;
        self.timer(until, Timer::Rested(node));
        self.update_usable(node);
    }

    pub(super) fn fell_silent(&mut self, node: NodeIdx) {
        self.invalidate_soak(node);
        self.set_placement(node, None);
        self.links[node.idx()].low_clocks.clear();
        self.forget_pressure(node);
        if !self.cfg.params.node.gpu_pools.is_empty() {
            self.sched.mps_sample(node, self.now, None);
        }
        self.sched.set_offers(node, &[]);
        let link = &mut self.links[node.idx()];
        link.gpus = None;
        link.health = None;
        link.health_due = None;
        link.conn = None;
        link.silent_since = self.now;
        let at = self.now + self.cfg.params.node_timeout;
        self.timer(at, Timer::Silent(node));
    }

    pub(super) fn silent(&mut self, node: NodeIdx) {
        let link = &self.links[node.idx()];
        // It may have come back, or come back and left again.
        let due = link.silent_since + self.cfg.params.node_timeout;
        if link.conn.is_some() {
            return;
        }
        if due > self.now {
            // It has more time, or the timeout was raised while this timer ran.
            self.timer(due, Timer::Silent(node));
            return;
        }
        // A node that is no longer configured still has to give back what runs on it.
        let configured = self.nodes[node.idx()].is_some();
        if configured
            && !matches!(
                self.st.nodes[node.idx()].status.admin,
                NodeAdmin::Down | NodeAdmin::Quarantine
            )
        {
            self.take_out(node, NodeAdmin::Down, "Not responding".into(), 0, true);
        }
        self.fail_node(node, "the node stopped responding");
    }

    /// Launches could overtake the log (`CommitMode=fast`) and the machine of the controller lost
    /// its power. Any job that has not been started as far as the log knows may run somewhere,
    /// so it goes on as its next attempt, and nothing starts before every node has been heard.
    /// Only first attempts are launched ahead of the log.
    pub fn doubt(&mut self) {
        let open = |j: &&Arc<Job>| j.state == JobState::Pending && j.attempt == 0;
        let open: Vec<Arc<Job>> = self.st.jobs.iter().filter(open).cloned().collect();
        for job in open {
            self.emit(Event::Requeued {
                run: job.run(),
                hold: job.hold,
                reason: job.reason,
                launch_failures: job.launch_failures,
                // It keeps its place.
                at: job.submit,
            });
            self.refresh(job.id);
        }
        self.doubt = true;
        self.update_all_usable();
    }

    /// Nothing is started yet, for it is not known what runs already.
    #[must_use]
    pub const fn is_in_doubt(&self) -> bool {
        self.doubt
    }

    /// A silent worker may still be executing a launch lost in a power cut.
    /// A timeout or administrative DOWN state cannot stand in for its handshake.
    pub(super) fn clear_up(&mut self) {
        if self.doubt
            && self.nodes.iter().enumerate().all(|(i, node)| {
                node.is_none() || (self.links[i].conn.is_some() && self.links[i].strays.is_empty())
            })
        {
            self.doubt = false;
            self.update_all_usable();
        }
    }

    fn update_all_usable(&mut self) {
        for i in 0..self.nodes.len() {
            self.update_usable(NodeIdx(i as u32));
        }
    }

    /// Takes a node out of service.
    pub(super) fn take_out(
        &mut self,
        node: NodeIdx,
        admin: NodeAdmin,
        text: String,
        uid: u32,
        silent: bool,
    ) {
        // A generic drain, a timeout or DOWN must not let ReturnToService
        // or a later RESUME bypass a pending or failed qualification.
        let current = self.st.nodes[node.idx()].status.admin;
        let admin = if matches!(current, NodeAdmin::Soak | NodeAdmin::Quarantine)
            && matches!(admin, NodeAdmin::Down | NodeAdmin::Drain)
        {
            NodeAdmin::Quarantine
        } else {
            admin
        };
        if !silent
            && matches!(
                admin,
                NodeAdmin::Down | NodeAdmin::Drain | NodeAdmin::Quarantine
            )
        {
            self.interrupt_restart(node);
        }
        let name = &self.st.node_names[node.idx()];
        self.log(format!("node {name} is now {admin:?}: {text}"));
        let reason = Some(NodeReason {
            text,
            uid,
            at: self.now,
            silent,
        });
        let status = NodeStatus { admin, reason };
        self.set_node_status(node, status);
        self.update_usable(node);
    }

    /// Updates a node's administrative status, closing any open out-of-service
    /// history span when its category changes and notifying edge-triggered
    /// node triggers.
    pub(super) fn set_node_status(&mut self, node: NodeIdx, status: NodeStatus) {
        let old_admin = self.st.nodes[node.idx()].status.admin;
        let new_kind = crate::node_history::NodeSpanKind::from_admin(status.admin);
        if let Some(span) = self.st.node_spans.get(&node).cloned()
            && Some(span.kind) != new_kind
        {
            self.effect(Effect::NodeHistory(Box::new(
                crate::node_history::HistoryEntry::Node(crate::node_history::NodeSpan {
                    node: self.st.node_names[node.idx()].clone(),
                    kind: span.kind,
                    start: span.start,
                    end: self.now,
                    reason: span.reason,
                }),
            )));
        }
        self.emit(Event::NodeSet {
            node,
            status: status.clone(),
            at: Some(self.now),
        });
        self.observe_node_transition(node, old_admin, status.admin);
    }

    /// Gives a node no new jobs, unless it gets none already.
    fn drain(&mut self, node: NodeIdx, why: String) {
        if matches!(
            self.st.nodes[node.idx()].status.admin,
            NodeAdmin::Up | NodeAdmin::Soak
        ) || self
            .st
            .reboots
            .get(&node)
            .is_some_and(|r| r.phase != crate::reboot::Phase::Blocked)
        {
            self.take_out(node, NodeAdmin::Drain, why, 0, false);
        }
    }

    /// Runs that hold resources on a node.
    fn runs_on(&self, node: NodeIdx) -> Vec<Run> {
        self.jobs_on(node)
            .filter_map(|id| self.st.jobs.get(id))
            .map(|j| j.run())
            .collect()
    }

    /// Ends everything on a node that was taken down. If the node still answers, its jobs are
    /// ended properly; otherwise they are given up.
    pub(super) fn fail_node(&mut self, node: NodeIdx, why: &str) {
        let answers = self.links[node.idx()].conn.is_some();
        for run in self.runs_on(node) {
            match self.job(run.job) {
                Some(job) if answers => {
                    if job.ending.is_none() {
                        self.end(&job, EndCause::NodeFail);
                    }
                }
                _ => self.lost(node, run, why),
            }
        }
    }

    /// Concludes that a run is over on a node that cannot say so itself.
    fn lost(&mut self, node: NodeIdx, run: Run, why: &str) {
        let report = Report {
            run,
            end: NodeEnd::Lost,
            note: Some(why.into()),
            ..Report::default()
        };
        self.node_done(node, report);
    }

    pub(super) fn hello(&mut self, conn: ConnId, hello: NodeHello) {
        let node = self.node_ids.get(&hello.name).copied();
        let Some((node, cfg)) = node.and_then(|n| Some((n, self.nodes[n.idx()].clone()?))) else {
            let why = format!("node {} is not in the configuration", hello.name);
            self.log(format!("turned a node away: {why}"));
            self.effect(Effect::Refuse(conn, why));
            return;
        };
        if self.links[node.idx()].latest > Some(conn) {
            // Its daemon has started again since it said this, and has overtaken it.
            let why = "the node has connected again since".into();
            self.effect(Effect::Refuse(conn, why));
            return;
        }
        self.invalidate_soak(node);
        let record = &self.st.nodes[node.idx()];
        let short = shortfall(&cfg, &hello.hardware);
        if !self.cfg.params.node.gpu_pools.is_empty() {
            self.sched.mps_sample(node, self.now, None);
        }
        let rebooted = record
            .hardware
            .as_ref()
            .is_some_and(|h| h.booted != hello.hardware.booted);
        let records_lost = if record.seen.is_some() && record.epoch != hello.epoch {
            Some("the node lost its records")
        } else {
            // It does not wait for its disk before it starts a job, so what it knew just before
            // it lost power may be gone.
            rebooted.then_some("the node rebooted")
        };
        self.emit(Event::NodeSeen {
            node,
            hardware: Arc::new(hello.hardware),
            epoch: hello.epoch,
            at: self.now,
        });
        self.update_topology(node);
        // A replacement link may overtake the disconnect. A measurement from the
        // previous daemon says nothing about who occupies the device now.
        self.set_placement(node, None);
        self.links[node.idx()].low_clocks.clear();
        self.forget_pressure(node);
        self.sched.set_offers(node, &[]);
        let link = &mut self.links[node.idx()];
        link.gpus = None;
        link.health = None;
        (link.conn, link.latest) = (Some(conn), Some(conn));
        link.resting_until = self.now;
        self.effect(Effect::Accept(conn, node));
        self.welcome(node);

        let status = self.st.nodes[node.idx()].status.clone();
        let returns = match self.cfg.params.return_to_service {
            0 => false,
            1 => status.reason.as_ref().is_some_and(|r| r.silent),
            _ => true,
        };
        if self.reboot_returned(node, short.as_deref()) {
            // A fresh boot remains unavailable until the site check succeeds.
        } else if let Some(text) = short {
            if matches!(status.admin, NodeAdmin::Up | NodeAdmin::Soak) {
                self.take_out(node, NodeAdmin::Drain, text, 0, false);
            }
        } else if rebooted && status.admin == NodeAdmin::Up && self.cfg.params.return_to_service < 2
        {
            let why = "Node unexpectedly rebooted".into();
            self.take_out(node, NodeAdmin::Down, why, 0, false);
        } else if self.cfg.params.node.soak.is_some()
            && (status.admin == NodeAdmin::Up || (status.admin == NodeAdmin::Down && returns))
        {
            self.enter_soak(node, 0);
        } else if status.admin == NodeAdmin::Down && returns {
            self.set_node_status(node, NodeStatus::default());
        }
        self.reconcile(node, &hello.running, hello.finished, records_lost);
        self.update_usable(node);
    }

    /// Brings the controller's and a node's idea of what runs there into agreement.
    fn reconcile(
        &mut self,
        node: NodeIdx,
        running: &[Run],
        finished: Vec<Report>,
        records_lost: Option<&str>,
    ) {
        for report in finished {
            self.report(node, report);
        }
        let expected = self.runs_on(node);
        // Runs the controller has given up, or never knew.
        let strays: Vec<Run> = (running.iter().filter(|r| !expected.contains(r)))
            .copied()
            .collect();
        for &run in &strays {
            let cause = EndCause::Cancelled(0);
            self.effect(Effect::ToNode(node, CtlMsg::End { run, cause }));
        }
        self.links[node.idx()].strays = strays;
        for run in expected {
            let Some(job) = self.job(run.job) else {
                continue;
            };
            let ending = job.ending.as_ref().map(|e| e.cause);
            if running.contains(&run) {
                self.prepared.insert(run);
            }
            match (running.contains(&run), ending) {
                (true, None) => self.tell_again(node, &job),
                // The order to end it may have been lost.
                (true, Some(cause)) => {
                    self.effect(Effect::ToNode(node, CtlMsg::End { run, cause }));
                }
                (false, _) if let Some(why) = records_lost => self.lost(node, run, why),
                // A node that is down takes no orders, so what it never got is gone.
                (false, None)
                    if matches!(
                        self.st.nodes[node.idx()].status.admin,
                        NodeAdmin::Down | NodeAdmin::Soak | NodeAdmin::Quarantine
                    ) =>
                {
                    self.lost(node, run, "the node is down");
                }
                // The node records a run before it starts it, and forgets it only after a
                // confirmation that was never sent. So it never got the order to launch.
                (false, None) => self.launch_again(node, &job),
                (false, Some(cause)) => self.node_done(node, Report::never_ran(run, cause)),
            }
        }
        // Signals that came while it was away, for what it still has or has just been sent.
        let runs = self.runs_on(node);
        for msg in std::mem::take(&mut self.links[node.idx()].owed) {
            if matches!(&msg, CtlMsg::Signal { run, .. } if runs.contains(run)) {
                self.effect(Effect::ToNode(node, msg));
            }
        }
    }

    fn launch_again(&mut self, node: NodeIdx, job: &crate::job::Job) {
        let Some(alloc) = &job.alloc else {
            return;
        };
        if let Some(rank) = alloc.nodes.iter().position(|a| a.node == node) {
            // An earlier controller may have ended before that was done.
            self.prepare(job);
            let (rank, info) = (rank as u32, self.run_info(job, alloc));
            self.effect(Effect::Launch { node, rank, info });
            if job.suspended.is_some() {
                let (run, on) = (job.run(), true);
                self.effect(Effect::ToNode(node, CtlMsg::Freeze { run, on }));
            }
        }
    }

    /// Orders that change a run may have been lost with the old connection. The node may
    /// have had them, so they say how things are rather than what changed.
    fn tell_again(&mut self, node: NodeIdx, job: &crate::job::Job) {
        let (run, limit) = (job.run(), job.limit);
        let on = job.suspended.is_some();
        self.effect(Effect::ToNode(node, CtlMsg::Limit { run, limit }));
        self.effect(Effect::ToNode(node, CtlMsg::Freeze { run, on }));
    }

    fn report(&mut self, node: NodeIdx, report: Report) {
        let run = report.run;
        self.node_done(node, report);
        // Current or stale, the node may forget it: it is stored now or never mattered.
        self.effect(Effect::ToNode(node, CtlMsg::Confirm(run)));
        let strays = &mut self.links[node.idx()].strays;
        if let Some(i) = strays.iter().position(|r| *r == run) {
            strays.swap_remove(i);
            // The welcome probe may have found the stale process alive.
            // Its terminal report alone cannot release backing.
            self.check_memory_release(node);
            self.update_usable(node);
        }
    }

    /// How many units of each device guests can have together whoever holds them, which is none
    /// if an owner does not lend, and whether its owners let guests compute.
    fn lendable(&self, node: NodeIdx, report: &GpuReport) -> Vec<(u32, bool)> {
        let Some(cfg) = &self.nodes[node.idx()] else {
            return Vec::new();
        };
        let jobs = self.jobs_on(node).filter_map(|id| self.st.jobs.get(id));
        let jobs: Vec<_> = jobs.collect();
        let mut measurements = BTreeMap::new();
        for run in &report.runs {
            if measurements.insert(run.run, &run.memory).is_some() {
                return Vec::new();
            }
        }
        let device = |(i, state): (usize, &Option<GpuState>)| {
            let gpu = (*state)?;
            let parts = cfg.devices.get(i)?.units;
            let mut known = 0_u64;
            let mut taken = self.cfg.params.node.spare_margin_mb;
            for job in &jobs {
                let alloc = job.alloc.as_ref()?;
                let here = alloc.nodes.iter().filter(|a| a.node == node);
                let held = here.flat_map(|a| &a.devices);
                let held = held.filter(|d| usize::from(d.device) == i);
                let units: u32 = held.map(|d| d.units).sum();
                if units == 0 {
                    continue;
                }
                if !alloc.guest && !self.lends(job) {
                    return Some((0, gpu.quiet));
                }
                // Subtract usage only for this attempt's actual allocation on this
                // node. Strays and old attempts still occupy physical memory.
                let mut samples = measurements
                    .get(&job.run())
                    .into_iter()
                    .flat_map(|r| r.iter())
                    .filter(|m| usize::from(m.device) == i);
                let memory = samples.next();
                if samples.next().is_some() {
                    return None;
                }
                if let Some(m) = memory {
                    known = known.saturating_add(m.used_mb);
                }
                let peak = memory.map(|m| m.peak_mb.max(m.used_mb));
                let promised = crate::shares::allowance(gpu.mem_mb, parts, units);
                let settled =
                    (job.start).is_some_and(|at| at + self.cfg.params.lend_after <= self.now);
                taken = taken.saturating_add(match peak {
                    // Only what it takes beyond its share.
                    peak if alloc.guest => peak.unwrap_or(0).saturating_sub(promised),
                    Some(peak) if settled => peak,
                    peak => promised.max(peak.unwrap_or(0)),
                });
            }
            let others = gpu.used_mb.saturating_sub(known);
            let free = gpu.mem_mb.saturating_sub(others).saturating_sub(taken);
            Some((crate::shares::offer(gpu.mem_mb, parts, free), gpu.quiet))
        };
        let devices = report.devices.iter().enumerate();
        devices.map(|d| device(d).unwrap_or_default()).collect()
    }

    /// Ends a run that has used none of its GPUs, on any of its nodes, for longer than its
    /// partition allows.
    fn end_if_idle(&mut self, run: Run) {
        let job = self.job(run.job);
        // A report may name a run that is over: a node that was given up may still have it.
        let live = |j: &Arc<Job>| j.run() == run && j.ending.is_none() && j.holds_resources();
        let Some(job) = job.filter(live) else {
            return;
        };
        let Some(sharing) = self.partition_of(&job).map(|p| p.sharing) else {
            return;
        };
        let limit = sharing.idle_end;
        let threshold = sharing
            .idle_warn
            .or_else(|| limit.map(|end| Span((end.0 / 2).max(1))));
        let previous = job.work.as_ref().and_then(|w| w.idle_warning);
        if threshold.is_none() && previous.is_none() {
            return;
        }
        let Some(alloc) = &job.alloc else { return };
        let idle = |a: &NodeAlloc| {
            let link = &self.links[a.node.idx()];
            let mut runs = link.gpus.as_ref()?.runs.iter().filter(|r| r.run == run);
            let sample = runs.next()?;
            if runs.next().is_some() {
                return None;
            }
            crate::work::idle_sample(
                self.now - link.gpu_observed,
                sample.idle,
                sample.busy,
                sample.frozen,
            )
        };
        let observed = alloc
            .nodes
            .iter()
            .filter(|a| !a.devices.is_empty())
            .map(idle)
            .reduce(|a, b| Some(a?.min(b?)))
            .flatten()
            .filter(|_| job.suspended.is_none());
        let warning = observed
            .zip(threshold)
            .filter(|(quiet, after)| quiet >= after)
            .map(|(observed, threshold)| crate::work::IdleWarning {
                at: self.now,
                observed,
                threshold,
                limit,
            });
        let changed =
            previous.map(|w| (w.threshold, w.limit)) != warning.map(|w| (w.threshold, w.limit));
        if changed {
            let mut work = job.work.clone().unwrap_or_default();
            work.idle_warning = warning;
            self.record_work(
                run,
                work,
                warning.map_or(crate::work::Notice::IdleCleared, crate::work::Notice::Idle),
            );
        }
        if observed.zip(limit).is_some_and(|(quiet, end)| quiet >= end) {
            self.log(format!("reclaiming idle GPUs of job {}", job.id));
            if job.spec.save_and_yield {
                let mut work = job.work.clone().unwrap_or_default();
                work.idle_warning = previous.filter(|_| !changed).or(warning);
                work.reclaimed = Some(run.attempt);
                self.record_work(run, work, crate::work::Notice::Reclaimed);
                self.end(&job, EndCause::Yield);
            } else {
                self.end(&job, EndCause::GpuIdle);
            }
        }
    }

    pub(super) fn set_placement(&mut self, node: NodeIdx, sample: Option<crate::pressure::Sample>) {
        let timer = Timer::Placement(node);
        if let Some((at, _)) = self.links[node.idx()].placement.take() {
            self.timers.remove(&(at, timer));
        }
        let current =
            sample.filter(|s| self.cfg.params.node.placement_meter.is_some() && s.valid());
        self.observe_power(node, current.as_ref());
        if let Some(s) = &current {
            let expires = self.now + Span::from_secs(8);
            self.links[node.idx()].placement = Some((expires, Box::new(s.clone())));
            self.timer(expires, timer);
        }
        self.sched.placement_sample(node, current);
    }

    pub(super) fn node_msg(&mut self, node: NodeIdx, msg: NodeMsg) {
        match msg {
            // A delivery receipt is private to the controller's transport.
            NodeMsg::CancelSeen(_) => {}
            NodeMsg::MemoryReleased(run) => {
                if self.st.backing.get(&node).is_some_and(|h| {
                    h.run == run && h.returning && self.st.nodes[node.idx()].epoch == h.epoch
                }) {
                    self.emit(Event::MemoryReleased(node, run));
                    self.last_memory_release = self.st.applied;
                    if let Some((at, old)) = self.links[node.idx()].memory_retry.take() {
                        self.timers.remove(&(at, Timer::MemoryRelease(node, old)));
                    }
                    self.sched.memory_barriers(&self.st);
                    self.update_usable(node);
                }
            }
            NodeMsg::RebootResult(ticket, check, ok) => self.reboot_result(node, ticket, check, ok),
            NodeMsg::Probe(reply) => self.probe_reply(node, reply),
            NodeMsg::Health(trigger, sample) => self.health_check(node, trigger, sample),
            NodeMsg::Report(report) => {
                if report.end == NodeEnd::Lost {
                    self.rest(node);
                }
                self.report(node, *report);
            }
            NodeMsg::Unkillable(run) => {
                let name = &self.st.node_names[node.idx()];
                self.log(format!(
                    "processes of job {} on {name} survive SIGKILL",
                    run.job
                ));
                self.drain(node, "Kill task failed".into());
            }
            NodeMsg::Unfit(why) => self.drain(node, why),
            NodeMsg::GpuProfiles(measured) => self.observe_gpus(node, &measured),
            NodeMsg::Placement(sample) => self.set_placement(node, sample),
            NodeMsg::Reclaim(run) => {
                // Keep the local, time-critical eviction independent of the
                // round trip. Open the same checkpoint window on all peers.
                if let Some(job) = self.job(run.job)
                    && job.run() == run
                    && job.ending.is_none()
                    && job.spec.save_and_yield
                    && self.on_node[node.idx()].contains(&run.job)
                    && job.alloc.as_ref().is_some_and(|a| {
                        a.guest
                            && a.nodes
                                .iter()
                                .any(|grant| grant.node == node && !grant.devices.is_empty())
                    })
                {
                    self.end(&job, EndCause::Yield);
                }
            }
            NodeMsg::Delayed(run, symptom) => {
                if !matches!(symptom, crate::work::Symptom::Clock(..)) {
                    self.warn_slow(node, run, symptom);
                }
            }
            NodeMsg::Direct(run) => {
                if let Some(job) = self.job(run.job)
                    && job.run() == run
                    && job.ending.is_none()
                    && self.on_node[node.idx()].contains(&run.job)
                {
                    self.launch_again(node, &job);
                }
            }
            NodeMsg::Gpus(mut report) => {
                self.warn_clocks(node, &mut report);
                if !self.cfg.params.node.gpu_pools.is_empty()
                    && self.node_config(node).is_some_and(|n| {
                        n.devices
                            .iter()
                            .any(|d| d.shared_as.as_deref() == Some("mps"))
                    })
                {
                    let sample = self
                        .node_config(node)
                        .filter(|n| n.devices.len() == report.devices.len())
                        .map(|_| report.devices.as_slice());
                    if let Some(next) = self.sched.mps_sample(node, self.now, sample) {
                        self.timer(next, Timer::Mps(node));
                    }
                }
                let offers = self.lendable(node, &report);
                self.sched.set_offers(node, &offers);
                let slowed = report.devices.iter().flatten().any(|d| d.slowed);
                let slowed = report.devices.iter().filter(|_| slowed);
                let slowed = slowed.map(|d| d.is_some_and(|d| d.slowed));
                self.sched.set_slowed(node, slowed.collect());
                let runs: Vec<_> = report.runs.iter().map(|r| (r.run, r.frozen)).collect();
                self.links[node.idx()].gpus = Some(report);
                self.links[node.idx()].gpu_observed = self.now;
                for (run, frozen) in runs {
                    self.guest_pause(node, run, frozen);
                    self.end_if_idle(run);
                }
            }
            NodeMsg::Vitals { free_mem_mb, load } => {
                let link = &mut self.links[node.idx()];
                link.free_mem_mb = free_mem_mb;
                link.load = load;
            }
        }
    }
}
