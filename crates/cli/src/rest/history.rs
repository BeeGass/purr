//! `slurmdb/.../jobs`: the jobs of the accounting records, asked as `sacct` asks and written
//! as `sacct --json` writes them.

use purr_core::msg::ErrorCode;

use super::reply::{Failure, during};
use super::route::Call;
use super::values;
use crate::json::Json;
use crate::{Stop, sacct};

const SOURCE: &str = "slurmdb_jobs_get";

/// Each query parameter that selects jobs, and the option of `sacct` that does the same.
const SELECT: &[(&str, &str)] = &[
    ("users", "user"),
    ("start_time", "starttime"),
    ("end_time", "endtime"),
    ("state", "state"),
    ("partition", "partition"),
    ("job_name", "name"),
    ("account", "accounts"),
    ("node", "nodelist"),
    ("groups", "group"),
    ("qos", "qos"),
    ("step", "jobs"),
];

/// The parameters there are, for the description.
pub(super) const QUERY: [&str; 12] = [
    "users",
    "start_time",
    "end_time",
    "state",
    "partition",
    "job_name",
    "account",
    "node",
    "groups",
    "qos",
    "step",
    "show_duplicates",
];

/// Runs `sacct` with `args` and writes what it finds.
fn records(call: &mut Call, j: &mut Json, args: Vec<String>) -> Result<(), Failure> {
    let options = sacct::service_options(args).map_err(|stop| match stop {
        Stop::Fail(why) => {
            let why = why.trim_end();
            Failure::bad(why.strip_prefix("sacct: error: ").unwrap_or(why))
        }
        Stop::Print(_) => Failure::bad("that asks for no jobs"),
    })?;
    let found = call.way.ctl().and_then(|c| sacct::ask(c, &options));
    let cluster = found.map_err(during(SOURCE))?;
    cluster.name().clone_into(&mut call.cluster);
    sacct::members(j, &cluster, &options);
    Ok(())
}

pub(super) fn jobs(call: &mut Call, j: &mut Json) -> Result<(), Failure> {
    let mut args = Vec::new();
    let mut of_some = false;
    for (name, value) in call.params.clone() {
        if value.is_empty() {
            continue;
        }
        if name == "show_duplicates" {
            if value != "false" {
                args.push("--duplicates".to_owned());
            }
            continue;
        }
        let Some((_, option)) = SELECT.iter().find(|s| s.0 == name) else {
            call.warn(format!("the parameter {name} has no effect"), SOURCE);
            continue;
        };
        of_some |= name == "users";
        if name == "node" {
            values::bounded([value.as_str()])?;
        }
        // A bare number is a time since 1970.
        let time = name.ends_with("_time") && value.parse::<u64>().is_ok();
        let uts = if time { "uts" } else { "" };
        args.push(format!("--{option}={uts}{value}"));
    }
    if !of_some {
        args.push("--allusers".to_owned());
    }
    records(call, j, args)
}

pub(super) fn job(call: &mut Call, j: &mut Json) -> Result<(), Failure> {
    let id = call.args.first().cloned().unwrap_or_default();
    if purr_conf::grammar::job_sel(&id).is_err() {
        let code = ErrorCode::InvalidJobId;
        let why = format!("{id} is no job id");
        return Err(Failure::new(400, code.text(), why, SOURCE));
    }
    let args = vec![format!("--jobs={id}"), "--allusers".to_owned()];
    records(call, j, args)
}
