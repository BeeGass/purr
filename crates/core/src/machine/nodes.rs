//! Nodes that come, go and report.

use std::sync::Arc;

use super::{Core, Effect, Timer};
use crate::cluster::{CountConfig, NodeAdmin, NodeConfig};
use crate::event::Event;
use crate::ids::{ConnId, NodeIdx, Run};
use crate::job::{EndCause, Job, NodeAlloc, NodeEnd};
use crate::msg::{
    CtlMsg, FoundGpu, GpuReport, GpuState, Hardware, NodeHello, NodeMsg, NodeReason, NodeStatus,
    Report,
};
use crate::sched::Spot;
use crate::time::Span;

/// How long a node that went away is expected back any moment, so that jobs hear that they wait
/// for resources and not that something is broken. Its daemon is started again in less.
const MISSED: Span = Span::from_secs(10);

/// Compares a node with its configuration. More than configured is fine.
fn shortfall(cfg: &NodeConfig, hw: &Hardware) -> Option<String> {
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
fn spots(cfg: &NodeConfig, found: &[FoundGpu]) -> Vec<Spot> {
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
    let which: Vec<Option<usize>> = which.collect();
    let spot = |at: &Option<usize>| {
        let Some(gpu) = at.and_then(|at| found.get(at)) else {
            return Spot::default();
        };
        let link = |other: &Option<usize>| other.and_then(|o| gpu.links.get(o)).copied();
        Spot {
            cores: gpu.cores.clone(),
            links: which.iter().map(|o| link(o).unwrap_or(0)).collect(),
        }
    };
    which.iter().map(spot).collect()
}

impl Core {
    pub(super) fn is_link(&self, conn: ConnId, node: NodeIdx) -> bool {
        self.link(node).and_then(|l| l.conn) == Some(conn)
    }

    pub(super) fn is_usable(&self, node: NodeIdx) -> bool {
        self.nodes[node.idx()].is_some()
            && self.links[node.idx()].conn.is_some()
            && self.links[node.idx()].resting_until <= self.now
            && self.links[node.idx()].strays.is_empty()
            && self.st.nodes[node.idx()].status.admin == NodeAdmin::Up
            && !self.unsettled.contains_key(&node)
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
        let jobs = self.jobs_on(node).filter_map(|id| self.st.jobs.get(id));
        let held = jobs.filter_map(|j| j.alloc.as_ref()).flat_map(|a| &a.nodes);
        for a in held.filter(|a| a.node == node) {
            mem += a.mem_mb;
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
    pub fn node_status(&self, node: NodeIdx) -> NodeStatus {
        let record = self.st.nodes.get(node.idx());
        let status = record.map(|r| r.status.clone()).unwrap_or_default();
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
        let welcome = CtlMsg::Welcome {
            node,
            cluster: self.cfg.name.clone(),
            params: Box::new(self.cfg.params.node.clone()),
        };
        self.effect(Effect::ToNode(node, welcome));
    }

    /// Tells the scheduler where things sit in a node.
    pub(super) fn update_topology(&mut self, node: NodeIdx) {
        let hardware = self.st.nodes[node.idx()].hardware.clone();
        let (Some(hardware), Some(cfg)) = (hardware, &self.nodes[node.idx()]) else {
            return;
        };
        let spots = spots(cfg, &hardware.gpus);
        self.sched.set_caches(node, hardware.caches.clone());
        self.sched.set_spots(node, spots);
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
        let link = &mut self.links[node.idx()];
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
        if configured && self.st.nodes[node.idx()].status.admin != NodeAdmin::Down {
            self.take_out(node, NodeAdmin::Down, "Not responding".into(), 0, true);
        }
        self.fail_node(node, "the node stopped responding");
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
        let name = &self.st.node_names[node.idx()];
        self.log(format!("node {name} is now {admin:?}: {text}"));
        let reason = Some(NodeReason {
            text,
            uid,
            at: self.now,
            silent,
        });
        let status = NodeStatus { admin, reason };
        self.emit(Event::NodeSet { node, status });
        self.update_usable(node);
    }

    /// Gives a node no new jobs, unless it gets none already.
    fn drain(&mut self, node: NodeIdx, why: String) {
        if self.st.nodes[node.idx()].status.admin == NodeAdmin::Up {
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
        let record = &self.st.nodes[node.idx()];
        let short = shortfall(&cfg, &hello.hardware);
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
        let link = &mut self.links[node.idx()];
        (link.conn, link.latest) = (Some(conn), Some(conn));
        link.resting_until = self.now;
        self.effect(Effect::Accept(conn, node));
        self.welcome(node);

        let status = &self.st.nodes[node.idx()].status;
        let returns = match self.cfg.params.return_to_service {
            0 => false,
            1 => status.reason.as_ref().is_some_and(|r| r.silent),
            _ => true,
        };
        if let Some(text) = short {
            if status.admin == NodeAdmin::Up {
                self.take_out(node, NodeAdmin::Drain, text, 0, false);
            }
        } else if status.admin == NodeAdmin::Down && returns {
            let status = NodeStatus::default();
            self.emit(Event::NodeSet { node, status });
        } else if rebooted && status.admin == NodeAdmin::Up && self.cfg.params.return_to_service < 2
        {
            let why = "Node unexpectedly rebooted".into();
            self.take_out(node, NodeAdmin::Down, why, 0, false);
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
                (false, None) if self.st.nodes[node.idx()].status.admin == NodeAdmin::Down => {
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
        let device = |(i, state): (usize, &Option<GpuState>)| {
            let gpu = (*state)?;
            let unit = gpu.mem_mb / u64::from(cfg.devices.get(i)?.units.max(1));
            // What is in use already beside the jobs, by a display for example.
            let known = report.runs.iter().flat_map(|r| &r.memory);
            let known = known.filter(|m| usize::from(m.device) == i);
            let known = known.map(|m| m.used_mb).fold(0, u64::saturating_add);
            let others = gpu.used_mb.saturating_sub(known);
            let mut taken = others.saturating_add(self.cfg.params.node.spare_margin_mb);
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
                let mut usage = report.runs.iter().filter(|r| r.run == job.run());
                let memory = usage.next().and_then(|r| {
                    let mut on = r.memory.iter();
                    on.find(|m| usize::from(m.device) == i)
                });
                let peak = memory.map(|m| m.peak_mb.max(m.used_mb));
                let promised = u64::from(units).saturating_mul(unit);
                let settled =
                    (job.start).is_some_and(|at| at + self.cfg.params.lend_after <= self.now);
                taken = taken.saturating_add(match peak {
                    // Only what it takes beyond its share.
                    peak if alloc.guest => peak.unwrap_or(0).saturating_sub(promised),
                    Some(peak) if settled => peak,
                    peak => promised.max(peak.unwrap_or(0)),
                });
            }
            let free = gpu.mem_mb.saturating_sub(taken);
            Some((free.checked_div(unit)? as u32, gpu.quiet))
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
        let most = self.partition_of(&job).and_then(|p| p.sharing.idle_end);
        let (Some(most), Some(alloc)) = (most, &job.alloc) else {
            return;
        };
        let idle = |a: &NodeAlloc| {
            let report = self.links[a.node.idx()].gpus.as_ref();
            let mut runs = report.into_iter().flat_map(|r| &r.runs);
            runs.any(|r| r.run == run && r.idle >= most)
        };
        let mut with_gpus = alloc.nodes.iter().filter(|a| !a.devices.is_empty());
        if job.suspended.is_none() && with_gpus.all(idle) {
            self.log(format!("job {} has not used its GPUs and is ended", job.id));
            self.end(&job, EndCause::GpuIdle);
        }
    }

    pub(super) fn node_msg(&mut self, node: NodeIdx, msg: NodeMsg) {
        match msg {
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
            NodeMsg::Gpus(report) => {
                let offers = self.lendable(node, &report);
                self.sched.set_offers(node, &offers);
                let slowed = report.devices.iter().flatten().any(|d| d.slowed);
                let slowed = report.devices.iter().filter(|_| slowed);
                let slowed = slowed.map(|d| d.is_some_and(|d| d.slowed));
                self.sched.set_slowed(node, slowed.collect());
                let runs: Vec<Run> = report.runs.iter().map(|r| r.run).collect();
                self.links[node.idx()].gpus = Some(report);
                for run in runs {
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
