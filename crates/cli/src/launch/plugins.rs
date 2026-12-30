//! The plugins of a site that take part in the commands: their defaults, their checks and the
//! options that they add. Which there are the daemons leave in their run directory
//! ([`listing`]). A plugin of the commands is started for each question, runs as the user with
//! the user's environment, and is a help rather than a rule: rules belong to the controller.

use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

use purr_core::ids::JobId;
use purr_core::plugin::{Hook, Plugin, PluginOption, option_variable};
use purr_net::paths;
use purr_plugin::{Answer, Value, listing, run, trust};

use super::options::{Given, Key, builtin, table};
use super::{Cmd, Environment, Halt, Source, put, say, turn_down, warn};
use crate::opts::{Opt, Takes};

#[path = "spank_opts.rs"]
pub(crate) mod spank_opts;

#[cfg(test)]
mod tests;

/// The longest answer of a plugin of the commands.
const ANSWER: usize = 1 << 20;

/// An option with where it was written.
pub(crate) type Sourced = (Source, Key, Option<String>);

/// What the list of the run directory says.
struct Loaded {
    plugins: Vec<Plugin>,
    /// Declarative SPANK options discovered from `plugstack.conf`.
    spank: Vec<spank_opts::DiscoveredSpankOption>,
    /// The options of all of them, each with its name as the option table wants it.
    options: Vec<(&'static str, PluginOption)>,
    /// Who may have written what is run.
    owners: Vec<u32>,
    groups: Vec<u32>,
}

static LOADED: OnceLock<Loaded> = OnceLock::new();

/// Reads which plugins the commands of this host have to do with. Before the command line is
/// read, which may name their options. Where no list is left there is nothing to do.
pub(crate) fn load(cmd: Cmd) {
    LOADED.get_or_init(|| {
        let run_dir = paths::find_run_dir();
        let owners = owners(&run_dir);
        let groups = vec![0, rustix::process::getegid().as_raw()];
        let listed = read(&run_dir.join(listing::FILE), &owners, &groups);
        let plugins = listed.unwrap_or_else(|why| {
            cmd.warn(&format!("the plugins of this cluster are not used: {why}"));
            Vec::new()
        });
        let spank = match spank_opts::load_default(&run_dir, &owners, &groups) {
            Ok(Some(loaded)) => loaded.options,
            Ok(None) => Vec::new(),
            Err(why) => {
                cmd.warn(&format!(
                    "the SPANK options of this cluster are not used: {why}"
                ));
                Vec::new()
            }
        };
        Loaded::new_with_spank(plugins, spank, owners, groups)
    });
}

/// Who may have written the list and the programs: root, the user, and whoever runs the
/// system's scheduler, who alone could have made its directory.
fn owners(run_dir: &Path) -> Vec<u32> {
    let mut owners = vec![0, rustix::process::geteuid().as_raw()];
    if run_dir == Path::new(paths::SYSTEM_RUN_DIR) {
        owners.extend(std::fs::metadata(run_dir).map(|m| m.uid()).ok());
    }
    owners
}

fn read(file: &Path, owners: &[u32], groups: &[u32]) -> Result<Vec<Plugin>, String> {
    let text = match std::fs::read_to_string(file) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{}: {e}", file.display())),
    };
    trust::check(file, owners, groups)?;
    listing::read(&text).map_err(|why| format!("{}: {why}", file.display()))
}

impl Loaded {
    #[cfg(test)]
    fn new(plugins: Vec<Plugin>, owners: Vec<u32>, groups: Vec<u32>) -> Self {
        Self::new_with_spank(plugins, Vec::new(), owners, groups)
    }

    pub(super) fn new_with_spank(
        plugins: Vec<Plugin>,
        spank: Vec<spank_opts::DiscoveredSpankOption>,
        owners: Vec<u32>,
        groups: Vec<u32>,
    ) -> Self {
        let mut options: Vec<(&'static str, PluginOption)> = Vec::new();
        let extra = spank_opts::to_plugin_options(&spank);
        for option in plugins.iter().flat_map(|p| &p.options).chain(extra.iter()) {
            let taken = options.iter().any(|(name, _)| *name == option.name);
            if !taken && !builtin(&option.name) {
                // Once in the life of a command.
                let name = String::leak(option.name.clone());
                options.push((name, option.clone()));
            }
        }
        Self {
            plugins,
            spank,
            options,
            owners,
            groups,
        }
    }

    #[cfg(test)]
    pub(super) fn option_names(&self) -> Vec<&'static str> {
        self.options.iter().map(|(name, _)| *name).collect()
    }

    #[cfg(test)]
    pub(super) fn spank_env_updates(
        &self,
        given: &BTreeMap<u16, String>,
    ) -> Vec<(String, Option<String>)> {
        spank_opts::resolve_env_updates(&self.spank, &self.options, given)
    }

    fn asking(&self, hook: Hook) -> impl Iterator<Item = &Plugin> {
        self.plugins.iter().filter(move |p| p.asks(hook))
    }

