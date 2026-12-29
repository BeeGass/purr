//! Small typed identifiers.

use std::fmt;

use serde::{Deserialize, Serialize};

macro_rules! id {
    ($(#[$doc:meta])* $name:ident($inner:ty)) => {
        $(#[$doc])*
        #[derive(
            Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize,
            Deserialize,
        )]
        pub struct $name(pub $inner);

        impl $name {
            /// The identifier as an index into a table.
            #[must_use]
            pub const fn idx(self) -> usize {
                self.0 as usize
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(f)
            }
        }
    };
}

id!(
    /// A job, or one task of a job array. Ids are never reused.
    JobId(u32)
);
id!(
    /// Position of a node in the node registry. Stable across configuration changes.
    NodeIdx(u32)
);
id!(
    /// Position of a partition in the partition registry. Stable across configuration changes.
    PartIdx(u16)
);
id!(
    /// Position of a generic resource name ("gpu", "shard", ...) in the cluster's list.
    GresIdx(u8)
);
id!(
    /// A client connection, assigned by the controller process. Never persisted.
    ConnId(u64)
);

/// Content hash of a stored script or environment.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct BlobId(pub [u8; 16]);

/// One incarnation of a job. Every message about a running job names it, so
/// that a late message about an earlier attempt can be told apart.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct Run {
    /// The job.
    pub job: JobId,
    /// How many times the job had been requeued when this run started.
    pub attempt: u32,
}

impl fmt::Display for Run {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.job, self.attempt)
    }
}
