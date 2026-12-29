//! Wait for one specific allocation. A start in the controller is too
//! early to promise that the prolog has finished on every node.

use std::time::Duration;

use purr_conf::grammar;
use purr_core::ids::Run;
use purr_core::job::JobState;
use purr_core::msg::{JobEvent, JobSel, Reply, Request};
use purr_core::step::{FromStep, Knock};
use purr_core::view::JobFilter;
use purr_net::ServerMsg;

use super::Scontrol;
use crate::ctl::{CtlError, Target};
use crate::{facts, reach, text};

#[derive(Debug, PartialEq, Eq)]
struct Allocation {
    run: Run,
    nodes: Vec<String>,
    running: bool,
}

fn resolve(word: &str) -> Result<JobSel, String> {
    let sel = grammar::job_sel(word).map_err(|e| e.to_string())?;
    if word.contains('_') && !matches!(sel.tasks.as_deref(),Some([r]) if r.first == r.last) {
        return Err("wait_job takes a single job ID or array task".into());
    }
    Ok(sel)
}

/// A bare ID refers to that particular allocation even when it is also
/// the base number of an array. Other array tasks have distinct IDs.
fn allocation(home: &Target, sel: &JobSel) -> Result<Allocation, String> {
    let mut ctl = home.connect().map_err(|e| e.to_string())?;
    let filter = JobFilter {
        jobs: vec![sel.clone()],
        brief: true,
        ..JobFilter::default()
    };
    let view = ctl.jobs(filter).map_err(|e| e.to_string())?;
    let job = view
        .jobs
        .iter()
        .find(|job| {
            if sel.tasks.is_some() {
                facts::covers(sel, job)
            } else {
                job.id == sel.job
            }
        })
        .ok_or("Invalid job id specified")?;
    if view.me != job.spec.cred.uid && view.me != 0 {
        return Err("Access/permission denied".into());
    }
    if job.ending.is_some() || job.end.is_some() || job.state.is_final() {
        return Err(format!("job {sel} has terminated or is completing"));
    }
    let nodes = job
        .alloc
        .iter()
        .flat_map(|a| &a.nodes)
        .map(|n| {
            view.names
                .nodes
                .get(n.node.idx())
                .cloned()
                .ok_or("missing allocation node")
        })
        .collect::<Result<Vec<_>, _>>()?;
    if !nodes.is_empty() && job.active.len() != nodes.len() {
        return Err(format!("job {sel} no longer holds its full allocation"));
    }
    Ok(Allocation {
        run: job.run(),
        nodes,
        running: job.state == JobState::Running,
    })
}

/// While queued, one watch replaces polling the controller. A disconnect
/// invalidates this observation. The next round starts from a fresh snapshot.
fn await_start(home: &Target, run: Run) -> Result<(), CtlError> {
    let mut ctl = home.connect()?;
    let mut reply = ctl.request(Request::Watch(run.job))?;
    loop {
        match reply {
            Reply::Event(JobEvent::Started(_) | JobEvent::Finished(_) | JobEvent::Requeued) => {
                return Ok(());
            }
            Reply::Event(JobEvent::Waiting(_)) => {}
            Reply::Refused(e) => return Err(CtlError::Refused(e)),
            Reply::Submitted { .. }
            | Reply::Estimate { .. }
            | Reply::Reserved(_)
            | Reply::Failed(_)
            | Reply::Accounted(_)
            | Reply::Undone { .. }
            | Reply::Service(_)
            | Reply::Sweep(_)
            | Reply::Dispatch(_)
            | Reply::Federation(_)
            | Reply::Artifact(_, _)
            | Reply::TriggerSet(_) => return Err(CtlError::Unexpected),
        }
        let ServerMsg::Reply(next) = ctl.receive()? else {
            return Err(CtlError::Unexpected);
        };
        reply = next;
    }
}

fn ready(home: &Target, allocation: &Allocation) -> Result<bool, String> {
    for node in &allocation.nodes {
        match reach::ask(home, node, &Knock::Ready(allocation.run)) {
            Ok(FromStep::Ready(run, yes)) if run == allocation.run => {
                if !yes {
                    return Ok(false);
                }
            }
            Ok(FromStep::Refused(why)) => return Err(format!("{node}: {why}")),
            Ok(_) => return Err(format!("{node}: wrong readiness reply or attempt")),
            Err(why) => return Err(format!("{node}: cannot confirm readiness: {why}")),
        }
    }
    Ok(!allocation.nodes.is_empty())
}

fn wait(home: &Target, selection: &JobSel) -> Result<(), String> {
    let mut observed = allocation(home, selection)?;
    loop {
        if observed.nodes.is_empty() {
            match await_start(home, observed.run) {
                Ok(()) | Err(CtlError::Unreachable(_)) => {}
                Err(e) => return Err(e.to_string()),
            }
            observed = allocation(home, selection)?;
            continue;
        }
        let answered = if observed.running {
            ready(home, &observed)
        } else {
            Ok(false)
        };
        let latest = allocation(home, selection)?;
        if latest == observed && answered? {
            return Ok(());
        }
        observed = latest;
        std::thread::sleep(Duration::from_millis(250));
    }
}

impl Scontrol {
    pub(super) fn notify_job(&mut self, words: &[String]) {
        self.acted = true;
        let [word, rest @ ..] = words else {
            return self.fail("notify takes a job ID and a message");
        };
        let text = rest.join(" ");
        if !purr_core::step::valid_notice(&text) {
            return self.fail("notify needs one plain line of 1 to 4096 bytes");
        }
        let sent = resolve(word)
            .and_then(|sel| allocation(&self.target, &sel))
            .and_then(|a| {
                let Some(node) = a.nodes.first().filter(|_| a.running) else {
                    return Err("the job is not running".into());
                };
                match reach::ask(&self.target, node, &Knock::Notify(a.run, text)) {
                    Ok(FromStep::Notified(run)) if run == a.run => Ok(()),
                    Ok(FromStep::Refused(why)) => Err(why),
                    _ => Err("notification outcome unknown".into()),
                }
            });
        if let Err(why) = sent {
            self.fail(format_args!("scontrol: notify: {}", text::safe(&why)));
        }
    }

    pub(super) fn wait_job(&mut self, words: &[String]) {
        self.acted = true;
        let [word] = words else {
            return self.fail("wait_job takes one job ID");
        };
        if let Err(why) = resolve(word).and_then(|sel| wait(&self.target, &sel)) {
            self.fail(format_args!("scontrol: wait_job: {}", text::safe(&why)));
        }
    }
}
