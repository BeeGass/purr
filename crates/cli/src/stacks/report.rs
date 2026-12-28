//! What the part on a node tells the command, a line at a time.
//!
//! A line holds one process, so that the lines of several nodes can be mixed: `srun` passes on
//! whole lines of each task, up to 64 KiB.

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

/// Starts every line of a report. The number changes with what follows it, so that a node that
/// runs another version is not misread.
const PREFIX: &str = "purr-stacks:1:";

/// What one line says.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Record {
    pub(super) node: String,
    /// Absent if the node has no process of the job.
    pub(super) process: Option<Process>,
}

/// One process.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Process {
    pub(super) pid: u32,
    /// `batch`, a number, or empty if unknown.
    pub(super) step: String,
    /// What the launcher of the program calls it, such as `SLURM_PROCID`.
    pub(super) rank: Option<u32>,
    pub(super) command: String,
    /// Where its first thread stands.
    pub(super) main: Waits,
    /// Where its other threads stand, and how many at each place.
    pub(super) others: Vec<(u32, Waits)>,
    /// The Python stacks, or why there are none; nothing for other programs.
    pub(super) python: Option<Result<String, String>>,
}

/// Where a thread stands.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(super) struct Waits {
    /// `R`, `S`, `D`, `T`, `Z` and the others of `ps`.
    pub(super) state: char,
    /// The function in the kernel that it sleeps in; empty if it does not or is not told.
    pub(super) wchan: String,
    /// The kernel stack, for those who may read it.
    pub(super) stack: Vec<String>,
}

impl Record {
    /// The line for it, without a line break.
    pub(super) fn line(&self) -> String {
        let bytes = postcard::to_stdvec(self).unwrap_or_default();
        // GUARDRAIL-ALLOW(DA-RS-UNTRUSTED-PREALLOC): owner=ALLOC-AUDIT reason=bounded by PREFIX.len() + 2 * bytes.len() of capped local Record
        let mut line = String::with_capacity(PREFIX.len() + 2 * bytes.len());
        line.push_str(PREFIX);
        for byte in bytes {
            let _ = write!(line, "{byte:02x}");
        }
        line
    }

    /// Reads a line; `None` for one that is something else. What `srun --label` puts before it
    /// does no harm.
    pub(super) fn read(line: &str) -> Option<Self> {
        let start = line.find(PREFIX)? + PREFIX.len();
        let hex = line[start..].trim_end().as_bytes();
        let digit = |d: u8| char::from(d).to_digit(16);
        let bytes: Option<Vec<u8>> = hex
            .chunks(2)
            .map(|pair| match *pair {
                [high, low] => u8::try_from(digit(high)? * 16 + digit(low)?).ok(),
                _ => None,
            })
            .collect();
        postcard::from_bytes(&bytes?).ok()
    }
}
