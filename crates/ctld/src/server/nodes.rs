//! The node daemons: their registration, what is sent to them, and the controller's hooks,
//! which a launch waits for.

use std::io;
use std::sync::Arc;

use purr_core::ids::{ConnId, NodeIdx};
use purr_core::job::{Exit, Job, NodeEnd};
use purr_core::machine::Input;
use purr_core::msg::{CtlMsg, Launch, NodeHello, NodeMsg, Report, RunInfo};
use purr_core::spec::{Cred, JobKind};
use purr_net::Endpoint;

use crate::hooks::{self, Finished, Hook, Kind};

use super::{Is, Server};

impl Server {
    pub(super) fn node_name(&self, node: NodeIdx) -> String {
        let name = self.core.state().node_names.get(node.idx());
        name.cloned().unwrap_or_default()
    }

    pub(super) fn node_hello(&mut self, id: u64, hello: Box<NodeHello>) {
        let name = hello.name.clone();
        if self.core.config().params.node.gpu_scrub.contains_key(&name)
            && !hello
                .version
                .ends_with(purr_core::gpu_scrub::VERSION_SUFFIX)
        {
            self.send(
                id,
                &CtlMsg::Refused("GpuScrub requires a cleanup-capable node".into()),
            );
            return self.close(id);
        }
        let cancel_capable = hello.version.ends_with(purr_core::msg::CANCEL_RELAY);
        let conn = ConnId(id);
        self.handle(Input::Hello { conn, hello }, "node registration");
        let node = self.core.state().node(&name);
        let node = node.filter(|n| self.core.link(*n).and_then(|l| l.conn) == Some(conn));
        if let Some(peer) = self.peers.get_mut(&id) {
            // If it is turned away, the order to say why is on its way.
            peer.role = node.map_or(Is::TurnedAway, Is::Node);
            if node.is_some() && cancel_capable {
                self.cancels.connected(id);
            }
        }
    }

    /// Takes a connection out of the loop for the tunnel to carry it on.
    pub(crate) fn take_step(&mut self, id: u64) -> Option<(Cred, Endpoint)> {
        let peer = self.forget_peer(id)?;
        match peer.role {
            Is::Step(cred) => Some((cred, peer.end)),
            Is::New
            | Is::Client(_)
            | Is::Foreign
            | Is::Arriving
            | Is::Node(_)
            | Is::Holder(_)
            | Is::Outdated
            | Is::TurnedAway
            | Is::Refused(_) => None,
        }
    }

    pub(super) fn accept_node(&mut self, id: u64, node: NodeIdx) {
        if !self.peers.contains_key(&id) {
            return;
        }
        let name = self.node_name(node);
        self.log.line(format_args!("node {name} registered"));
        if let Some(old) = self.nodes.insert(node, id).filter(|old| *old != id) {
            self.drop_peer(old, None);
        }
    }

    pub(super) fn send_node(&mut self, node: NodeIdx, message: &CtlMsg) {
        if let Some(&id) = self.nodes.get(&node) {
            self.send(id, message);
        }
    }

    /// Passes a message of the state machine to a node, except where the run it is about was
    /// never sent there because its prolog is not done.
    pub(super) fn forward(&mut self, node: NodeIdx, message: CtlMsg) {
        match message {
            CtlMsg::End { run, cause } if self.hooks.gated(run) => {
                if self.hooks.withdraw(node, run) {
                    // The node never heard of the run, so it is over there.
                    return self.report_for(node, Report::never_ran(run, cause));
                }
            }
            CtlMsg::Signal { run, .. } if self.hooks.gated(run) => {
                return self.hooks.keep(node, run, message);
            }
            CtlMsg::Freeze { run, .. } if self.hooks.gated(run) => return,
            CtlMsg::Limit { run, limit } if self.hooks.gated(run) => {
                return self.hooks.relimit(run, limit);
            }
            CtlMsg::End { run, cause } if self.defer_cancel(node, run, cause) => return,
            CtlMsg::Welcome { .. }
            | CtlMsg::Refused(_)
            | CtlMsg::Launch(_)
            | CtlMsg::End { .. }
            | CtlMsg::Signal { .. }
            | CtlMsg::Limit { .. }
            | CtlMsg::Freeze { .. }
            | CtlMsg::Confirm(_)
            | CtlMsg::Probe(_)
            | CtlMsg::AbortProbe(_)
            | CtlMsg::Seed(..)
            | CtlMsg::Invite { .. }
            | CtlMsg::ArmCancel(..)
            | CtlMsg::SpreadCancel(..)
            | CtlMsg::Reboot(_)
            | CtlMsg::CheckMemory(_) => {}
        }
        self.send_node(node, &message);
    }

    /// Tells the state machine, on a node's behalf, that a run is over there.
    fn report_for(&mut self, node: NodeIdx, report: Report) {
        // Without a connection the node's next registration settles it.
        if let Some(conn) = self.core.link(node).and_then(|l| l.conn) {
            let msg = NodeMsg::Report(Box::new(report));
            self.inbox.push(Input::Node { conn, node, msg });
        }
    }

