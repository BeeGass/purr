//! Native deployments share sbatch admission, accounting and node cleanup.

use std::time::Duration;

use purr_core::ids::{JobId, Run};
use purr_core::msg::{Reply, Request};
use purr_core::service::{Command, Plan, Saved, View};

use crate::ctl::{Controller, CtlError, Target};
use crate::json::Json;
use crate::launch::{self, Cmd, Halt};

mod worker;

const HELP: &str = "\
Usage: purr service start [--replicas=N] [--spares=N] [--max-replicas=N]
                          [--elastic] [--warmup=COMMAND] [sbatch options] -- COMMAND [ARG ...]
       purr service status ID
       purr service scale ID GENERATION REPLICAS
       purr service balance ID GENERATION GLOBAL_BATCH [--apply]
       purr service stop ID
       purr service check ID GENERATION JOB ATTEMPT
       purr service save SEQUENCE CHECKPOINT

Start prints the deployment ID. Other commands print a JSON membership view.
Each slot runs on one node. --elastic reserves separate nodes and restarts
the rank commands at a barrier after a resize or failure. The leader can
confirm a durable checkpoint with save. Applications must check the current
generation at side-effect boundaries. See docs/services.md.
";

/// Entry point of the service commands.
#[must_use]
pub fn run(args: &[String]) -> i32 {
    match args {
        [] => {
            crate::emit(HELP);
            1
        }
        [flag] if matches!(flag.as_str(), "-h" | "--help") => {
            crate::emit(HELP);
            0
        }
        [op, rest @ ..] if op == "start" => launch::status(start(rest)),
        [op, rest @ ..] => {
            let result = if op == "worker" {
                worker::supervise(rest).map(crate::agent::structured::application_exit)
            } else {
                manage(op, rest)
            };
            result.unwrap_or_else(|why| {
                crate::complain!("purr service", "{why}");
                1
            })
        }
    }
}

fn start(args: &[String]) -> Result<i32, Halt> {
    let cmd = Cmd::Sbatch;
    let Some(at) = args
        .iter()
        .position(|s| s == "--")
        .filter(|i| *i + 1 < args.len())
    else {
        return Err(cmd.fail(HELP));
    };
    let mut replicas: u32 = 1;
    let mut spares: u32 = 0;
    let mut maximum = None;
    let mut elastic = false;
    let mut warmup = None;
    let mut opts = Vec::new();
    let number = |s: &str| {
        s.parse::<u32>()
            .map_err(|_| cmd.fail("invalid replica count"))
    };
    for arg in &args[..at] {
        if let Some(n) = arg.strip_prefix("--replicas=") {
            replicas = number(n)?;
        } else if let Some(n) = arg.strip_prefix("--max-replicas=") {
            maximum = Some(number(n)?);
        } else if let Some(n) = arg.strip_prefix("--spares=") {
            spares = number(n)?;
        } else if let Some(command) = arg.strip_prefix("--warmup=") {
            warmup = Some(command);
        } else if arg == "--elastic" || arg == "--on-node-fault=replace" {
            elastic = true;
        } else if arg == "--wrap" || arg.starts_with("--wrap=") {
            return Err(cmd.fail("put the service command after --"));
        } else {
            opts.push(arg.clone());
        }
    }
    let capacity = maximum
        .unwrap_or(replicas)
        .checked_add(spares)
        .ok_or_else(|| cmd.fail(HELP))?;
    let plan = Plan {
        replicas,
        spares,
        capacity,
        elastic,
    };
    let quote = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
    let mut wrapper = "--wrap=".to_owned();
    if let Some(check) = warmup {
        wrapper.push_str("/bin/sh -c ");
        wrapper.push_str(&quote(check));
        wrapper.push_str(" || exit 1\n");
    }
    wrapper.push_str("exec purr service worker");
    for arg in &args[at + 1..] {
        wrapper.push(' ');
        wrapper.push_str(&quote(arg));
    }
    opts.push(wrapper);
    let mut job = crate::sbatch::read(cmd, &opts)?;
    if job.set.race_group.is_some() {
        return Err(cmd.fail("service replicas cannot use --race-group"));
    }
    let spec = &mut job.spec;
    if job.set.auto_mem.is_some() || job.set.size_hints {
        return Err(cmd.fail("sizing requires a local batch template"));
    }
    if spec.array.is_some()
        || spec.res.max_nodes.is_some_and(|n| n != 1)
        || spec.requeue == Some(false)
        || job.set.test_only
        || job.set.clusters.is_some()
        || job.set.wait
    {
        return Err(cmd.fail("use one requeueable node per replica, without --array, --test-only, --clusters or --wait"));
    }
    spec.res.max_nodes = Some(1);
    spec.res.exclusive |= elastic;
    spec.requeue = Some(true);
    spec.service = Some(plan);
    spec.array = Some(plan.slots());
    if !plan.accepts(spec) {
        return Err(cmd.fail(HELP));
    }
    match job.submit(cmd)?.reply {
        Reply::Submitted { job, .. } => {
            if crate::agent::speaks() {
                crate::emit(&Json::compact(|j| j.raw("service", job.0)));
            } else {
                crate::emit(&format!("{job}\n"));
            }
            Ok(0)
        }
        Reply::Refused(e) => Err(cmd.fail(&e.to_string())),
        Reply::Estimate { .. }
        | Reply::Reserved(_)
        | Reply::Failed(_)
        | Reply::Event(_)
        | Reply::Accounted(_)
        | Reply::Undone { .. }
        | Reply::Service(_)
        | Reply::Sweep(_)
        | Reply::Dispatch(_)
        | Reply::Federation(_)
        | Reply::Artifact(_, _)
        | Reply::TriggerSet(_) => Err(cmd.fail("unexpected service reply")),
    }
}

