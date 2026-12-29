//! The list of the plugins that the commands of a host have to do with. The daemons leave it in
//! their run directory, so that a command needs neither the configuration nor a round trip to
//! learn of them, and where there is none it is done after one look.

use purr_core::plugin::{Hook, Plugin, PluginOption};
use purr_core::time::Span;

use crate::{VERSION, Value};

#[cfg(test)]
mod tests;

/// The name of the file in the run directory.
pub const FILE: &str = "plugins.json";

/// The list of those of `plugins` that are asked by the commands or add options to them; none
/// if there are no such plugins.
pub fn write(plugins: &[Plugin]) -> Option<String> {
    let entries: Vec<Value> = plugins
        .iter()
        .filter(|p| !p.options.is_empty() || p.hooks.iter().any(|h| h.in_command()))
        .map(entry)
        .collect();
    if entries.is_empty() {
        return None;
    }
    let list = [
        ("purr", Value::Int(VERSION)),
        ("plugins", Value::Arr(entries)),
    ];
    Some(format!("{}\n", Value::object(list)))
}

fn entry(plugin: &Plugin) -> Value {
    let hooks = plugin.hooks.iter().filter(|h| h.in_command());
    let options = plugin.options.iter().map(|o| {
        Value::object([
            ("name", o.name.as_str().into()),
            ("value", o.value.clone().into()),
            ("help", o.help.as_str().into()),
        ])
    });
    Value::object([
        ("name", plugin.name.as_str().into()),
        ("command", plugin.command.clone().into()),
        (
            "hooks",
            Value::Arr(hooks.map(|h| h.name().into()).collect()),
        ),
        ("timeout_ms", Value::Int(plugin.timeout.0)),
        ("allow_failure", plugin.allow_failure.into()),
        ("options", Value::Arr(options.collect())),
    ])
}

/// The plugins of such a list.
pub fn read(text: &str) -> Result<Vec<Plugin>, String> {
    let list = Value::parse(text.trim_end())?;
    if list.get("purr").and_then(Value::as_int) != Some(VERSION) {
        return Err("it is not of this version".to_owned());
    }
    let entries = list.get("plugins").and_then(Value::as_array);
    let entries = entries.ok_or("it names no plugins")?;
    entries.iter().map(plugin).collect()
}

fn plugin(entry: &Value) -> Result<Plugin, String> {
    let wrong = || "an entry is not complete".to_owned();
    let text = |value: &Value, key| value.get(key).and_then(Value::as_str).map(str::to_owned);
    let array = |key| entry.get(key).and_then(Value::as_array).ok_or_else(wrong);
    let option = |o: &Value| {
        Some(PluginOption {
            name: text(o, "name")?,
            value: text(o, "value"),
            help: text(o, "help")?,
        })
    };
    Ok(Plugin {
        name: text(entry, "name").ok_or_else(wrong)?,
        command: array("command")?
            .iter()
            .map(|a| a.as_str().map(str::to_owned).ok_or_else(wrong))
            .collect::<Result<_, _>>()?,
        hooks: array("hooks")?
            .iter()
            .filter_map(|h| h.as_str().and_then(Hook::named))
            .collect(),
        timeout: Span(
            entry
                .get("timeout_ms")
                .and_then(Value::as_int)
                .ok_or_else(wrong)?,
        ),
        allow_failure: entry
            .get("allow_failure")
            .and_then(Value::as_bool)
            .ok_or_else(wrong)?,
        options: array("options")?
            .iter()
            .map(|o| option(o).ok_or_else(wrong))
            .collect::<Result<_, _>>()?,
    })
}