    pub(super) fn launch(&mut self, node: NodeIdx, rank: u32, info: Arc<RunInfo>) {
        // What waited for a prolog, or for the disk, may have been given up meanwhile. A run
        // that is lost with its node gets no order to end, so its order to start must not go
        // out either.
        let job = self.core.state().jobs.get(info.run.job);
        let wanted = job.is_some_and(|j| {
            j.attempt == info.run.attempt && j.ending.is_none() && j.active.contains(rank as usize)
        });
        // A node that is not connected is told when it registers again.
        if !wanted || !self.nodes.contains_key(&node) {
            return;
        }
        if matches!(
            self.core.node_status(node).admin,
            purr_core::cluster::NodeAdmin::Soak | purr_core::cluster::NodeAdmin::Quarantine
        ) {
            // This launch may have been waiting for a prolog when the
            // machine was isolated. No shepherd has received it yet.
            return self.report_for(
                node,
                Report {
                    run: info.run,
                    end: NodeEnd::Lost,
                    note: Some("node entered quarantine before launch".into()),
                    ..Report::default()
                },
            );
        }
        if rank != 0
            && let Some((weak, width, digest)) = &self.launch_seed
            && weak.ptr_eq(&Arc::downgrade(&info))
        {
            // Only the original fan-out shares this Arc. A reissue after
            // reconnect or a timeout is always delivered directly.
            let msg = CtlMsg::Invite {
                run: info.run,
                rank,
                width: *width,
                digest: *digest,
            };
            let width = *width;
            self.send_node(node, &msg);
            self.arm_cancel(node, info.run, rank, width);
            return;
        }
        match self.job_files(&info, rank) {
            Ok((script, env)) => {
                let launch = Launch {
                    info,
                    rank,
                    script,
                    env,
                };
                let width = self.core.config().params.launch_tree;
                if rank == 0
                    && width > 0
                    && launch.info.peers.len() > usize::from(width)
                    && let Some(body) = purr_net::relay::material(&launch)
                {
                    self.launch_seed = Some((
                        Arc::downgrade(&launch.info),
                        width,
                        purr_net::relay::digest(&body),
                    ));
                    let run = launch.info.run;
                    self.cancels.prepare(&launch.info, &self.nodes);
                    self.send_node(node, &CtlMsg::Seed(Box::new(launch), width));
                    self.arm_cancel(node, run, rank, width);
                } else {
                    self.send_node(node, &CtlMsg::Launch(Box::new(launch)));
                }
            }
            Err(e) => {
                let note = format!("the job's script or environment cannot be read: {e}");
                self.log.line(format_args!("job {}: {note}", info.run.job));
                let report = Report {
                    run: info.run,
                    end: NodeEnd::BadJob,
                    exit: Exit { code: 1, signal: 0 },
                    note: Some(note),
                    ..Report::default()
                };
                self.report_for(node, report);
            }
        }
    }

    /// The script, on the first node of a batch job, and the environment.
    fn job_files(&self, info: &RunInfo, rank: u32) -> io::Result<(Option<Vec<u8>>, Vec<u8>)> {
        let script = match info.spec.script {
            Some(id) if rank == 0 && info.spec.kind == JobKind::Batch => Some(self.store.blob(id)?),
            _ => None, // exhaustive-ok: Option<BlobId> match with guard
        };
        Ok((script, self.store.blob(info.spec.env)?))
    }

    // --- hooks ------------------------------------------------------------------------

    pub(super) fn hook(&mut self, kind: Kind, job: &Job) {
        let params = &self.core.config().params;
        let scripts = match kind {
            Kind::Prolog => &params.ctld_prolog,
            Kind::Epilog => &params.ctld_epilog,
        };
        if scripts.is_empty() {
            return;
        }
        let (commands, run_dir) = (&self.options.commands, &self.options.run_dir);
        self.hooks.push(Hook {
            measured: (params.node.trace_phases && kind == Kind::Prolog)
                .then(|| (super::now(), std::time::Instant::now())),
            kind,
            run: job.run(),
            scripts: scripts.iter().cloned().collect(),
            env: hooks::environment(kind, job, &self.core, commands, run_dir),
        });
    }

    /// A failed prolog sends a batch job back to the queue on hold, so that a broken prolog
    /// does not spin, and cancels an interactive one.
    pub(super) fn hook_done(&mut self, done: Finished) {
        if let Some((at, clock)) = done.measured {
            self.core.measure(
                done.run,
                purr_core::trace::Kind::ControllerProlog,
                at,
                clock.elapsed().as_micros() as u64,
                done.failure.is_none(),
            );
        }
        if let Some(why) = &done.failure {
            let (hook, job) = (done.kind.name(), done.run.job);
            self.log
                .line(format_args!("{hook} of job {job} failed: {why}"));
        }
        if done.kind != Kind::Prolog {
            return;
        }
        // Runs that were lost get no order to end which would clear away what they left.
        let jobs = &self.core.state().jobs;
        self.hooks.forget(|run| {
            let job = jobs.get(run.job);
            job.is_none_or(|j| j.attempt != run.attempt || !j.holds_resources())
        });
        if done.failure.is_none() {
            // The order to stop it was not passed on while there was nothing to stop.
            let (run, on) = (done.run, true);
            let job = jobs.get(run.job).filter(|j| j.attempt == run.attempt);
            let suspended = job.is_some_and(|j| j.suspended.is_some());
            let (launches, signals) = self.hooks.open(run);
            for held in launches {
                let node = held.node;
                self.launch(node, held.rank, held.info);
                if suspended {
                    self.send_node(node, &CtlMsg::Freeze { run, on });
                }
            }
            for (node, signal) in signals {
                self.send_node(node, &signal);
            }
            return;
        }
        self.hooks.fail(done.run);
        self.inbox.push(Input::PrologFailed(done.run));
    }
}
