//! Submitting a batch job. The fields of Slurm's `job_desc_msg` are taken as the options of
//! `sbatch` that say the same, so that a job is judged alike however it comes in. Nothing of
//! the server's own environment, directory or limits goes into the job, and none of its
//! files is read.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::ffi::OsString;

use purr_core::msg::{ErrorCode, Reply};
use purr_core::spec::{JobKind, JobSpec};
use purr_net::json::Value;

use super::reply::{Failure, during};
use super::route::Call;
use super::values::{self, Number};
use crate::ctl::CtlError;
use crate::json::Json;
use crate::launch::{self, Cmd, Environment, Halt, Settings, Source, read_args};
use crate::opts::Order;
use crate::{args, sbatch};

const SUBMIT: &str = "slurm_submit_batch_job";
const CMD: Cmd = Cmd::Sbatch;

/// Fields that are options of `sbatch` as they stand, or lists of what such an option lists.
const SAME: &[(&str, &str)] = &[
    ("account", "account"),
    ("array", "array"),
    ("burst_buffer", "bb"),
    ("comment", "comment"),
    ("constraints", "constraint"),
    ("container", "container"),
    ("container_id", "container-id"),
    ("core_specification", "core-spec"),
    ("cores_per_socket", "cores-per-socket"),
    ("cpu_frequency", "cpu-freq"),
    ("cpus_per_task", "cpus-per-task"),
    ("deadline", "deadline"),
    ("delay_boot", "delay-boot"),
    ("dependency", "dependency"),
    ("distribution", "distribution"),
    ("extra", "extra"),
    ("licenses", "licenses"),
    ("mail_type", "mail-type"),
    ("mail_user", "mail-user"),
    ("mcs_label", "mcs-label"),
    ("minimum_cpus_per_node", "mincpus"),
    ("name", "job-name"),
    ("network", "network"),
    ("nice", "nice"),
    ("nodes", "nodes"),
    ("ntasks_per_tres", "ntasks-per-gpu"),
    ("partition", "partition"),
    ("prefer", "prefer"),
    ("priority", "priority"),
    ("profile", "profile"),
    ("qos", "qos"),
    ("reservation", "reservation"),
    ("sockets_per_node", "sockets-per-node"),
    ("standard_error", "error"),
    ("standard_input", "input"),
    ("standard_output", "output"),
    ("tasks", "ntasks"),
    ("tasks_per_core", "ntasks-per-core"),
    ("tasks_per_node", "ntasks-per-node"),
    ("tasks_per_socket", "ntasks-per-socket"),
    ("temporary_disk_per_node", "tmp"),
    ("thread_specification", "thread-spec"),
    ("threads_per_core", "threads-per-core"),
    ("tres_bind", "tres-bind"),
    ("tres_freq", "gpu-freq"),
    ("tres_per_task", "tres-per-task"),
    ("wckey", "wckey"),
];

/// Fields that switch an option on with `true`.
const SWITCHES: &[(&str, &str)] = &[
    ("contiguous", "contiguous"),
    ("hold", "hold"),
    ("overcommit", "overcommit"),
    ("reboot", "reboot"),
];

/// What a `job_desc_msg` asks for.
#[derive(Debug, Default)]
struct Asked {
    /// The words of an `sbatch` command line that say the same.
    words: Vec<String>,
    environment: Environment,
    directory: String,
    argv: Vec<String>,
    /// `minimum_nodes` and `maximum_nodes`, for when `nodes` is not there.
    nodes: (Option<i64>, Option<i64>),
    /// Signal, seconds before the end, and whether the batch shell alone gets it.
    warning: (Option<String>, Option<String>, bool),
}

/// A string or a number as an option takes it.
fn scalar(value: &Value, field: &str) -> Result<Option<String>, Failure> {
    Ok(match value {
        Value::String(_) | Value::Null => values::text(value, field)?.map(str::to_owned),
        Value::Array(_) => {
            let list = values::list(value, field)?;
            (!list.is_empty()).then(|| list.join(","))
        }
        other => match values::number(other, field)? {
            Number::Unset => None,
            Number::Infinite => Some("UNLIMITED".to_owned()),
            Number::Is(n) => Some(n.to_string()),
        },
    })
}

