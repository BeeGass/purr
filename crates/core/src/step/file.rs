//! A file sent to a node of a job, as `sbcast` and `srun --bcast` send it.

use serde::{Deserialize, Serialize};

use crate::ids::JobId;

/// Which file, and how it is to be written. Its content follows as the input of a step does:
/// [`ToStep::Stdin`](super::ToStep::Stdin) and then `StdinEnd`. The answer is
/// [`FromStep::Ended`](super::FromStep::Ended), or why not.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal flags (force, make_dir, remove)
pub struct FileSpec {
    /// The job.
    pub job: JobId,
    /// Where it goes: a fully qualified path.
    pub path: String,
    /// The permission bits.
    pub mode: u32,
    /// Bytes to come.
    pub size: u64,
    /// Access and modification times to give it, in nanoseconds since 1970.
    pub times: Option<(i64, i64)>,
    /// Replace what is there.
    pub force: bool,
    /// Create its directory if that is missing.
    pub make_dir: bool,
    /// Remove it, and its directory if that is empty, when the job ends.
    pub remove: bool,
}
