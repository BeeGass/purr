//! A step of an existing job: where it is asked for, and what is done once it may run.

use purr_core::hostlist;
use purr_core::msg::{JobSel, Request, RunInfo};
use purr_core::step::{StepNode, StepPart, ToStep};
use purr_core::view::JobFilter;

use super::{Mode, Session, unconfirmed, unreachable};
use crate::ctl::CtlError;
use crate::launch::{self, Halt, plugins};
use crate::srun::streams::Feed;

/// Whether the tasks of a step may get the descriptors of this process, which runs as `me`.
/// A task of somebody else's job would hold our terminal and could read what is typed on it.
/// Only root may start a step in the job of another user, so only root need ask whose it is.
fn may_pass(me: u32, owner: impl FnOnce() -> Option<u32>) -> bool {
    me != 0 || owner() == Some(me)
}

impl Session<'_> {
    /// False if the job is known not to have the node, from what its environment says.
    fn may_run_on(&self, node: &str) -> bool {
        let var = |name| std::env::var(name).ok();
        let ours = var("SLURM_JOB_ID").is_some_and(|j| j == self.job.to_string());
        let nodes = var("SLURM_JOB_NODELIST").filter(|_| ours);
        let nodes = nodes.and_then(|list| hostlist::expand(&list));
        nodes.is_none_or(|nodes| nodes.iter().any(|n| n == node))
    }

    /// Whose job it is, as far as the controller says.
    fn owner(&self) -> Option<u32> {
        let filter = JobFilter {
            jobs: vec![JobSel::job(self.job)],
            ..JobFilter::default()
        };
        let view = self.home.connect().and_then(|mut c| c.jobs(filter)).ok()?;
        let job = view.jobs.iter().find(|j| j.id == self.job)?;
        Some(job.spec.cred.uid)
    }

    /// Asks the node daemon of this host for a step, if the job may run on its node. False if
    /// there is no daemon to ask.
    pub(super) fn knock_here(&mut self) -> Result<bool, Halt> {
        let Mode::Step { request, .. } = &self.mode else {
            return Ok(false);
        };
        let Some(node) = self.local_node().filter(|n| self.may_run_on(n)) else {
            return Ok(false);
        };
        let Ok(daemon) = self.daemon() else {
            return Ok(false);
        };
        // Sure to be on this host only: asked for one node, or the job has one.
        let one = |name| std::env::var(name).is_ok_and(|n| n == "1");
        let ours = std::env::var("SLURM_JOB_ID").is_ok_and(|j| j == self.job.to_string());
        let alone = request.spec.nodes == Some(1)
            || ours && (one("SLURM_JOB_NUM_NODES") || one("SLURM_NNODES"));
        // Streams that this node may not get after all are not passed.
        let choice = &self.extras.nodes;
        let kept = choice.relative == 0
            && !choice.without.contains(&node)
            && (choice.only.is_empty() || choice.only.contains(&node));
        let knock = self.step_knock(request.clone());
        let me = rustix::process::getuid().as_raw();
        let streams = if kept && !self.relay() && may_pass(me, || self.owner()) {
            self.streams(alone)?
        } else {
            // Relayed through us, as from another host.
            if self.forwards_input() {
                self.feed = Some(Feed::new(None));
            }
            Vec::new()
        };
        let link = Self::link(Ok(daemon), &knock, &node, streams);
        self.links.push(link.map_err(unreachable(self.cmd, &node))?);
        Ok(true)
    }

    /// Asks the controller of the job's cluster where it runs. `why` is what the daemon of
    /// this host said, if it was asked first.
    pub(super) fn locate(&mut self, why: Option<String>) -> Result<(), Halt> {
        if let Mode::Step {
            located, refusal, ..
        } = &mut self.mode
        {
            *located = true;
            *refusal = why;
        }
        self.links.clear();
        self.feed = None;
        let job = self.job;
        let failed = |e: CtlError| unconfirmed(self.cmd, job, &e.to_string());
        let mut ctl = self.home.connect().map_err(failed)?;
        let reply = ctl.request(Request::Watch(job)).map_err(failed)?;
        self.adopt(ctl);
        self.job_news(reply)?;
        self.hear_ctl()
    }

    /// The controller says that the job runs, and where.
    pub(super) fn knock_there(&mut self, info: &RunInfo) -> Result<(), Halt> {
        let Mode::Step {
            request, refusal, ..
        } = &self.mode
        else {
            return Ok(());
        };
        let (request, refusal) = (request.clone(), refusal.clone());
        self.ctl = None;
        let Some(peer) = info.peers.first() else {
            return Err(unconfirmed(self.cmd, self.job, "Invalid job id specified"));
        };
        if self.local_node().as_ref() == Some(&peer.name) {
            // It was tried here already; only a job that had not started is worth another go.
            if let Some(why) = refusal.filter(|_| !self.waited) {
                return Err(self.no_step(&why));
            }
            if self.knock_here()? {
                return Ok(());
            }
        }
        if self.forwards_input() {
            self.feed = Some(Feed::new(None));
        }
        let knock = self.step_knock(request);
        let link = self.reach(peer, &knock);
        self.links
            .push(link.map_err(unreachable(self.cmd, &peer.name))?);
        Ok(())
    }

    pub(super) fn no_step(&self, why: &str) -> Halt {
        self.cmd.fail(&format!(
            "Unable to create step for job {}: {why}",
            self.job
        ))
    }

    /// The step may run: the other nodes of it are told to take their part.
    pub(super) fn granted(
        &mut self,
        info: &RunInfo,
        step: u32,
        layout: &[StepNode],
    ) -> Result<(), Halt> {
        let Mode::Step { request, .. } = &self.mode else {
            return Ok(());
        };
        let spec = request.spec.clone();
        self.step = step;
        self.start_log(info)?;
        self.running = true;
        plugins::submitted(self.cmd, self.job, Some(step));
        if self.waited && !self.set.quiet {
            self.cmd
                .say(&format!("Step created for StepId={}.{step}", self.job));
        }
        self.tasks = layout.iter().map(|n| n.tasks).sum();
        let peer = |rank: u32| info.peers.get(rank as usize);
        let names = layout.iter().filter_map(|n| peer(n.rank));
        self.pmi.set_nodes(names.map(|p| p.name.clone()).collect());
        // What the tasks are to run is on each node before any of them starts.
        if let Some(bcast) = &self.bcast {
            for part in layout {
                let name = peer(part.rank).map_or("", |p| p.name.as_str());
                if let Err(why) = bcast.send(&self.home, self.job, step, name) {
                    self.cmd
                        .complain(&format!("REQUEST_FILE_BCAST({name}): {why}"));
                    return Err(Halt(launch::exit_error()));
                }
            }
            // The job's first node waits with its tasks.
            if let Some(end) = self.links.first_mut().and_then(|l| l.end.as_mut()) {
                end.queue(&ToStep::Start);
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort flush of Start; poll loop drains backlog
                let _ = end.flush();
            }
        }
        // The job's first node keeps every step, also one that has no tasks on it.
        let holder = !layout.iter().any(|n| n.rank == 0);
        if let (Some(first), Some(link)) = (peer(0), self.links.first_mut()) {
            link.node.clone_from(&first.name);
            link.holder = holder;
        }
        self.lead = usize::from(holder);
        let later = self.writes_one_file();
        for (at, part) in layout.iter().enumerate().filter(|(_, n)| n.rank != 0) {
            let Some(peer) = peer(part.rank) else {
                return Err(self.no_step("the layout names a node the job does not have"));
            };
            let knock = self.join_knock(StepPart {
                run: info.run,
                step,
                spec: spec.clone(),
                layout: layout.to_vec(),
            });
            if later && at > 0 {
                self.held.push((peer.clone(), knock));
            } else {
                let link = self.reach(peer, &knock);
                self.links
                    .push(link.map_err(unreachable(self.cmd, &peer.name))?);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_task_of_somebody_elses_job_does_not_get_our_terminal() {
        // Only root can be let into another user's job, so nobody else has to ask.
        assert!(may_pass(1000, || panic!("asked")));
        assert!(may_pass(0, || Some(0)));
        assert!(!may_pass(0, || Some(1000)));
        assert!(!may_pass(0, || None), "not knowing is not enough");
    }
}
