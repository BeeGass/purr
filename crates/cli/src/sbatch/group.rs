//! One batch script per heterogeneous component, parsed just like sbatch.

use super::{CMD, Controller, Halt, launch, plugins, read};
use crate::{agent, json::Json};
use purr_core::ids::JobId;
use purr_core::msg::Reply;
use purr_core::spec::Group;
use purr_net::{ClientMsg, Component};

const HELP: &str =
    "Usage: purr group [--json] [sbatch options] SCRIPT : [sbatch options] SCRIPT ...

Submit 2 to 32 batch jobs to this cluster. Each component can name a different
partition, device type or resource size. Use --wrap=COMMAND instead of a file.
The controller makes one placement decision covering all initial attempts.
The command prints each component's job ID, in submission order.
";

/// Submit a heterogeneous group to the current cluster.
#[must_use]
pub fn group(args: &[String]) -> i32 {
    if matches!(args, [arg] if arg == "--help" || arg == "-h") {
        crate::emit(HELP);
        return 0;
    }
    launch::status(submit(args))
}

fn submit(args: &[String]) -> Result<i32, Halt> {
    let json = args.first().is_some_and(|s| s == "--json");
    let args = &args[usize::from(json)..];
    let members: Vec<_> = args.split(|s| s == ":").collect();
    if !(2..=Group::MAX).contains(&members.len()) || members.iter().any(|m| m.is_empty()) {
        return Err(CMD.fail(HELP));
    }
    // GUARDRAIL-ALLOW(DA-RS-UNTRUSTED-PREALLOC): owner=ALLOC-AUDIT reason=checked bound 2..=Group::MAX (32 components)
    let mut components = Vec::with_capacity(members.len());
    for args in members {
        let job = read(CMD, args)?;
        if job.set.race_group.is_some() {
            return Err(CMD.fail("heterogeneous group components cannot use --race-group"));
        }
        if job.set.test_only || job.set.clusters.is_some() || job.set.wait || job.set.quiet {
            return Err(CMD.fail(
                "group components do not accept --test-only, --clusters, --wait or --quiet",
            ));
        }
        components.push(Component {
            spec: Box::new(job.spec),
            script: job.script,
            env: job.env,
        });
    }
    let count = components.len() as u32;
    let mut ctl = Controller::connect().map_err(|e| CMD.fail(&e.to_string()))?;
    for component in &mut components {
        ctl.resolve_submission(&mut component.spec)
            .map_err(|e| CMD.fail(&e.to_string()))?;
    }
    let reply = ctl
        .reply(&ClientMsg::Group(components))
        .map_err(|e| CMD.fail(&e.to_string()))?;
    launch::pass_on(CMD, &mut ctl);
    let first = match reply {
        Reply::Submitted { job, .. } => job,
        Reply::Refused(e) => return Err(CMD.fail(&e.to_string())),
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
        | Reply::TriggerSet(_) => return Err(CMD.fail("unexpected group reply")),
    };
    for JobId(id) in (Group { first, count }).jobs() {
        plugins::submitted(CMD, JobId(id), None);
        if json || agent::speaks() {
            crate::emit(&Json::compact(|j| {
                j.str("schema", agent::SCHEMA);
                j.raw("group", first.0);
                j.raw("component", id - first.0);
                j.raw("job", id);
            }));
        } else {
            crate::emit(&format!("{id}\n"));
        }
    }
    Ok(0)
}
