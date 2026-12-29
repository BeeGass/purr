//! `purr off` and `purr on`: a machine for oneself for a while, and back.

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use purr_core::cluster::NodeAdmin;
use purr_core::job::{Job, JobState};
use purr_core::msg::{ErrorCode, JobSel, NodeTarget, Reply, Request, SignalScope};
use purr_core::spec::JobKind;
use purr_core::view::{ClusterView, JobFilter, JobsView, NodeView};
use purr_net::paths;

use super::{cluster, failed};
use crate::args::Args;
use crate::ctl::{Controller, CtlError};
use crate::{agent, launch, text};

const OFF: &str = "\
Usage: purr off [--drain] [--glob] [-M cluster] [NODE...]

Takes this machine out of service, or the nodes that are named, so that you can have it to
yourself. Jobs in the background that run there go back into the queue and begin anew when it
is their turn again. Sessions, and jobs that must not be repeated, are cancelled.

      --drain  let what runs finish, and only start nothing new
      --glob   expand * and ? in node names within this cluster

Jobs can be submitted all the while; they wait. It lasts until purr on, also when the machine is
restarted. Only root and the user named by SlurmUser may do this.
";

const ON: &str = "\
Usage: purr on [--glob] [-M cluster] [NODE...]

Puts this machine back into service after purr off, or the nodes that are named. What waits
starts at once. Only root and the user named by SlurmUser may do this.
";

/// What `scontrol show node` and `purr why` give as the reason.
const REASON: &str = "purr off";

/// How long to wait for jobs that are told to stop, after which they are killed.
const PATIENCE: Duration = Duration::from_secs(30);

/// Why something was not done, for a person.
fn refusal(why: &CtlError) -> String {
    match why {
        CtlError::Refused(refused) if refused.code == ErrorCode::AccessDenied => {
            "Only an administrator may do that. Try it with sudo".to_owned()
        }
        why => why.to_string(),
    }
}

/// Makes a request; its answer is a list of what could not be done, or a refusal.
fn ask(ctl: &mut Controller, request: Request) -> Result<Vec<(JobSel, ErrorCode)>, CtlError> {
    match ctl.request(request)? {
        Reply::Failed(failed) => Ok(failed
            .into_iter()
            .map(|(sel, why)| (sel, why.code))
            .collect()),
        Reply::Refused(why) => Err(CtlError::Refused(why)),
        Reply::Submitted { .. }
        | Reply::Estimate { .. }
        | Reply::Reserved(_)
        | Reply::Event(_)
        | Reply::Accounted(_)
        | Reply::Undone { .. }
        | Reply::Service(_)
        | Reply::Sweep(_)
        | Reply::Dispatch(_)
        | Reply::Federation(_)
        | Reply::Artifact(_, _)
        | Reply::TriggerSet(_) => Err(CtlError::Unexpected),
    }
}

/// The nodes that are named, or the one that this host is.
pub(super) fn meant<'v>(
    view: &'v ClusterView,
    named: &[String],
    here: Option<&str>,
    host: &str,
) -> Result<Vec<&'v NodeView>, String> {
    let find = |name: &str| view.nodes.iter().find(|n| n.config.name == name);
    if named.is_empty() {
        let short = host.split('.').next().unwrap_or(host);
        let this = |n: &&NodeView| n.config.hostname.eq_ignore_ascii_case(short);
        let node = here.and_then(find).or_else(|| view.nodes.iter().find(this));
        let node =
            node.ok_or("This host is not a node of the cluster. Name the one that is meant")?;
        return Ok(vec![node]);
    }
    let mut names = crate::glob::nodes(&named.join(","))?;
    if names.iter().any(|n| crate::glob::magic(n)) {
        let inventory: Vec<_> = view.nodes.iter().map(|n| n.config.name.as_str()).collect();
        names = crate::glob::resolve(&names, &inventory)?;
    }
    let each = names
        .into_iter()
        .map(|name| find(&name).ok_or_else(|| format!("There is no node {name}")));
    each.collect()
}

