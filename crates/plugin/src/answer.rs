//! What a plugin answers. Read strictly: a field that purr does not know, or one that a hook
//! does not take, makes the whole answer wrong, so that a misspelt `refuse` cannot let a job
//! through.

use purr_core::plugin::Hook;

use crate::json::Value;

#[cfg(test)]
mod tests;

/// The longest message that is passed on.
const MESSAGE: usize = 64 << 10;

/// Most variables that one answer may change.
const VARIABLES: usize = 10_000;

/// An answer.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Answer {
    /// `set`: fields and their new values; `null` removes one.
    pub set: Vec<(String, Value)>,
    /// `env`: variables and their new values; none to remove one.
    pub env: Vec<(String, Option<String>)>,
    /// `message`: for the user.
    pub message: Option<String>,
    /// `refuse`: no, and why.
    pub refuse: Option<String>,
}

/// Whether a hook changes something of the job or of the options.
const fn sets(hook: Hook) -> bool {
    matches!(
        hook,
        Hook::Submit | Hook::Modify | Hook::CliDefaults | Hook::CliSubmit
    )
}

/// Whether a hook changes an environment.
const fn changes_env(hook: Hook) -> bool {
    matches!(
        hook,
        Hook::Submit | Hook::JobStart | Hook::StepStart | Hook::TaskStart
    )
}

fn text(value: &Value, name: &str, most: usize) -> Result<String, String> {
    let text = value.as_str().ok_or(format!("{name} is not a string"))?;
    if text.len() > most {
        return Err(format!("{name} is longer than {most} bytes"));
    }
    Ok(text.to_owned())
}

/// The changes of an `env` member.
fn variables(value: &Value) -> Result<Vec<(String, Option<String>)>, String> {
    let members = value.as_object().ok_or("env is not an object")?;
    if members.len() > VARIABLES {
        return Err(format!("env names more than {VARIABLES} variables"));
    }
    members
        .iter()
        .map(|(name, value)| {
            if name.is_empty() || name.contains(['=', '\0']) {
                return Err(format!("{name:?} is not the name of a variable"));
            }
            let value = match value {
                Value::Null => None,
                Value::Str(value) if !value.contains('\0') => Some(value.clone()),
                _ => return Err(format!("the value of {name} is not a string")),
            };
            Ok((name.clone(), value))
        })
        .collect()
}

impl Answer {
    /// Reads one line that answers a question about `hook`.
    pub fn read(line: &str, hook: Hook) -> Result<Self, String> {
        let value = Value::parse(line.trim()).map_err(|e| format!("not JSON: {e}"))?;
        let members = value.as_object().ok_or("not a JSON object")?;
        let mut answer = Self::default();
        for (name, value) in members {
            match name.as_str() {
                "set" if sets(hook) => {
                    let set = value.as_object().ok_or("set is not an object")?;
                    answer.set = set.to_vec();
                }
                "env" if changes_env(hook) => answer.env = variables(value)?,
                "message" => answer.message = Some(text(value, name, MESSAGE)?),
                "refuse" if hook != Hook::CliSubmitted => {
                    let why = text(value, name, MESSAGE)?;
                    if why.is_empty() {
                        return Err("refuse gives no reason".to_owned());
                    }
                    answer.refuse = Some(why);
                }
                "set" | "env" | "refuse" => {
                    return Err(format!("{} takes no {name:?}", hook.name()));
                }
                _ => return Err(format!("unknown member {name:?}")),
            }
        }
        if hook.on_node() {
            for (name, _) in &answer.env {
                if !task_variable(name) {
                    return Err(format!("the node cannot set or remove {name:?}"));
                }
            }
        }
        Ok(answer)
    }

    /// The lines of its message.
    pub fn lines(&self) -> impl Iterator<Item = &str> {
        self.message.iter().flat_map(|m| m.lines())
    }
}

/// Node plugins can add ordinary task variables. Only the launcher selects devices,
/// describes the allocation and hands a task its control channels.
fn task_variable(name: &str) -> bool {
    let mut bytes = name.bytes();
    let first = bytes
        .next()
        .is_some_and(|c| c == b'_' || c.is_ascii_alphabetic());
    let valid = first && bytes.all(|c| c == b'_' || c.is_ascii_alphanumeric());
    let reserved = [
        "SLURM_", "SLURMD_", "PURR_", "PMI_", "PMIX_", "LD_", "DYLD_",
    ];
    valid
        && !reserved.iter().any(|p| name.starts_with(p))
        && !matches!(
            name,
            "CUDA_VISIBLE_DEVICES"
                | "ROCR_VISIBLE_DEVICES"
                | "HIP_VISIBLE_DEVICES"
                | "GPU_DEVICE_ORDINAL"
                | "ZE_AFFINITY_MASK"
                | "NVIDIA_VISIBLE_DEVICES"
                | "BASH_ENV"
                | "ENV"
                | "IFS"
        )
}
