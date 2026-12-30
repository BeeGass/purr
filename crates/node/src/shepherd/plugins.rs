//! Programs named by the site. Only the launch order from the controller names a
//! program. Job and step requests can supply data, never a command to run as root.

#[path = "spank_hooks.rs"]
pub(super) mod spank_hooks;
mod task;

use std::io;
use std::path::Path;

use purr_core::job::{Exit, StepId};
use purr_core::plugin::{Hook, Plugin, option_variable};
use purr_plugin::{Answer, Value, question, run, trust};

use super::step::Step;
use super::{Shepherd, log, shorten, span};
use crate::env::Env;

pub(super) type Changes = Vec<(String, Option<String>)>;
const ANSWER: usize = 1 << 20;

fn apply(changes: &Changes, env: &mut Env) {
    for (name, value) in changes {
        match value {
            Some(value) => env.set(name, value),
            None => env.unset(name),
        }
    }
}

/// Only an administrator or the user running a private node may choose the program.
fn check(plugin: &Plugin) -> io::Result<()> {
    let uid = rustix::process::geteuid().as_raw();
    let gid = rustix::process::getegid().as_raw();
    trust::check_command(&plugin.command, &[uid], &[0, gid]).map_err(io::Error::other)
}

/// A deliberate refusal stands even if the site tolerates plugin failures.
fn decided(plugin: &Plugin, hook: Hook, answer: io::Result<Answer>) -> io::Result<Changes> {
    let name = &plugin.name;
    let failed = |reason: String| {
        io::Error::other(shorten(format!(
            "plugin {name} at {}: {reason}",
            hook.name()
        )))
    };
    match answer {
        Err(e) if plugin.allow_failure => {
            log(failed(e.to_string()));
            Ok(Vec::new())
        }
        Err(e) => Err(failed(e.to_string())),
        Ok(answer) => {
            if let Some(message) = answer.message {
                log(format!("plugin {name}: {:?}", shorten(message)));
            }
            if let Some(reason) = answer.refuse {
                return Err(failed(reason));
            }
            Ok(answer.env)
        }
    }
}

impl Shepherd {
    pub(super) fn apply_site_env(&self, step: &Step, env: &mut Env) {
        apply(&self.plugin_env, env);
        apply(&step.plugin_env, env);
    }

    /// Options are untrusted like any other user input. Do not put them into a
    /// privileged process's environment. A step may supply its own values.
    fn options(&self, plugin: &Plugin, step: Option<&Step>) -> Value {
        if plugin.options.is_empty() {
            return Value::Obj(Vec::new());
        }
        let job = Env::from_block(&self.order.launch.env);
        let extra = step.map(|s| Env::from_block(&s.plan.env));
        Value::object(plugin.options.iter().filter_map(|option| {
            let name = option_variable(&option.name);
            let value = extra
                .as_ref()
                .and_then(|env| env.get(&name))
                .or_else(|| job.get(&name))?;
            let value = if option.value.is_some() {
                Value::Str(String::from_utf8_lossy(value).into_owned())
            } else {
                Value::Bool(value != b"0")
            };
            Some((&option.name, value))
        }))
    }

    fn plugin_question(
        &self,
        plugin: &Plugin,
        hook: Hook,
        step: Option<&Step>,
        task: Option<u32>,
        exit: Option<Exit>,
    ) -> String {
        let info = &self.info;
        let spec = &info.spec;
        let step_id = step.map(|s| match s.plan.id {
            StepId::Batch => Value::from("batch"),
            StepId::Num(id) => Value::from(id),
        });
        let exit = exit.map(|e| {
            Value::object([
                ("code", Value::from(u32::from(e.code))),
                ("signal", Value::from(u32::from(e.signal))),
            ])
        });
        question(
            hook,
            [
                ("cluster", Value::from(&info.cluster)),
                ("node", (&info.peers[self.rank].name).into()),
                ("job", info.run.job.0.into()),
                ("attempt", info.run.attempt.into()),
                ("uid", spec.cred.uid.into()),
                ("gid", spec.cred.gid.into()),
                ("user", (&self.user).into()),
                ("partition", (&info.partition).into()),
                ("account", spec.account.as_ref().into()),
                ("qos", spec.qos.as_ref().into()),
                ("scope", spec.scope.as_ref().into()),
                ("step", step_id.into()),
                ("rank", task.into()),
                ("exit", exit.into()),
                ("options", self.options(plugin, step)),
            ],
        )
        .to_string()
    }

    /// Start and end hooks run with the same identity as the site's prolog. A failed
    /// cleanup must not suppress other cleanups.
    pub(super) fn site_hooks(
        &self,
        hook: Hook,
        step: Option<&Step>,
        exit: Option<Exit>,
    ) -> io::Result<Changes> {
        let mut changes = Changes::new();
        let mut failure = None;
        for plugin in self.order.params.plugins.iter().filter(|p| p.asks(hook)) {
            let ask = || {
                check(plugin)?;
                let input = self.plugin_question(plugin, hook, step, None, exit);
                let mut env = self.hook_env(hook.name());
                env.set("PATH", "/usr/sbin:/usr/bin:/sbin:/bin");
                let pairs = Self::hook_variables(&env);
                let launch = run::Launch {
                    command: &plugin.command,
                    env: Some(&pairs),
                    dir: Some(Path::new("/")),
                    group: true,
                };
                run::once(&launch, &input, hook, ANSWER, span(plugin.timeout))
                    .map_err(io::Error::other)
            };
            match decided(plugin, hook, ask()) {
                Ok(values) => changes.extend(values),
                Err(e) if exit.is_none() => return Err(e),
                Err(e) => {
                    failure.get_or_insert(e);
                }
            }
        }
        failure.map_or(Ok(changes), Err)
    }

    pub(super) fn task_hooks(
        &self,
        step: &Step,
        rank: u32,
        cpus: &[usize],
        env: &mut Env,
    ) -> io::Result<()> {
        let hook = Hook::TaskStart;
        for plugin in self.order.params.plugins.iter().filter(|p| p.asks(hook)) {
            let answer = check(plugin).and_then(|()| {
                let input = self.plugin_question(plugin, hook, Some(step), Some(rank), None);
                self.ask_as_task(step, cpus, env, plugin, &input)
            });
            apply(&decided(plugin, hook, answer)?, env);
        }
        self.spank_task_hook_env(step, rank, env)
    }
}