/// The jobs that hold something on one of these nodes.
fn on_nodes<'v>(view: &'v JobsView, nodes: &[String]) -> Vec<&'v Job> {
    let there = |job: &&Job| {
        let held = job.alloc.iter().flat_map(|a| &a.nodes);
        let mut names = held.filter_map(|n| view.names.nodes.get(n.node.idx()));
        job.holds_resources() && names.any(|name| nodes.contains(name))
    };
    view.jobs.iter().map(|j| &**j).filter(there).collect()
}

/// `12 (train), 15 (eval)`.
fn called(jobs: &[&Job]) -> String {
    let each = jobs
        .iter()
        .map(|job| format!("{} ({})", text::job_id(job), text::safe(&job.spec.name)));
    each.collect::<Vec<_>>().join(", ")
}

fn running(ctl: &mut Controller) -> Result<JobsView, CtlError> {
    ctl.jobs(JobFilter {
        states: vec![JobState::Running, JobState::Suspended],
        brief: true,
        ..JobFilter::default()
    })
}

/// Reads the options and finds the nodes that are meant.
fn begin(
    cmd: &str,
    options: &'static str,
    help: &str,
    args: Vec<String>,
) -> Result<(Args, Controller, Vec<NodeView>), i32> {
    let args = Args::command(cmd, options, help, args, &[]).map_err(|stop| stop.report())?;
    for name in &args.operands {
        crate::glob::consent(name, args.has("glob")).map_err(|why| failed(cmd, why))?;
    }
    let home = cluster(cmd, &args)?;
    let mut ctl = home.connect().map_err(|why| failed(cmd, why))?;
    let view = ctl.cluster().map_err(|why| failed(cmd, why))?;
    // The name that the daemon of this host has in its own cluster.
    let here = home
        .is_own()
        .then(|| paths::local_node(&paths::find_run_dir()));
    let nodes = meant(
        &view,
        &args.operands,
        here.flatten().as_deref(),
        &launch::hostname(),
    );
    let nodes = nodes.map_err(|why| failed(cmd, why))?;
    let nodes = nodes.into_iter().cloned().collect();
    Ok((args, ctl, nodes))
}

/// `purr off`.
#[must_use]
pub fn off(args: Vec<String>) -> i32 {
    const CMD: &str = "purr off";
    let options = "clusters=M drain: help:h version:V +glob:";
    let (args, mut ctl, nodes) = match begin(CMD, options, OFF, args) {
        Ok(begun) => begun,
        Err(status) => return status,
    };
    match take_out(&mut ctl, &nodes, args.has("drain")) {
        Ok(said) => {
            finish(&said);
            0
        }
        Err(why) => failed(CMD, refusal(&why)),
    }
}

fn finish(said: &str) {
    if agent::on() {
        agent::ok();
    } else {
        crate::emit(said);
    }
}