    /// What `plugin` answers, or what is wrong with it.
    fn ask(&self, plugin: &Plugin, hook: Hook, question: &str) -> Result<Answer, String> {
        trust::check_command(&plugin.command, &self.owners, &self.groups)
            .map_err(|why| format!("is not run, since {why}"))?;
        let launch = run::Launch {
            command: &plugin.command,
            env: None,
            dir: None,
            // What the terminal sends to the command reaches the plugin as well.
            group: false,
        };
        let timeout = Duration::from_millis(u64::try_from(plugin.timeout.0).unwrap_or(0));
        run::once(&launch, question, hook, ANSWER, timeout).map_err(|why| why.to_string())
    }
}

/// Adds the options of the plugins to the table of a command.
pub(crate) fn add_to(table: &mut Vec<Opt<Key>>) {
    let Some(loaded) = LOADED.get() else {
        return;
    };
    for (i, (name, option)) in loaded.options.iter().enumerate() {
        let takes = match option.value {
            Some(_) => Takes::Value,
            None => Takes::Nothing,
        };
        table.push(Opt {
            long: name,
            short: None,
            takes,
            id: Key::Plugin(u16::try_from(i).unwrap_or(u16::MAX)),
            own: false,
        });
    }
}

/// The options of plugins for `--help`: name, what the value is called and what it does.
pub(crate) fn help() -> Vec<(&'static str, Option<&'static str>, &'static str)> {
    let options = LOADED.get().map_or(&[][..], |l| &l.options);
    options
        .iter()
        .map(|(name, o)| (*name, o.value.as_deref(), o.help.as_str()))
        .collect()
}

/// The variables of the plugins' options stand for them, as `SBATCH_` ones do for others.
pub(super) fn from_env(var: impl Fn(&str) -> Option<String>, out: &mut Vec<Given>) {
    let Some(loaded) = LOADED.get() else {
        return;
    };
    for (i, (_, option)) in loaded.options.iter().enumerate() {
        let text = var(&option_variable(&option.name))
            .or_else(|| spank_opts::fallback_env(&loaded.spank, &option.name, &var));
        let Some(text) = text else {
            continue;
        };
        let key = Key::Plugin(u16::try_from(i).unwrap_or(u16::MAX));
        match option.value {
            Some(_) => out.push((key, Some(text))),
            None if text != "0" => out.push((key, None)),
            None => {}
        }
    }
}

/// Puts what the options of plugins were given into a job's environment, in place of whatever
/// the variables of those options said before.
pub(crate) fn describe(given: &BTreeMap<u16, String>, env: &mut Environment) {
    let Some(loaded) = LOADED.get() else {
        return;
    };
    for (i, (_, option)) in loaded.options.iter().enumerate() {
        let variable = option_variable(&option.name);
        match u16::try_from(i).ok().and_then(|i| given.get(&i)) {
            Some(value) => put(env, variable, value.clone()),
            None => env.retain(|(name, _)| *name != *variable),
        }
    }
    if !loaded.spank.is_empty() {
        for (variable, value) in
            spank_opts::resolve_env_updates(&loaded.spank, &loaded.options, given)
        {
            match value {
                Some(value) => put(env, variable, value),
                None => env.retain(|(name, _)| *name != *variable),
            }
        }
    }
}

/// Whether plugins have a say about these options.
pub(super) fn take_part(options: &[Sourced]) -> bool {
    let asked = |p: &Plugin| p.asks(Hook::CliDefaults) || p.asks(Hook::CliSubmit);
    let only_to_tell = options
        .iter()
        .any(|(_, key, _)| matches!(key, Key::Help | Key::Version));
    !only_to_tell && LOADED.get().is_some_and(|l| l.plugins.iter().any(asked))
}

/// The options once the plugins have had their say: their defaults first, which anything else
/// overrides, then what was given, then what they made of all of it.
pub(super) fn consult(
    cmd: Cmd,
    given: Vec<Sourced>,
    operands: &[String],
) -> Result<Vec<Sourced>, Halt> {
    let Some(loaded) = LOADED.get() else {
        return Ok(given);
    };
    let table = table(cmd);
    let test = given.iter().any(|(_, key, _)| *key == Key::TestOnly);
    let mut options = Vec::new();
    for plugin in loaded.asking(Hook::CliDefaults) {
        let question = question(cmd, Hook::CliDefaults, []);
        let answer = loaded.ask(plugin, Hook::CliDefaults, &question);
        take(cmd, plugin, answer, test, |set| {
            apply(&table, set, Source::Default, &mut options)
        })?;
    }
    options.extend(given);
    for plugin in loaded.asking(Hook::CliSubmit) {
        let argv = operands.to_vec();
        let about = [
            ("options", in_effect(&table, &options)),
            ("argv", argv.into()),
        ];
        let question = question(cmd, Hook::CliSubmit, about);
        let answer = loaded.ask(plugin, Hook::CliSubmit, &question);
        take(cmd, plugin, answer, test, |set| {
            apply(&table, set, Source::Plugin, &mut options)
        })?;
    }
    Ok(options)
}