fn number<T: std::str::FromStr>(s: &str) -> Result<T, String> {
    s.parse().map_err(|_| format!("invalid number {s}"))
}

fn env<T: std::str::FromStr>(name: &str) -> Result<T, String> {
    number(&std::env::var(name).map_err(|_| format!("missing {name} in service worker"))?)
}

fn exchange(ctl: &mut Controller, base: JobId, command: Command) -> Result<Box<View>, CtlError> {
    match ctl.request(Request::Service(base, command))? {
        Reply::Service(view) => Ok(view),
        Reply::Refused(e) => Err(CtlError::Refused(e)),
        Reply::Submitted { .. }
        | Reply::Estimate { .. }
        | Reply::Reserved(_)
        | Reply::Failed(_)
        | Reply::Event(_)
        | Reply::Accounted(_)
        | Reply::Undone { .. }
        | Reply::Sweep(_)
        | Reply::Dispatch(_)
        | Reply::Federation(_)
        | Reply::Artifact(_, _)
        | Reply::TriggerSet(_) => Err(CtlError::Unexpected),
    }
}

fn connect() -> Result<Controller, CtlError> {
    let connection = Target::own().try_connect()?;
    let stream = connection.conn().stream();
    let timeout = Some(Duration::from_secs(2));
    stream.set_read_timeout(timeout)?;
    stream.set_write_timeout(timeout)?;
    Ok(connection)
}

fn manage(op: &str, args: &[String]) -> Result<i32, String> {
    let (id, command) = match (op, args) {
        ("status", [id]) => (number(id)?, Command::Status),
        ("scale", [id, g, n]) => (number(id)?, Command::Scale(number(g)?, number(n)?)),
        ("balance", [id, g, n, rest @ ..]) if rest.is_empty() || rest == ["--apply"] => (
            number(id)?,
            Command::Balance(number(g)?, number(n)?, !rest.is_empty()),
        ),
        ("stop", [id]) => (number(id)?, Command::Stop),
        ("check", [id, g, j, a]) => (
            number(id)?,
            Command::Check(
                Run {
                    job: JobId(number(j)?),
                    attempt: number(a)?,
                },
                number(g)?,
            ),
        ),
        ("save", [sequence, id]) => (
            env("PURR_SERVICE_ID")?,
            Command::Save(
                crate::work::own()?,
                env("PURR_GENERATION")?,
                Saved {
                    sequence: number(sequence)?,
                    id: id.clone(),
                },
            ),
        ),
        _ => return Err(HELP.into()),
    };
    let view = Controller::connect()
        .and_then(|mut ctl| exchange(&mut ctl, JobId(id), command))
        .map_err(|e| e.to_string())?;
    let m = &view.members;
    crate::emit(&Json::compact(|j| {
        j.raw("service", id);
        j.raw("generation", m.generation);
        j.raw("replicas", m.desired);
        j.raw("capacity", m.plan.capacity);
        j.raw("elastic", m.plan.elastic);
        j.raw("formed", m.formed());
        for (label, plan) in [("proposed", &view.proposed), ("balance", &m.balance)] {
            if let Some(plan) = plan {
                j.obj(label, |j| {
                    j.raw("total", plan.total);
                    j.raw("predicted_ms", plan.ms);
                    j.arr("shares", |j| {
                        for (rank, s) in plan.shares.iter().enumerate() {
                            j.obj("", |j| {
                                j.raw("rank", rank);
                                j.raw("job", s.worker.job.0);
                                j.raw("attempt", s.worker.attempt);
                                j.raw("items", s.items);
                                j.raw("milli_items_per_second", s.rate);
                            });
                        }
                    });
                });
            }
        }
        if let Some(saved) = &m.saved {
            j.str("checkpoint", &saved.id);
            j.raw("sequence", saved.sequence);
        }
        j.arr("workers", |j| {
            for (i, run) in m.ready.iter().enumerate() {
                j.obj("", |j| {
                    j.raw("job", run.job.0);
                    j.raw("attempt", run.attempt);
                    j.str("node", &view.nodes[i]);
                    if i < m.active().len() {
                        j.raw("rank", i);
                    }
                    j.raw("authorized", m.permits(*run, m.generation));
                });
            }
        });
    }));
    Ok(0)
}