fn take_out(ctl: &mut Controller, nodes: &[NodeView], drain: bool) -> Result<String, CtlError> {
    let names: Vec<String> = nodes.iter().map(|n| n.config.name.clone()).collect();
    // One that is out of service for another reason keeps that one.
    let up = nodes.iter().filter(|n| n.status.admin == NodeAdmin::Up);
    let up: Vec<String> = up.map(|n| n.config.name.clone()).collect();
    if !up.is_empty() {
        let request = Request::UpdateNode {
            nodes: up,
            state: Some(NodeTarget::Drain),
            reason: Some(REASON.to_owned()),
        };
        ask(ctl, request)?;
    }
    let list = text::node_list(&names);
    let view = running(ctl)?;
    let there = on_nodes(&view, &names);
    let mut said = String::new();
    if drain {
        let _ = writeln!(said, "Nothing new starts on {list} until you say purr on.");
        if !there.is_empty() {
            let _ = writeln!(said, "Still there: {}.", called(&there));
        }
        return Ok(said);
    }
    let (batch, sessions): (Vec<&Job>, Vec<&Job>) = there
        .iter()
        .partition(|job| job.spec.kind == JobKind::Batch);
    let sels = |jobs: &[&Job]| {
        jobs.iter()
            .map(|job| JobSel::job(job.id))
            .collect::<Vec<_>>()
    };
    let mut repeated = batch;
    let mut ended = sessions;
    if !repeated.is_empty() {
        let request = Request::Requeue {
            jobs: sels(&repeated),
            hold: false,
            incomplete: true,
        };
        let refused = ask(ctl, request)?;
        let must_not = |job: &&Job| {
            let id = JobSel::job(job.id);
            // One that was over in the meantime needs nothing.
            refused
                .iter()
                .any(|(sel, why)| *sel == id && *why != ErrorCode::AlreadyDone)
        };
        ended.extend(repeated.iter().copied().filter(must_not));
        repeated.retain(|job| !must_not(job));
    }
    if !ended.is_empty() {
        let request = Request::Cancel {
            jobs: sels(&ended),
            signal: None,
            scope: SignalScope::default(),
        };
        ask(ctl, request)?;
    }
    let left = until_gone(ctl, &names)?;
    if left.is_empty() {
        let _ = writeln!(said, "{list} is yours, until you say purr on.");
    } else {
        let _ = writeln!(
            said,
            "Nothing new starts on {list}, but these do not end: {left}."
        );
    }
    if !repeated.is_empty() {
        let _ = writeln!(
            said,
            "Back in the queue, to begin anew: {}.",
            called(&repeated)
        );
    }
    if !ended.is_empty() {
        let _ = writeln!(
            said,
            "Cancelled, since they cannot be repeated: {}.",
            called(&ended)
        );
    }
    Ok(said)
}

/// Waits until no job holds anything on the nodes, and returns those that still do after all.
fn until_gone(ctl: &mut Controller, nodes: &[String]) -> Result<String, CtlError> {
    let wait = ctl.config()?.params.kill_wait;
    let wait = Duration::from_millis(wait.0.max(0).unsigned_abs()) + PATIENCE;
    let asked = Instant::now();
    loop {
        let view = ctl.jobs(JobFilter {
            brief: true,
            ..JobFilter::default()
        })?;
        let there = on_nodes(&view, nodes);
        if there.is_empty() || asked.elapsed() > wait {
            return Ok(called(&there));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// `purr on`.
#[must_use]
pub fn on(args: Vec<String>) -> i32 {
    const CMD: &str = "purr on";
    let (_, mut ctl, nodes) = match begin(CMD, "clusters=M help:h version:V +glob:", ON, args) {
        Ok(begun) => begun,
        Err(status) => return status,
    };
    let out: Vec<&NodeView> = nodes
        .iter()
        .filter(|n| n.status.admin != NodeAdmin::Up)
        .collect();
    let mut said = String::new();
    if !out.is_empty() {
        let request = Request::UpdateNode {
            nodes: out.iter().map(|n| n.config.name.clone()).collect(),
            state: Some(NodeTarget::Resume),
            reason: None,
        };
        if let Err(why) = ask(&mut ctl, request) {
            return failed(CMD, refusal(&why));
        }
    }
    let names: Vec<&str> = nodes.iter().map(|n| n.config.name.as_str()).collect();
    if !out.is_empty() && ctl.config().is_ok_and(|cfg| cfg.params.node.soak.is_some()) {
        let _ = writeln!(said, "Soak requested for {}.", text::node_list(&names));
    } else {
        let _ = writeln!(said, "In service: {}.", text::node_list(&names));
    }
    for node in out {
        let reason = node.status.reason.as_ref().map_or("", |r| r.text.as_str());
        if reason != REASON && !reason.is_empty() {
            let (name, reason) = (&node.config.name, text::safe(reason));
            let _ = writeln!(
                said,
                "{name} had been taken out for another reason: {reason}."
            );
        }
    }
    finish(&said);
    0
}
