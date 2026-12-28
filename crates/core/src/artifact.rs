//! Small immutable outputs attached to a particular attempt. Only the
//! controller's byte receiver constructs these descriptors.

use crate::ids::{BlobId, Run};
use crate::outcome::{self, Entries};
use serde::{Deserialize, Serialize};

/// Maximum bytes per object.
pub const LIMIT: usize = 1 << 20;
/// Maximum objects per attempt, also bounded by the outcome and storage quotas.
pub const MOST: usize = 8;
/// Values in this outcome namespace require a stored object.
pub const PREFIX: &str = "artifact.";

/// A single component. Dots delimit outcome fields.
#[must_use]
pub fn valid(name: &str) -> bool {
    name.len() <= 40
        && !name.contains('.')
        && outcome::valid_key(name)
        && !matches!(name, "lt" | "le" | "eq" | "ge" | "gt" | "ne")
}

/// Number of newline-delimited records. Count a final unterminated line.
#[must_use]
pub fn rows(data: &[u8]) -> u32 {
    data.split_inclusive(|&byte| byte == b'\n')
        .count()
        .min(u32::MAX as usize) as u32
}

/// An immutable controller receipt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Artifact {
    /// Publishing job and attempt.
    pub run: Run,
    /// Short name within that attempt.
    pub name: String,
    /// Content in the same private store as the job script.
    pub blob: BlobId,
    /// Digest of the exact bytes, in canonical lowercase hexadecimal.
    pub sha256: String,
    /// Byte count.
    pub bytes: u32,
    /// Newline-delimited records.
    pub rows: u32,
}

impl Artifact {
    /// Computed outcome fields consumers can use in afterif.
    #[must_use]
    pub fn fields(&self) -> Entries {
        let key = |suffix| format!("{PREFIX}{}.{suffix}", self.name);
        vec![
            (key("sha256"), self.sha256.clone()),
            (key("bytes"), self.bytes.to_string()),
            (key("rows"), self.rows.to_string()),
        ]
    }
}
