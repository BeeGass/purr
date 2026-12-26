//! The node daemons: their registration, what is sent to them, and the controller's hooks,
//! which a launch waits for.

use std::io;
use std::sync::Arc;

use purr_core::ids::{ConnId, NodeIdx};
use purr_core::job::{Exit, Job, NodeEnd};
use purr_core::machine::Input;
use purr_core::msg::{
    CtlMsg, JobSel, Launch, NodeHello, NodeMsg, Report, Request, RunInfo, SignalScope,
};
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
        let conn = ConnId(id);
        self.handle(Input::Hello { conn, hello }, "node registration");
        let node = self.core.state().node(&name);
        let node = node.filter(|n| self.core.link(*n).and_then(|l| l.conn) == Some(conn));
        if let Some(peer) = self.peers.get_mut(&id) {
            // If it is turned away, the order to say why is on its way.
            peer.role = node.map_or(Is::TurnedAway, Is::Node);
        }
    }

    /// Takes a connection out of the loop for the tunnel to carry it on.
    pub(crate) fn take_step(&mut self, id: u64) -> Option<(Cred, Endpoint)> {
        let peer = self.forget_peer(id)?;
        match peer.role {
            Is::Step(cred) => Some((cred, peer.end)),
            _ => None,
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

    fn send_node(&mut self, node: NodeIdx, message: &CtlMsg) {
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
            _ => {}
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
        match self.job_files(&info, rank) {
            Ok((script, env)) => {
                let launch = Launch {
                    info,
                    rank,
                    script,
                    env,
                };
                self.send_node(node, &CtlMsg::Launch(Box::new(launch)));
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
            _ => None,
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
            kind,
            run: job.run(),
            scripts: scripts.iter().cloned().collect(),
            env: hooks::environment(kind, job, &self.core, commands, run_dir),
        });
    }

    /// A failed prolog sends a batch job back to the queue on hold, so that a broken prolog
    /// does not spin, and cancels an interactive one.
    pub(super) fn hook_done(&mut self, done: Finished) {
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
        let job = self.core.state().jobs.get(done.run.job);
        let Some(job) = job.filter(|j| j.attempt == done.run.attempt && j.end.is_none()) else {
            return;
        };
        let jobs = vec![JobSel::job(job.id)];
        let requeue = job
            .spec
            .requeue
            .unwrap_or(self.core.config().params.requeue);
        let request = if job.spec.kind == JobKind::Batch && requeue {
            Request::Requeue {
                jobs,
                hold: true,
                incomplete: false,
            }
        } else {
            Request::Cancel {
                jobs,
                signal: None,
                scope: SignalScope::default(),
            }
        };
        // As root, to whom nothing is refused. There is no connection to answer.
        self.inbox.push(Input::Request {
            conn: ConnId(0),
            caller: Cred::default().into(),
            request,
        });
    }
}
