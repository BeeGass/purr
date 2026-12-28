//! The plugins of a configuration: those that `JobSubmitPlugins` and `CliFilterPlugins` of
//! `slurm.conf` ask for, which `purr-lua` provides, and the `Plugin=` lines of `purr.conf`.
//! What `plugstack.conf` asks for is not provided, and is said.

use std::path::{Path, PathBuf};

use purr_core::plugin::{Hook, Plugin, PluginOption};
use purr_core::time::Span;

use crate::load::{Builder, Field, list};
use crate::syntax::{Line, Place};
use crate::{ConfError, grammar};

#[cfg(test)]
mod tests;

/// The program that runs `job_submit.lua` and `cli_filter.lua`.
const BRIDGE: &str = "purr-lua";

/// What the files say about plugins, until it can be put together.
#[derive(Default)]
pub(crate) struct Wanted {
    /// The entries of `JobSubmitPlugins` and `CliFilterPlugins`.
    pub(crate) submit: Vec<(Place, String)>,
    pub(crate) filter: Vec<(Place, String)>,
    /// `cli_filter_lua_path` of `CliFilterParameters`.
    pub(crate) filter_script: Option<PathBuf>,
    /// `PlugStackConfig`.
    pub(crate) plugstack: Option<(Place, PathBuf)>,
    /// `LuaPlugin` of `purr.conf`.
    pub(crate) bridge: Option<PathBuf>,
}

impl Wanted {
    /// Takes `CliFilterParameters`.
    pub(crate) fn filter_parameters(&mut self, b: &mut Builder, f: Field<'_>) {
        for item in list(f.text) {
            match item.split_once('=') {
                Some(("cli_filter_lua_path", path)) => self.filter_script = Some(path.into()),
                _ => b.notice(f.place, &item, false, "has no effect in purr"),
            }
        }
    }
}

/// Where `purr-lua` is looked for: beside this program, then where packages put helpers.
fn bridge() -> PathBuf {
    let beside = std::env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.join(BRIDGE)));
    let others = [
        PathBuf::from("/usr/libexec/purr").join(BRIDGE),
        PathBuf::from("/usr/lib/purr").join(BRIDGE),
    ];
    let found = beside.iter().chain(&others).find(|p| p.is_file());
    found.cloned().or(beside).unwrap_or_else(|| BRIDGE.into())
}

/// The plugin that runs one of Slurm's Lua scripts.
fn lua(program: &Path, kind: &str, script: &Path, hooks: &[Hook]) -> Plugin {
    let text = |p: &Path| p.to_string_lossy().into_owned();
    Plugin {
        name: format!("{kind}/lua"),
        command: vec![text(program), kind.to_owned(), text(script)],
        hooks: hooks.to_vec(),
        timeout: Plugin::TIMEOUT,
        allow_failure: false,
        options: Vec::new(),
    }
}

/// The names of an entry such as `lua` or `job_submit/lua` of the list of this kind.
fn is_lua(entry: &str, kind: &str) -> bool {
    let name = entry.strip_prefix(kind).and_then(|e| e.strip_prefix('/'));
    name.unwrap_or(entry) == "lua"
}

/// One of Slurm's lists of plugins, and what its `lua` plugin runs.
struct List<'a> {
    entries: &'a [(Place, String)],
    kind: &'static str,
    key: &'static str,
    script: &'a Path,
    hooks: &'static [Hook],
}

/// Puts the plugins of slurm.conf together. `dir` holds the configuration and the scripts.
fn of_slurm(b: &mut Builder, wanted: &Wanted, dir: &Path) -> Vec<Plugin> {
    // The controller and clients may run in different directories. Give the helper
    // absolute paths, including when --config was relative.
    let dir = std::path::absolute(dir).unwrap_or_else(|_| dir.to_owned());
    let bridge = wanted.bridge.as_ref().map_or_else(bridge, |p| dir.join(p));
    let submit_script = dir.join("job_submit.lua");
    let filter_script = wanted
        .filter_script
        .as_deref()
        .unwrap_or(Path::new("cli_filter.lua"));
    let filter_script = dir.join(filter_script);
    let lists = [
        List {
            entries: &wanted.submit,
            kind: "job_submit",
            key: "JobSubmitPlugins",
            script: &submit_script,
            hooks: &[Hook::Submit, Hook::Modify],
        },
        List {
            entries: &wanted.filter,
            kind: "cli_filter",
            key: "CliFilterPlugins",
            script: &filter_script,
            hooks: &[Hook::CliDefaults, Hook::CliSubmit, Hook::CliSubmitted],
        },
    ];
    let mut plugins = Vec::new();
    for list in lists {
        let (kind, key, script) = (list.kind, list.key, list.script);
        for (place, entry) in list.entries {
            if !is_lua(entry, kind) {
                let why = format!("purr does not have {entry}; what it does is not done");
                b.notice(place, key, true, &why);
                continue;
            }
            let needed = [(bridge.as_path(), "purr-lua"), (script, "the script")];
            let missing = needed.into_iter().find(|(path, _)| !path.is_file());
            if let Some((path, what)) = missing {
                let why = format!(
                    "{what} is not at {}: nothing is accepted until it is",
                    path.display()
                );
                b.notice(place, key, true, &why);
            }
            plugins.push(lua(&bridge, kind, script, list.hooks));
        }
    }
    plugins
}

