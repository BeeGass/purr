//! What a request for a step asks beyond its [`StepSpec`](super::StepSpec). It travels in
//! knocks of their own, so that a plain request reads the same to every version, and a node
//! of an older version says by name what it does not know.

use serde::{Deserialize, Serialize};

/// Options of `srun` that the nodes of a step need to know.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Extras {
    /// The file of `--multi-prog`, in place of a program. The arguments of the step that
    /// follow the first are appended to those of each task.
    pub multi_prog: Option<String>,
    /// `--task-prolog`: runs before each task, after `TaskProlog`.
    pub task_prolog: Option<String>,
    /// `--task-epilog`: runs after each task, before `TaskEpilog`.
    pub task_epilog: Option<String>,
    /// Which nodes of the job the step may use.
    pub nodes: NodeChoice,
    /// Grant the step, and start its tasks only at [`ToStep::Start`](super::ToStep::Start):
    /// what they need is on its way.
    pub held: bool,
    /// `--bcast`: the file that was sent there runs in place of the first argument.
    pub program: Option<Program>,
    /// Only carried by the dedicated rank-shell knocks. Keep ordinary
    /// StepWith, JoinWith and AttachWith byte-compatible.
    #[serde(skip)]
    pub rank_slot: Option<super::RankSlot>,
    /// Populated locally only by exact debugging knocks. No ordinary
    /// request, join, grant or stored job changes its encoding.
    #[serde(skip)]
    pub debug_pin: Option<[u8; 32]>,
    /// Set locally from OciStep or OciJoin. Legacy messages stay byte-compatible.
    #[serde(skip)]
    pub oci: Option<crate::oci::Bundle>,
}

impl Extras {
    /// True if a node that knows nothing of them would do the same.
    #[must_use]
    pub fn is_plain(&self) -> bool {
        *self == Self::default()
    }
}

/// A program that was sent to the nodes, as `srun --bcast` does.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Program {
    /// Its path.
    pub path: String,
    /// Each node has its own: its name follows the path, after a `_`.
    pub per_node: bool,
    /// Its libraries are in the directory of that path with `_libs` after it.
    pub libraries: bool,
}

/// `--relative`, `--nodelist` and `--exclude` of a step.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeChoice {
    /// Skip this many of the job's nodes.
    pub relative: u32,
    /// These have to be among the step's nodes.
    pub only: Vec<String>,
    /// These are not among them.
    pub without: Vec<String>,
}
