//! Faults and configuration changes while the history runs, and afterwards an operator
//! who puts everything right so that the last promises can be checked.

use purr_core::cluster::{NodeAdmin, PartitionState, PriorityWeights};
use purr_core::ids::JobId;
use purr_core::job::{JobState, Reason};
use purr_core::machine::Input;
use purr_core::msg::{NodeMsg, NodeTarget, Request};
use purr_core::spec::{JobKind, MemReq};
use purr_core::time::Span;

use super::client::{Role, cred};
use super::setup::{TROUBLES, Trouble};
use super::{Action, Msg, World};

impl World<'_> {
    pub(super) fn fault(&mut self) {
        let (trouble, _) = TROUBLES[self.rng.weighted(&self.setup.troubles)];
        let n = self.rng.below(self.nodes.len() as u64) as usize;
        // Whatever breaks may rightly delay an owner that waits for guests.
        self.facts.held_up.clear();
        if self.rng.percent(15) {
            self.snapshot();
        }
        match trouble {
            Trouble::CtlCrash => self.crash_ctl(),
            Trouble::DaemonCrash => {
                if self.nodes[n].running {
                    self.count("daemon crashes");
                    self.note(|| format!("FAULT: the daemon of n{n} crashes"));
                    self.kill_daemon(n);
                    self.start_daemon_later(n);
                }
            }
            Trouble::Reboot => {
                let boots = self.nodes[n].boots;
                if !self.nodes[n].powered {
                } else if self.rng.percent(40) {
                    self.count("shutdowns");
                    self.note(|| format!("FAULT: n{n} shuts down"));
                    let mut out = Vec::new();
                    self.nodes[n].end_all(&mut out);
                    self.node_out(n, out);
                    let soon = Span(self.rng.range(0, 3_000));
                    self.later(soon, Action::PowerOff { node: n, boots });
                } else {
                    self.count("reboots");
                    self.note(|| format!("FAULT: n{n} loses its power"));
                    self.power_off(n, boots);
                }
            }
            Trouble::SpoolLoss => {
                if self.nodes[n].running {
                    self.count("spools lost");
                    self.note(|| format!("FAULT: n{n} loses its spool"));
                    self.kill_daemon(n);
                    self.nodes[n].lose_spool(&mut self.rng);
                    self.start_daemon_later(n);
                }
            }
            Trouble::BreakNodeLink => {
                if let Some(conn) = self.nodes[n].conn {
                    self.count("node links broken");
                    self.note(|| format!("FAULT: {conn} to n{n} breaks"));
                    self.break_wire(conn);
                }
            }
            Trouble::Partition => {
                if !self.nodes[n].cut_off {
                    self.count("partitions");
                    self.note(|| format!("FAULT: n{n} is cut off"));
                    self.nodes[n].cut_off = true;
                    if let Some(conn) = self.nodes[n].conn {
                        self.break_wire(conn);
                    }
                    let heals = self.outage();
                    self.later(heals, Action::Healed { node: n });
                }
            }
            Trouble::BreakClientLink => {
                let open: Vec<_> = self.clients.iter().filter_map(|c| c.conn).collect();
                if let Some(&conn) = self.rng.pick(&open) {
                    self.count("client links broken");
                    self.note(|| format!("FAULT: {conn} to a client breaks"));
                    self.break_wire(conn);
                }
            }
            Trouble::SlowLog => {
                self.count("slow disk");
                self.note(|| "FAULT: the log gets slow".into());
                self.slow_log_until = self.now + Span(self.rng.range(1_000, 30_000));
            }
            Trouble::Reconfigure => self.reconfigure(),
            Trouble::Degrade => {
                if self.nodes[n].running {
                    self.count("hardware degraded");
                    self.note(|| format!("FAULT: n{n} finds less memory"));
                    self.nodes[n].mem_reported = self.nodes[n].shape.mem_mb / 2;
                    self.kill_daemon(n);
                    self.start_daemon_later(n);
                    let repaired = self.outage();
                    self.later(repaired, Action::Restored { node: n });
                }
            }
            Trouble::ClientDies => {
                let sessions: Vec<usize> = (0..self.clients.len())
                    .filter(|i| {
                        let c = &self.clients[*i];
                        !c.done && matches!(c.role, Role::Session(_) | Role::Agent(_))
                    })
                    .collect();
                if let Some(&c) = self.rng.pick(&sessions) {
                    self.count("clients died");
                    self.note(|| format!("FAULT: client {c} dies"));
                    self.client_leaves(c);
                }
            }
            // The node itself says that it should get no new jobs.
            Trouble::Unfit => {
                let node = &self.nodes[n];
                if let Some(conn) = node.conn.filter(|_| node.running && node.welcomed) {
                    self.count("nodes that called themselves unfit");
                    self.note(|| format!("FAULT: n{n} finds itself unfit"));
                    let why = "something is wrong with it".to_owned();
                    self.send(conn, true, Msg::Node(NodeMsg::Unfit(why)));
                }
            }
            // The daemon is replaced by another version for a while: its jobs run on, and
            // it keeps knocking and being turned away.
            Trouble::Upgrade => {
                if self.nodes[n].running {
                    self.count("daemons of another version");
                    let until = self.now + Span(self.rng.range(1_000, 200_000));
                    self.note(|| format!("FAULT: n{n} runs another version for a while"));
                    self.nodes[n].outdated_until = until;
                    self.kill_daemon(n);
                    let life = self.nodes[n].life;
                    let soon = Span(self.rng.range(100, 3_000));
                    self.later(soon, Action::DaemonStart { node: n, life });
                }
            }
        }
    }

    /// Mostly short, sometimes long enough for the node to be given up.
    fn outage(&mut self) -> Span {
        Span(if self.rng.percent(60) {
            self.rng.range(100, 10_000)
        } else {
            self.rng.range(10_000, 240_000)
        })
    }

    pub(super) fn power_off(&mut self, n: usize, boots: u32) {
        if self.calm.is_none() && self.nodes[n].powered && self.nodes[n].boots == boots {
            if let Some(conn) = self.nodes[n].conn {
                self.break_wire(conn);
            }
            self.nodes[n].power_off();
            let off = self.outage();
            self.later(off, Action::PowerOn { node: n });
        }
    }

    fn kill_daemon(&mut self, n: usize) {
        if let Some(conn) = self.nodes[n].conn {
            self.peer_closes(conn);
        }
        self.nodes[n].stop_daemon();
    }

    fn start_daemon_later(&mut self, n: usize) {
        let delay = self.outage();
        let life = self.nodes[n].life;
        self.later(delay, Action::DaemonStart { node: n, life });
    }

    pub(super) fn power_on(&mut self, n: usize) {
        if !self.nodes[n].powered {
            self.nodes[n].power_on();
            self.note(|| format!("n{n}: powered on"));
            let life = self.nodes[n].life;
            let soon = Span(self.rng.range(0, 1_000));
            self.later(soon, Action::DaemonStart { node: n, life });
        }
    }

    pub(super) fn restore_hardware(&mut self, n: usize) {
        if self.nodes[n].mem_reported != self.nodes[n].shape.mem_mb {
            self.nodes[n].mem_reported = self.nodes[n].shape.mem_mb;
            self.note(|| format!("n{n}: has its memory again"));
            if self.nodes[n].running {
                self.kill_daemon(n);
                let life = self.nodes[n].life;
                self.later(Span(100), Action::DaemonStart { node: n, life });
            }
        }
    }

    /// Changes the configuration file and lets the controller read it.
    fn reconfigure(&mut self) {
        self.count("reconfigurations");
        let what = self.rng.weighted(&[1, 2, 2, 1, 1, 2, 1, 2, 2, 1, 2, 1]);
        let original = self.original.clone();
        let cfg = &mut self.config;
        let at = self.rng.below(cfg.nodes.len() as u64) as usize;
        let before = original.nodes.iter().find(|n| n.name == cfg.nodes[at].name);
        match what {
            0 => cfg.nodes.reverse(),
            1 => {
                let missing =
                    (original.nodes.iter()).find(|o| !cfg.nodes.iter().any(|n| n.name == o.name));
                if let Some(node) = missing {
                    cfg.nodes.push(node.clone());
                    if let Some(main) = cfg.partitions.iter_mut().find(|p| p.name == "main") {
                        main.nodes.push(node.name.clone());
                    }
                } else if cfg.nodes.len() > 1 {
                    let gone = cfg.nodes.remove(at).name;
                    for p in &mut cfg.partitions {
                        p.nodes.retain(|n| *n != gone);
                    }
                }
            }
            2 => {
                if let Some(o) = before {
                    cfg.nodes[at].mem_mb = if self.rng.percent(50) {
                        o.mem_mb
                    } else {
                        o.mem_mb / 3
                    };
                }
            }
            3 => {
                let units = if self.rng.percent(50) { 96 } else { 32 };
                for d in &mut cfg.nodes[at].devices {
                    d.units = units;
                }
            }
            4 => {
                if let Some(o) = before {
                    cfg.nodes[at].devices.clone_from(&o.devices);
                    if self.rng.percent(50) {
                        cfg.nodes[at].devices.pop();
                    }
                }
            }
            5 => {
                if let Some(main) = cfg.partitions.iter_mut().find(|p| p.name == "main") {
                    main.max_time = if self.rng.percent(50) {
                        Span::from_mins(24 * 60)
                    } else {
                        Span::from_mins(1)
                    };
                    main.state = if self.rng.percent(80) {
                        PartitionState::Up
                    } else {
                        PartitionState::Down
                    };
                    main.def_mem = self.rng.percent(80).then_some(MemReq::PerCpu(1536));
                }
            }
            6 => {
                if cfg.partitions.len() > 1 {
                    cfg.partitions.truncate(1);
                } else {
                    let others = original.partitions.iter().skip(1).cloned();
                    cfg.partitions.extend(others.map(|mut p| {
                        p.nodes.retain(|n| cfg.nodes.iter().any(|c| c.name == *n));
                        p
                    }));
                }
            }
            7 => {
                let p = &mut cfg.params;
                p.node_timeout = Span::from_secs(self.rng.range(10, 200));
                p.min_job_age = Span::from_secs(*self.rng.pick(&[0, 2, 30, 300]).unwrap_or(&300));
                p.return_to_service = self.rng.below(3) as u8;
                p.over_time = Span::from_secs(*self.rng.pick(&[0, 0, 20]).unwrap_or(&0));
            }
            8 => {
                let p = &mut cfg.params;
                p.requeue = self.rng.percent(60);
                p.max_requeue = self.rng.below(4) as u32;
                p.reserve_depth = *self.rng.pick(&[1, 2, 8, 100]).unwrap_or(&100);
                p.kill_invalid_dep = self.rng.percent(40);
            }
            9 => {
                cfg.params.weights = if cfg.params.weights == PriorityWeights::default() {
                    PriorityWeights {
                        age: 1000,
                        job_size: 500,
                        max_age: Span::from_mins(60),
                        ..PriorityWeights::default()
                    }
                } else {
                    PriorityWeights::default()
                };
            }
            10 => {
                if let Some(o) = before {
                    cfg.nodes[at].cores_per_socket = if self.rng.percent(50) {
                        o.cores_per_socket
                    } else {
                        o.cores_per_socket / 2
                    };
                }
            }
            _ => {
                if let Some(c) = cfg.nodes[at].counts.first_mut() {
                    c.count = 1 + self.rng.below(2) as u32;
                }
                let licenses = cfg.params.licenses.len() as u64;
                if licenses > 0 && self.rng.percent(60) {
                    let at = self.rng.below(licenses) as usize;
                    cfg.params.licenses[at].1 = 1 + self.rng.below(3) as u32;
                }
            }
        }
        if !cfg.params.budgets.is_empty() && (what == 6 || self.rng.percent(35)) {
            super::setup::budgets(cfg, &mut self.rng);
        }
        let cfg = self.config.clone();
        self.note(|| {
            format!(
                "FAULT: reconfigure ({what}), nodes {:?}",
                cfg.nodes
                    .iter()
                    .map(|n| (&n.name, n.mem_mb, n.devices.len()))
                    .collect::<Vec<_>>()
            )
        });
        self.input(Input::Configured(Box::new(cfg)));
    }

    /// Nothing breaks any more and nobody new comes. Whatever is broken is repaired.
    pub(super) fn calm_down(&mut self) {
        self.calm = Some(self.now);
        // Another configuration, and nodes that come back: everything is planned anew.
        self.facts.held_up.clear();
        self.slow_log_until = self.now;
        self.config = self.original.clone();
        for part in &mut self.config.partitions {
            // Nobody is kept out any more by account or QOS.
            part.allow_accounts.clear();
            part.deny_qos.clear();
        }
        self.note(|| "CALM: no more faults".into());
        for n in 0..self.nodes.len() {
            self.nodes[n].cut_off = false;
            self.nodes[n].outdated_until = self.now;
            if !self.nodes[n].powered {
                self.power_on(n);
            } else if !self.nodes[n].running {
                let life = self.nodes[n].life;
                self.later(Span(0), Action::DaemonStart { node: n, life });
            }
            self.restore_hardware(n);
            let mut out = Vec::new();
            let now = self.now;
            let longest = Span::from_mins(1);
            self.nodes[n].wind_down(now, &mut self.rng, longest, &mut out);
            self.node_out(n, out);
        }
        if self.ctl.is_none() {
            self.start_ctl();
        } else {
            let cfg = self.config.clone();
            self.input(Input::Configured(Box::new(cfg)));
        }
        self.later(Span::from_secs(5), Action::Tidy);
    }

    /// An operator releases, resumes and, where a job can never run, cancels.
    pub(super) fn tidy(&mut self) {
        // Again for a while, since a request that was on its way may set a limit again.
        let lately = (self.calm).is_some_and(|since| self.now - since < Span::from_mins(2));
        if self.setup.accounting && lately && self.ctl.is_some() {
            self.open_up();
        }
        let Some(ctl) = &self.ctl else {
            return self.later(Span::from_secs(30), Action::Tidy);
        };
        let core = &ctl.core;
        let st = core.state();
        let gres = |name: &str| st.gres(name);
        let node = |name: &str| st.node(name);
        let mut todo = Vec::new();
        for job in st.jobs.iter().filter(|j| j.end.is_none()) {
            if job.hold.is_some() {
                todo.push(Request::Release(vec![purr_core::msg::JobSel::job(job.id)]));
            }
            if job.state == JobState::Suspended {
                let jobs = vec![purr_core::msg::JobSel::job(job.id)];
                todo.push(Request::Suspend { jobs, on: false });
            }
            let hopeless = job.state == JobState::Pending
                && (job.reason == Reason::DependencyNeverSatisfied
                    // Its association is gone, and another of that name is not the same.
                    || job.reason == Reason::InvalidAccount
                    || super::check::licenses::never_licensed(core, job)
                    || !job.parts.iter().any(|p| {
                        let res = &job.spec.res;
                        let one = job.spec.kind == JobKind::Run;
                        let checked =
                            (core.scheduler()).check(*p, res, job.limit, one, &gres, &node);
                        matches!(checked, Ok(None))
                    }));
            if hopeless && job.hold.is_none() {
                todo.push(cancel(job.id));
            }
        }
        let resume: Vec<String> = (0..st.node_names.len())
            .filter(|i| st.nodes[*i].status.admin != NodeAdmin::Up)
            .filter(|i| {
                core.node_config(purr_core::ids::NodeIdx(*i as u32))
                    .is_some()
            })
            .map(|i| st.node_names[i].clone())
            .collect();
        if !resume.is_empty() {
            todo.push(Request::UpdateNode {
                nodes: resume,
                state: Some(NodeTarget::Resume),
                reason: None,
            });
        }
        for (i, name) in st.part_names.iter().enumerate() {
            let part = core.part_config(purr_core::ids::PartIdx(i as u16));
            if part.is_some_and(|p| p.state != PartitionState::Up) {
                let name = name.clone();
                let state = PartitionState::Up;
                todo.push(Request::UpdatePartition { name, state });
            }
        }
        // Whoever waits for one is cancelled the next time round.
        let reservations = st.reservations.keys().cloned();
        todo.extend(reservations.map(Request::Unreserve));
        for request in todo {
            self.add_client(cred(0).uid, Role::Once(Box::new(request)));
        }
        self.resume_scopes();
        self.later(Span::from_secs(30), Action::Tidy);
    }
}

fn cancel(job: JobId) -> Request {
    Request::Cancel {
        jobs: vec![purr_core::msg::JobSel::job(job)],
        signal: None,
        scope: purr_core::msg::SignalScope::Steps,
    }
}