/// True if a plugstack.conf asks for anything.
fn lists_plugins(path: &Path) -> bool {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    text.lines()
        .map(|line| line.split('#').next().unwrap_or_default().trim())
        .any(|line| !line.is_empty())
}

/// Reads one `Plugin=` line.
fn line(b: &mut Builder, line: &Line) -> Result<Plugin, ConfError> {
    let place = &line.place;
    let mut plugin = Plugin {
        timeout: Plugin::TIMEOUT,
        ..Plugin::default()
    };
    let mut endpoint: Option<(&str, &str)> = None;
    let mut runner: Option<&str> = None;
    let plain = |s: &str, extra: &str| {
        let fine = |c: char| c.is_ascii_alphanumeric() || extra.contains(c);
        !s.is_empty() && s.len() <= 40 && !s.starts_with('-') && s.chars().all(fine)
    };
    for (key, text) in &line.pairs {
        let f = Field { place, key, text };
        match key.to_ascii_lowercase().as_str() {
            "plugin" => {
                if !plain(text, "-_.") {
                    return Err(place.error(format!("\"{text}\" is not a usable plugin name")));
                }
                plugin.name.clone_from(text);
            }
            "program" => {
                if !plugin.command.is_empty() {
                    return Err(place.error("a plugin needs a single Program"));
                }
                plugin.command = text.split_whitespace().map(str::to_owned).collect();
                if !plugin.command.first().is_some_and(|p| p.starts_with('/')) {
                    return Err(place.error("Program needs the full path of a program"));
                }
                if plugin.confined() {
                    return Err(place.error("use Wasm or Socket to configure a policy runner"));
                }
            }
            "wasm" | "socket" | "policyrunner" => {
                let path = Path::new(text);
                if !path.is_absolute()
                    || path
                        .components()
                        .any(|c| c == std::path::Component::ParentDir)
                    || text.len() > 4096
                    || text.chars().any(char::is_control)
                {
                    return Err(place.error(format!(
                        "{key} needs an absolute path without parent traversal"
                    )));
                }
                if key.eq_ignore_ascii_case("policyrunner") {
                    if runner.replace(text).is_some() {
                        return Err(place.error("duplicate PolicyRunner"));
                    }
                } else {
                    let mode = if key.eq_ignore_ascii_case("wasm") {
                        "wasm"
                    } else {
                        "socket"
                    };
                    if endpoint.replace((mode, text)).is_some() {
                        return Err(place.error("choose one Wasm module or Socket endpoint"));
                    }
                }
            }
            "hooks" => {
                for name in list(text) {
                    let hook = Hook::named(&name.to_ascii_lowercase());
                    let hook = hook.ok_or_else(|| {
                        let all: Vec<&str> = Hook::ALL.iter().map(|h| h.name()).collect();
                        let all = all.join(", ");
                        place.error(format!("there is no hook \"{name}\"; there are {all}"))
                    })?;
                    if !plugin.hooks.contains(&hook) {
                        plugin.hooks.push(hook);
                    }
                }
            }
            "timeout" => {
                let seconds = text.parse::<u32>().ok().map(|s| Span::from_secs(s.into()));
                let span = seconds.map_or_else(|| grammar::exact(text), Ok);
                let span = span.map_err(|_| f.wrong())?;
                if !(Span::from_secs(1)..=Span::from_mins(60)).contains(&span) {
                    return Err(place.error("Timeout is between 1s and 1h"));
                }
                plugin.timeout = span;
            }
            "onfailure" => {
                plugin.allow_failure = match text.to_ascii_lowercase().as_str() {
                    "refuse" => false,
                    "allow" => true,
                    _ => return Err(f.wrong()),
                }
            }
            "option" => {
                if !plain(text, "-") || text.chars().any(|c| c.is_ascii_uppercase()) {
                    let why = "an option is named in small letters, digits and hyphens";
                    return Err(place.error(format!("{why}: \"{text}\"")));
                }
                plugin.options.push(PluginOption {
                    name: text.clone(),
                    value: None,
                    help: String::new(),
                });
            }
            "value" | "help" => {
                let Some(option) = plugin.options.last_mut() else {
                    return Err(place.error(format!("{key} needs an Option before it")));
                };
                if text.len() > 200 || text.chars().any(char::is_control) {
                    return Err(f.wrong());
                }
                if key.eq_ignore_ascii_case("value") {
                    option.value = Some(text.clone());
                } else {
                    option.help.clone_from(text);
                }
            }
            _ => b.notice(place, key, true, "not a setting of a Plugin line"),
        }
    }
    if let Some((mode, path)) = endpoint {
        if !plugin.command.is_empty()
            || !plugin.options.is_empty()
            || plugin.allow_failure
            || plugin.timeout > Span::from_secs(30)
            || plugin.hooks.iter().any(|h| !h.in_controller())
        {
            return Err(place.error("isolated policies require controller hooks, no Program or options, Timeout at most 30s and OnFailure=refuse"));
        }
        if plugin.asks(Hook::Account) && (mode != "socket" || plugin.hooks.len() != 1) {
            return Err(place.error("account requires a dedicated Socket sink"));
        }
        let mode = if plugin.asks(Hook::Filter) {
            if mode != "wasm" || plugin.hooks.len() != 1 {
                return Err(place.error("filter requires a dedicated Wasm module"));
            }
            "filter"
        } else {
            mode
        };
        let runner = runner.unwrap_or("/usr/libexec/purr/purr-policy");
        plugin.command = vec![
            runner.into(),
            Plugin::POLICY.into(),
            mode.into(),
            path.into(),
        ];
    } else if runner.is_some() || plugin.asks(Hook::Account) || plugin.asks(Hook::Filter) {
        return Err(place.error("PolicyRunner, account and filter require a confined policy"));
    }
    let lacking = [
        (plugin.command.is_empty(), "a Program"),
        (plugin.hooks.is_empty(), "Hooks"),
    ];
    if let Some((_, what)) = lacking.into_iter().find(|l| l.0) {
        return Err(place.error(format!("Plugin \"{}\" needs {what}", plugin.name)));
    }
    Ok(plugin)
}