/// `gres/gpu=2`, `gres:gpu:a100:2`: what follows the prefix, with colons.
fn resource(item: &str) -> Result<String, Failure> {
    let bare = item
        .strip_prefix("gres/")
        .or_else(|| item.strip_prefix("gres:"));
    let bare = bare.ok_or_else(|| Failure::bad(format!("{item} is no generic resource")))?;
    Ok(bare.replace('=', ":"))
}

/// The GPUs of a `..._per_tres` or `tres_per_...` field: what follows `gpu`.
fn gpus(item: &str, field: &str) -> Result<String, Failure> {
    let resource = resource(item)?;
    let rest = resource.strip_prefix("gpu:");
    let why = || Failure::bad(format!("{field} can only be about GPUs, not {item}"));
    rest.map(str::to_owned).ok_or_else(why)
}

impl Asked {
    fn option(&mut self, name: &str, value: impl std::fmt::Display) {
        self.words.push(format!("--{name}={value}"));
    }

    /// Takes one field, and says whether it was one.
    fn take(&mut self, name: &str, value: &Value) -> Result<bool, Failure> {
        if let Some((_, option)) = SAME.iter().find(|f| f.0 == name) {
            if let Some(value) = scalar(value, name)? {
                self.option(option, value);
            }
        } else if let Some((_, switch)) = SWITCHES.iter().find(|f| f.0 == name) {
            if values::flag(value, name)? == Some(true) {
                self.words.push(format!("--{switch}"));
            }
        } else if !self.other(name, value)? {
            return Ok(false);
        }
        Ok(true)
    }

