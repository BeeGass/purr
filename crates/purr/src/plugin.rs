//! Inspect the plugins of a configuration and try one of them without a daemon.

use std::fmt::Write as _;
use std::io::{self, Read};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::Path;
use std::time::Duration;

use purr_conf::{Loaded, Notice};
use purr_core::plugin::{Hook, Plugin};
use purr_plugin::{Answer, VERSION, Value, run, trust};

pub(crate) const HELP: &str = "\
usage: purr plugin test NAME [--config FILE] < question.json
Runs the named program once as you, without contacting a controller. The input is one JSON
object with purr=1 and a configured hook. Prints the checked answer, including a refusal.
FILE is slurm.conf, with purr.conf beside it. See docs/plugins.md for examples.
";

/// The caller runs the program as themselves, even for a controller hook.
fn trusted(plugin: &Plugin) -> Result<(), String> {
    let uid = rustix::process::geteuid().as_raw();
    let gid = rustix::process::getegid().as_raw();
    trust::check_command(&plugin.command, &[uid], &[0, gid])?;
    let path = &plugin.command[0];
    let meta = std::fs::metadata(path).map_err(|e| format!("{path}: {e}"))?;
    if meta.permissions().mode() & 0o111 == 0 {
        return Err(format!("{path} is not executable"));
    }
    if plugin.confined() {
        let [_, _, mode, endpoint] = plugin.command.as_slice() else {
            return Err("invalid policy command".into());
        };
        let meta = std::fs::symlink_metadata(endpoint).map_err(|e| format!("{endpoint}: {e}"))?;
        if meta.permissions().mode() & 0o022 != 0 {
            return Err("isolated policy endpoint is writable by others".into());
        }
        match mode.as_str() {
            "wasm" | "filter" if meta.is_file() && meta.len() <= 512 << 10 => {
                trust::check(Path::new(endpoint), &[uid], &[])?;
            }
            "socket" if meta.file_type().is_socket() => {}
            _ => {
                return Err(
                    "expected a regular policy module of at most 512 KiB or a local socket".into(),
                );
            }
        }
    }
    Ok(())
}

/// List the hooks without starting any programs. Unsupported hooks already have notices.
pub(crate) fn check(loaded: &mut Loaded, text: &mut String) {
    for plugin in &loaded.cluster.params.plugins {
        let hooks: Vec<_> = plugin.hooks.iter().map(|h| h.name()).collect();
        let _ = writeln!(text, "plugin {}: {}", plugin.name, hooks.join(", "));
        if let Err(why) = trusted(plugin) {
            loaded.notices.push(Notice {
                place: plugin.name.clone(),
                key: "Plugin".into(),
                text: format!("cannot run as the current user: {why}"),
                severe: !plugin.allow_failure,
            });
        }
    }
}

fn question(plugin: &Plugin) -> Result<(Hook, String), String> {
    const LIMIT: u64 = 16 << 20;
    let mut input = String::new();
    let bytes = io::stdin()
        .take(LIMIT + 1)
        .read_to_string(&mut input)
        .map_err(|e| e.to_string())?;
    if bytes as u64 > LIMIT {
        return Err("the question is longer than 16 MiB".into());
    }
    let value = Value::parse(&input).map_err(|e| format!("invalid question: {e}"))?;
    if value.get("purr").and_then(Value::as_int) != Some(VERSION) {
        return Err(format!("the question needs \"purr\":{VERSION}"));
    }
    let name = value
        .get("hook")
        .and_then(Value::as_str)
        .ok_or("the question needs a hook")?;
    let hook = Hook::named(name).ok_or_else(|| format!("unknown hook {name}"))?;
    if !plugin.asks(hook) {
        return Err(format!("{} does not run for {name}", plugin.name));
    }
    if plugin.confined()
        && if hook == Hook::Filter {
            purr_plugin::policy::filter::Batch::read(&value.to_string()).is_none()
        } else {
            purr_plugin::policy::Packet::read(&value.to_string()).is_none()
        }
    {
        return Err("expected a numeric policy_v1 projection".into());
    }
    Ok((hook, value.to_string()))
}

/// Print what the parsed answer would pass on, without empty change lists.
fn reply(answer: Answer) -> Value {
    let mut fields = Vec::new();
    if let Some(reason) = answer.refuse {
        fields.push(("refuse", Value::Str(reason)));
    }
    if let Some(message) = answer.message {
        fields.push(("message", Value::Str(message)));
    }
    if !answer.set.is_empty() {
        fields.push(("set", Value::Obj(answer.set)));
    }
    if !answer.env.is_empty() {
        let env = answer.env.into_iter().map(|(k, v)| (k, Value::from(v)));
        fields.push(("env", Value::object(env)));
    }
    Value::object(fields)
}

pub(crate) fn test(args: &[String]) -> Result<(), String> {
    let [verb, name, rest @ ..] = args else {
        return Err(HELP.into());
    };
    if verb != "test" {
        return Err(HELP.into());
    }
    let path = match rest {
        [] => purr_conf::find(),
        [flag, file] if flag == "--config" => Some(file.into()),
        [flag] if flag.starts_with("--config=") => Some(flag["--config=".len()..].into()),
        _ => return Err(HELP.into()),
    };
    let path = path.ok_or("no configuration found, use --config FILE")?;
    let loaded = purr_conf::load(&path).map_err(|e| e.to_string())?;
    let plugins = &loaded.cluster.params.plugins;
    let plugin = plugins.iter().find(|p| p.name == *name);
    let plugin = plugin.ok_or_else(|| format!("no plugin named {name}"))?;
    trusted(plugin)?;
    let (hook, line) = question(plugin)?;
    let env = [
        ("PATH".into(), "/usr/local/bin:/usr/bin:/bin".into()),
        ("SLURM_CLUSTER_NAME".into(), loaded.cluster.name.into()),
    ];
    let clean = !hook.in_command() && hook != Hook::TaskStart;
    let launch = run::Launch {
        command: &plugin.command,
        env: clean.then_some(&env),
        dir: clean.then_some(Path::new("/")),
        group: true,
    };
    let timeout = Duration::from_millis(plugin.timeout.0.unsigned_abs());
    let limit = if hook.in_controller() {
        16 << 20
    } else {
        1 << 20
    };
    let answer = run::once(&launch, &line, hook, limit, timeout)
        .map_err(|why| format!("plugin {name} {why}"))?;
    crate::say(&format!("{}\n", reply(answer)));
    Ok(())
}