/// All plugins: those of slurm.conf first, then the lines of purr.conf, in order.
pub(crate) fn assemble(
    b: &mut Builder,
    wanted: &Wanted,
    lines: &[Line],
    dir: &Path,
) -> Result<Vec<Plugin>, ConfError> {
    let mut plugins = of_slurm(b, wanted, dir);
    for l in lines {
        let plugin = line(b, l)?;
        if plugins.iter().any(|p| p.name == plugin.name) {
            return Err(l
                .place
                .error(format!("Plugin \"{}\" is configured twice", plugin.name)));
        }
        for option in &plugin.options {
            let taken = plugins.iter().flat_map(|p| &p.options);
            if taken
                .chain(&plugin.options)
                .filter(|o| o.name == option.name)
                .count()
                > 1
            {
                return Err(l
                    .place
                    .error(format!("option \"{}\" is declared twice", option.name)));
            }
        }
        plugins.push(plugin);
    }
    if b.strict {
        if let Some((place, _)) = &wanted.plugstack {
            return Err(place.error("use [[plugins]] in a unified configuration"));
        }
        return Ok(plugins);
    }
    let stack = wanted.plugstack.clone();
    let stack = stack.unwrap_or_else(|| {
        let start = Place {
            file: dir.join("slurm.conf").into(),
            line: 0,
        };
        (start, dir.join("plugstack.conf"))
    });
    if lists_plugins(&stack.1) {
        let why = format!("SPANK plugins of {} are not loaded", stack.1.display());
        b.notice(&stack.0, "PlugStackConfig", true, &why);
    }
    Ok(plugins)
}