    /// The fields that are not simply an option.
    fn other(&mut self, name: &str, value: &Value) -> Result<bool, Failure> {
        let set = || values::set(value, name);
        let text = || values::text(value, name);
        let list = || values::list(value, name);
        match name {
            "argv" => self.argv = list()?.into_iter().map(str::to_owned).collect(),
            "current_working_directory" => {
                text()?.unwrap_or_default().clone_into(&mut self.directory);
            }
            "environment" => {
                // `launch::put` looks through them all each time, too slow for this many.
                let mut places = HashMap::new();
                for entry in list()? {
                    let pair = entry.split_once('=').filter(|p| !p.0.is_empty());
                    let why = || Failure::bad(format!("{entry} is not NAME=value"));
                    let (name, value) = pair.ok_or_else(why)?;
                    match places.entry(name) {
                        Entry::Vacant(free) => {
                            free.insert(self.environment.len());
                            self.environment.push((name.into(), value.into()));
                        }
                        Entry::Occupied(taken) => self.environment[*taken.get()].1 = value.into(),
                    }
                }
            }
            "begin_time" => {
                if let Some(at) = values::instant(value, name)? {
                    self.option("begin", at);
                }
            }
            "time_limit" | "time_minimum" => {
                let option = if name == "time_limit" {
                    "time"
                } else {
                    "time-min"
                };
                if let Some(minutes) = scalar(value, name)? {
                    self.option(option, minutes);
                }
            }
            "memory_per_node" | "memory_per_cpu" => {
                let option = if name == "memory_per_node" {
                    "mem"
                } else {
                    "mem-per-cpu"
                };
                if let Value::String(size) = value {
                    self.option(option, size);
                } else if let Some(mb) = set()? {
                    self.option(option, mb);
                }
            }
            "memory_per_tres" | "cpus_per_tres" => {
                if let Some(item) = text()? {
                    let number = gpus(item, name)?;
                    if name == "memory_per_tres" {
                        self.option("mem-per-gpu", number);
                    } else {
                        self.option("cpus-per-gpu", number);
                    }
                }
            }
            "tres_per_job" | "tres_per_socket" => {
                if let Some(item) = text()? {
                    let option = if name == "tres_per_job" {
                        "gpus"
                    } else {
                        "gpus-per-socket"
                    };
                    self.option(option, gpus(item, name)?);
                }
            }
            "tres_per_node" => {
                if let Some(items) = text()? {
                    let all: Result<Vec<_>, _> = items.split(',').map(resource).collect();
                    self.option("gres", all?.join(","));
                }
            }
            "minimum_nodes" => self.nodes.0 = set()?,
            "maximum_nodes" => self.nodes.1 = set()?,
            "required_nodes" | "excluded_nodes" => {
                let hosts = list()?;
                values::bounded(hosts.iter().copied())?;
                // `sbatch` takes a path for a file of names; here it would be read on the
                // server.
                if let Some(path) = hosts.iter().find(|h| h.contains('/')) {
                    return Err(Failure::bad(format!("{path} is no node name")));
                }
                if !hosts.is_empty() {
                    let option = if name == "required_nodes" {
                        "nodelist"
                    } else {
                        "exclude"
                    };
                    self.option(option, hosts.join(","));
                }
            }
            "open_mode" => {
                for mode in list()? {
                    self.option("open-mode", mode.to_ascii_lowercase());
                }
            }
            "shared" => {
                for how in list()? {
                    match how {
                        "none" => self.words.push("--exclusive".into()),
                        "oversubscribe" => self.words.push("--oversubscribe".into()),
                        other => self.option("exclusive", other),
                    }
                }
            }
            "requeue" => {
                if let Some(again) = values::flag(value, name)? {
                    let switch = if again { "--requeue" } else { "--no-requeue" };
                    self.words.push(switch.into());
                }
            }
            "kill_on_node_fail" => {
                if values::flag(value, name)? == Some(false) {
                    self.words.push("--no-kill".into());
                }
            }
            "wait_all_nodes" => {
                if let Some(wait) = values::flag(value, name)? {
                    self.option("wait-all-nodes", u8::from(wait));
                }
            }
            "kill_warning_signal" => self.warning.0 = scalar(value, name)?,
            "kill_warning_delay" => self.warning.1 = scalar(value, name)?,
            "kill_warning_flags" => self.warning.2 = list()?.contains(&"BATCH_JOB"),
            // The batch script is read apart from the rest.
            "script" => {}
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// The options that several fields make together.
    fn finish(&mut self) -> Result<(), Failure> {
        let named = self.words.iter().any(|w| w.starts_with("--nodes="));
        match self.nodes {
            (Some(least), Some(most)) if !named => {
                self.option("nodes", format_args!("{least}-{most}"));
            }
            (Some(least), None) if !named => self.option("nodes", least),
            (None, Some(most)) if !named => self.option("nodes", format_args!("1-{most}")),
            _ => {}
        }
        if let (Some(signal), delay, shell) = std::mem::take(&mut self.warning) {
            let shell = if shell { "B:" } else { "" };
            let delay = delay.map(|d| format!("@{d}")).unwrap_or_default();
            self.option("signal", format_args!("{shell}{signal}{delay}"));
        }
        if !self.directory.starts_with('/') {
            let why = "current_working_directory has to be an absolute path";
            return Err(Failure::bad(why));
        }
        if self.environment.is_empty() {
            return Err(Failure::bad(
                "environment is required, for example [\"PATH=/usr/bin:/bin\"]",
            ));
        }
        Ok(())
    }
}

/// Whether a field of this name is one of a `job_desc_msg` here.
#[cfg(test)]
pub(super) fn reads(name: &str, value: &Value) -> bool {
    !matches!(Asked::default().take(name, value), Ok(false))
}

/// The job as `sbatch` would put it together, its environment, and the options that have no
/// effect here.
fn describe(asked: Asked) -> Result<(JobSpec, Vec<u8>, Vec<&'static str>), Halt> {
    let (typed, _) = read_args(CMD, Order::Any, asked.words)?;
    let mut set = Settings::default();
    set.apply_all(CMD, Source::Cli, &typed)?;
    if set.gpus_per_socket.is_some() || set.ntasks_per_socket.is_some() {
        set.gpu_counts(CMD)?;
    }
    if let Some((why, detail)) = &set.invalid {
        return Err(CMD.fail(&format!("{why}: {detail}")));
    }
    set.chdir = Some(asked.directory.clone());
    // The server's limits are nobody's but its own.
    set.propagate = Some("NONE".into());
    set.umask = Some(0o022);
    let name = set.name.clone().unwrap_or_default();
    let mut spec = set.job_spec(CMD, JobKind::Batch, name, asked.argv, &[])?;
    spec.submit_line = String::new();
    if spec.stdio.stdout.is_none() {
        let pattern = if spec.array.is_some() {
            "slurm-%A_%a.out"
        } else {
            "slurm-%j.out"
        };
        spec.stdio.stdout = Some(pattern.into());
    }
    let mut environment = asked.environment;
    launch::drop_cluster_vars(&mut environment);
    set.describe(CMD, &mut environment)?;
    let directory = OsString::from(asked.directory);
    launch::put(&mut environment, "SLURM_SUBMIT_DIR", directory);
    Ok((spec, launch::blob(&environment), set.ignored))
}

/// The line of a command without its name, as a sentence about the request.
fn plain(line: &str) -> &str {
    let line = line.strip_prefix("sbatch: ").unwrap_or(line);
    let line = line.strip_prefix("error: ").unwrap_or(line);
    line.strip_prefix("warning: ").unwrap_or(line)
}

/// Who a job runs as is who it is from; a request that says otherwise is not carried out.
fn only_oneself(call: &Call, name: &str, value: &Value) -> Result<(), Failure> {
    let Some(asked) = scalar(value, name)? else {
        return Ok(());
    };
    let who = call.way.who();
    let same = match name {
        "group_id" => asked.parse().is_ok_and(|gid| who.gids.contains(&gid)),
        _ => args::uid(&asked) == Some(who.uid),
    };
    if same {
        return Ok(());
    }
    let why = format!("{name} {asked} is not who the request is from");
    let code = ErrorCode::AccessDenied;
    Err(Failure::new(403, code.text(), why, SUBMIT))
}

pub(super) fn submit(call: &mut Call, j: &mut Json) -> Result<(), Failure> {
    let mut request = call.object()?;
    // Each name is in there once.
    let mut take = |name: &str| {
        let found = request.iter().position(|m| m.0 == name);
        found.map(|at| request.swap_remove(at).1)
    };
    let job = match (take("job"), take("jobs")) {
        (Some(job), None) => job,
        (None, Some(Value::Array(mut jobs))) if jobs.len() == 1 => jobs.remove(0),
        (None, Some(Value::Array(_))) => {
            return Err(Failure::bad("heterogeneous jobs are not supported"));
        }
        _ => return Err(Failure::bad("the request has no job")),
    };
    let Value::Object(members) = job else {
        return Err(Failure::bad("job is not a JSON object"));
    };
    let members = values::once(members);
    let in_job = || members.iter().find(|m| m.0 == "script").map(|m| &m.1);
    let outer = take("script");
    let script = outer.as_ref().or_else(in_job);
    let script = script.and_then(Value::as_str).unwrap_or_default();
    let mut asked = Asked::default();
    for (name, value) in &members {
        if matches!(name.as_str(), "user_id" | "group_id" | "user") {
            only_oneself(call, name, value)?;
        } else if !asked.take(name, value)? {
            call.warn(format!("{name} is not known and has no effect"), SUBMIT);
        }
    }
    asked.finish()?;
    let script = script.as_bytes().to_vec();
    let (made, said) = launch::catching(|| sbatch::check(&script).and_then(|()| describe(asked)));
    let said: Vec<&str> = said.iter().map(|line| plain(line)).collect();
    let Ok((spec, environment, ignored)) = made else {
        return Err(Failure::bad(said.join("\n")));
    };
    for line in said {
        call.warn(line, SUBMIT);
    }
    for option in ignored {
        call.warn(format!("{option} has no effect with purr"), SUBMIT);
    }
    let ctl = call.way.ctl().map_err(during(SUBMIT))?;
    let reply = ctl.submit(spec, Some(script), environment, (false, false));
    let notes = ctl.take_notes();
    match reply.map_err(during(SUBMIT))? {
        Reply::Submitted { job, .. } => {
            j.raw("job_id", job);
            j.str("step_id", "batch");
            j.str("job_submit_user_msg", &notes.join("\n"));
            Ok(())
        }
        Reply::Refused(why) => Err(Failure::refused(&why, SUBMIT)),
        _ => Err(Failure::lost(&CtlError::Unexpected, SUBMIT)),
    }
}
