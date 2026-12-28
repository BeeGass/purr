//! Programs of a site that take part in what purr does, as the configuration names them; see
//! `docs/design/plugins.md`.

use serde::{Deserialize, Serialize};

use crate::time::Span;

/// Bound a filter request independently of the cluster-wide scheduler.
pub const MAX_CANDIDATES: usize = 512;

/// Static fields that a module can examine for one candidate. A changed
/// profile cannot silently inherit an approval for the same stable node ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Profile {
    /// Configured hardware threads.
    pub cpus: u32,
    /// Configured memory in MiB.
    pub memory: u64,
    /// Number of individually configured GPU devices.
    pub gpus: u32,
    /// Scheduling weight.
    pub weight: u32,
}

impl Profile {
    /// Fields used in the numeric filter ABI.
    #[must_use]
    pub fn of(node: &crate::cluster::NodeConfig) -> Self {
        Self {
            cpus: node.cpus(),
            memory: node.mem_mb,
            gpus: node.devices.iter().filter(|d| d.kind == "gpu").count() as u32,
            weight: node.weight,
        }
    }
}

/// Stable registry identity and the approved static profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Permit {
    /// Stable across configuration reloads and recovery.
    pub node: crate::ids::NodeIdx,
    /// Numeric profile on which approval was based.
    pub profile: Profile,
}

/// A missing policy leaves eligibility unchanged. Empty lists deny every
/// node. All other hard requirements still apply after this test.
#[must_use]
pub fn eligible(allowed: Option<&[Permit]>, id: crate::ids::NodeIdx, profile: Profile) -> bool {
    allowed.is_none_or(|nodes| {
        nodes
            .binary_search_by_key(&id, |p| p.node)
            .is_ok_and(|i| nodes[i].profile == profile)
    })
}

/// Most waiting requests at a resident plugin.
pub const QUEUE: usize = 1024;
/// Maximum total retained payload bytes in that queue.
pub const QUEUE_BYTES: usize = 64 << 20;

/// The subtraction is guarded so a huge request cannot wrap the charge.
#[must_use]
pub const fn queue_fits(count: usize, used: usize, more: usize) -> bool {
    count < QUEUE && used <= QUEUE_BYTES && more <= QUEUE_BYTES - used
}

/// Only one result grants permission. A distinguished zero declines the
/// request. Any other word is a protocol failure and must stop the worker.
#[must_use]
pub const fn policy_decision(word: i32) -> Option<bool> {
    match word {
        1 => Some(true),
        0 => Some(false),
        _ => None,
    }
}

/// What a plugin can be asked about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Hook {
    /// A job is submitted.
    Submit,
    /// A job is changed with `scontrol update`.
    Modify,
    /// `sbatch`, `srun` or `salloc` is about to use its options.
    CliDefaults,
    /// It is about to send the job.
    CliSubmit,
    /// The job has an id.
    CliSubmitted,
    /// Before the first process of a job on a node.
    JobStart,
    /// After its last.
    JobEnd,
    /// Before the tasks of a step on a node.
    StepStart,
    /// After them.
    StepEnd,
    /// In a task, before its program runs.
    TaskStart,
    /// A committed attempt record for an isolated accounting listener.
    Account,
    /// A pre-admission placement filter invoked once per submitted job.
    Filter,
}

impl Hook {
    /// Every hook.
    pub const ALL: [Self; 12] = [
        Self::Submit,
        Self::Modify,
        Self::CliDefaults,
        Self::CliSubmit,
        Self::CliSubmitted,
        Self::JobStart,
        Self::JobEnd,
        Self::StepStart,
        Self::StepEnd,
        Self::TaskStart,
        Self::Account,
        Self::Filter,
    ];

    /// What the configuration and the protocol call it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Submit => "submit",
            Self::Modify => "modify",
            Self::CliDefaults => "cli_defaults",
            Self::CliSubmit => "cli_submit",
            Self::CliSubmitted => "cli_submitted",
            Self::JobStart => "job_start",
            Self::JobEnd => "job_end",
            Self::StepStart => "step_start",
            Self::StepEnd => "step_end",
            Self::TaskStart => "task_start",
            Self::Account => "account",
            Self::Filter => "filter",
        }
    }

    /// The hook of this name.
    #[must_use]
    pub fn named(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|h| h.name() == name)
    }

    /// Asked by the controller.
    #[must_use]
    pub const fn in_controller(self) -> bool {
        matches!(
            self,
            Self::Submit | Self::Modify | Self::Account | Self::Filter
        )
    }

    /// Asked by `sbatch`, `srun` and `salloc`.
    #[must_use]
    pub const fn in_command(self) -> bool {
        matches!(
            self,
            Self::CliDefaults | Self::CliSubmit | Self::CliSubmitted
        )
    }

    /// Asked on the nodes of a job.
    #[must_use]
    pub const fn on_node(self) -> bool {
        !self.in_controller() && !self.in_command()
    }
}

/// An option that a plugin adds to `sbatch`, `srun` and `salloc`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginOption {
    /// The long name, without dashes.
    pub name: String,
    /// What its value is called in `--help`; none for an option without a value.
    pub value: Option<String>,
    /// What `--help` says it does.
    pub help: String,
}

/// The variable of a job's environment in which the value of a plugin's option travels.
#[must_use]
pub fn option_variable(option: &str) -> String {
    let name: String = option
        .chars()
        .map(|c| match c {
            '-' => '_',
            c => c.to_ascii_uppercase(),
        })
        .collect();
    format!("{OPTION_PREFIX}{name}")
}

/// What the variables of plugins' options begin with.
pub const OPTION_PREFIX: &str = "PURR_OPT_";

/// A plugin, from a `Plugin=` line of `purr.conf` or from `JobSubmitPlugins`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plugin {
    /// What messages and `purr plugin test` call it.
    pub name: String,
    /// The program and its arguments.
    pub command: Vec<String>,
    /// When it is asked.
    pub hooks: Vec<Hook>,
    /// How long an answer may take.
    pub timeout: Span,
    /// `OnFailure=allow`: go on without it if it fails, rather than refuse.
    pub allow_failure: bool,
    /// The options it adds to the commands.
    pub options: Vec<PluginOption>,
}

impl Plugin {
    /// Reserved command argument of the separately installed policy runner.
    pub const POLICY: &str = "--purr-policy-v1";

    /// Policy modules and endpoints are arguments to a trusted runner, never
    /// the program to execute. Ordinary Program entries cannot set this marker.
    #[must_use]
    pub fn confined(&self) -> bool {
        self.command.get(1).is_some_and(|s| s == Self::POLICY)
    }

    /// How long an answer may take unless the configuration says otherwise.
    pub const TIMEOUT: Span = Span::from_secs(10);

    /// True if it is asked about this.
    #[must_use]
    pub fn asks(&self, hook: Hook) -> bool {
        self.hooks.contains(&hook)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hooks_have_names_and_belong_somewhere() {
        for hook in Hook::ALL {
            assert_eq!(Hook::named(hook.name()), Some(hook));
            let places = [hook.in_controller(), hook.in_command(), hook.on_node()];
            assert_eq!(places.iter().filter(|p| **p).count(), 1, "{hook:?}");
        }
        assert_eq!(Hook::named("Submit"), None);
    }

    #[test]
    fn an_option_travels_in_a_variable_of_its_own() {
        assert_eq!(option_variable("scratch"), "PURR_OPT_SCRATCH");
        assert_eq!(option_variable("my-option2"), "PURR_OPT_MY_OPTION2");
    }
}