/// Tells the plugins that want to know which id a job or step of this command has got.
pub(crate) fn submitted(cmd: Cmd, job: JobId, step: Option<u32>) {
    let Some(loaded) = LOADED.get() else {
        return;
    };
    for plugin in loaded.asking(Hook::CliSubmitted) {
        let about = [("job", job.0.into()), ("step", step.into())];
        let question = question(cmd, Hook::CliSubmitted, about);
        match loaded.ask(plugin, Hook::CliSubmitted, &question) {
            Ok(answer) => answer.lines().for_each(|line| say(cmd, line, false)),
            // The job is there, so there is nothing to refuse.
            Err(why) => warn(cmd, &format!("the {} plugin {why}", plugin.name)),
        }
    }
}

fn question(
    cmd: Cmd,
    hook: Hook,
    about: impl IntoIterator<Item = (&'static str, Value)>,
) -> String {
    let uid = rustix::process::getuid().as_raw();
    let user = purr_sys::user::by_uid(uid).map(|u| u.name);
    let cwd = std::env::current_dir().ok();
    let cwd = cwd.map(|d| d.to_string_lossy().into_owned());
    let who = [
        ("command", cmd.name().into()),
        ("uid", uid.into()),
        ("gid", rustix::process::getgid().as_raw().into()),
        ("user", user.into()),
        ("cwd", cwd.into()),
    ];
    purr_plugin::question(hook, who.into_iter().chain(about)).to_string()
}

/// Passes on what an answer says and takes over what it sets. The command ends if the plugin
/// refuses, or failed and the site does not let it go on then.
fn take(
    cmd: Cmd,
    plugin: &Plugin,
    answer: Result<Answer, String>,
    test: bool,
    set: impl FnOnce(&[(String, Value)]) -> Result<(), String>,
) -> Result<(), Halt> {
    let done = answer.and_then(|answer| {
        let refused = answer.refuse.is_some();
        answer.lines().for_each(|line| say(cmd, line, refused));
        match answer.refuse {
            Some(why) => Ok(Err(turn_down(cmd, &why, test))),
            None => set(&answer.set).map(Ok),
        }
    });
    done.unwrap_or_else(|why| {
        let what = format!("the {} plugin {why}", plugin.name);
        if plugin.allow_failure {
            warn(cmd, &what);
            Ok(())
        } else {
            Err(turn_down(cmd, &what, test))
        }
    })
}

/// Takes over what an answer sets: each option that it names replaces every earlier setting of
/// it, or with `null` removes them. Nothing is changed unless all of it can be.
fn apply(
    table: &[Opt<Key>],
    set: &[(String, Value)],
    from: Source,
    options: &mut Vec<Sourced>,
) -> Result<(), String> {
    let mut changes = Vec::new();
    for (name, value) in set {
        let unfit =
            |o: &&Opt<Key>| matches!(o.id, Key::Help | Key::Version | Key::Wrap | Key::GpuSharing);
        let option = table.iter().find(|o| o.long == name && !unfit(o));
        let option = option.ok_or_else(|| format!("sets --{name}, which it cannot"))?;
        let value = match (value, option.takes) {
            (Value::Null, _) | (Value::Bool(false), Takes::Nothing) => None,
            (Value::Bool(true), Takes::Nothing | Takes::Maybe) => Some(None),
            (Value::Str(v), Takes::Value | Takes::Maybe) => Some(Some(v.clone())),
            (Value::Int(n), Takes::Value | Takes::Maybe) => Some(Some(n.to_string())),
            _ => return Err(format!("gives --{name} a value that it cannot have")),
        };
        changes.push((option.id, value));
    }
    for (key, value) in changes {
        // A label is added to the others.
        if key != Key::JobLabel || value.is_none() {
            options.retain(|(_, other, _)| !same(*other, key));
        }
        options.extend(value.map(|v| (from, key, v)));
    }
    Ok(())
}

/// Whether two options set the same thing, so that the later one replaces the earlier.
fn same(a: Key, b: Key) -> bool {
    let memory = |k| matches!(k, Key::Mem | Key::MemPerCpu | Key::MemPerGpu);
    a == b || memory(a) && memory(b)
}

/// The options in effect by their long names, the last setting of each.
fn in_effect(table: &[Opt<Key>], options: &[Sourced]) -> Value {
    let mut last: Vec<(Key, Value)> = Vec::new();
    for (_, key, value) in options {
        last.retain(|(other, _)| !same(*other, *key));
        let value = value.clone().map_or(Value::Bool(true), Value::Str);
        last.push((*key, value));
    }
    let named = last.into_iter().filter_map(|(key, value)| {
        let option = table.iter().find(|o| o.id == key)?;
        Some((option.long, value))
    });
    Value::object(named)
}
