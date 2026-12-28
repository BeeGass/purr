//! A quality of service: its limits, flags and what it may preempt.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use super::{Limits, ONE};

/// The flags of a QOS.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QosFlags(pub u32);

macro_rules! flags {
    ($($(#[$doc:meta])* $name:ident = $bit:expr, $text:literal;)*) => {
        impl QosFlags {
            $($(#[$doc])* pub const $name: Self = Self(1 << $bit);)*
            /// Every flag with its name, in the order in which they are listed.
            pub const NAMED: &'static [(Self, &'static str)] = &[$((Self::$name, $text)),*];
        }
    };
}

flags! {
    /// Jobs that break a limit on their own are refused.
    DENY_ON_LIMIT = 0, "DenyOnLimit";
    /// Jobs below the usage threshold wait.
    ENFORCE_USAGE_THRESHOLD = 1, "EnforceUsageThreshold";
    /// The partition's `MinNodes` does not hold.
    PARTITION_MIN_NODES = 2, "PartitionMinNodes";
    /// The partition's `MaxNodes` does not hold.
    PARTITION_MAX_NODES = 3, "PartitionMaxNodes";
    /// The partition's `MaxTime` does not hold.
    PARTITION_TIME_LIMIT = 4, "PartitionTimeLimit";
    /// Jobs need a reservation.
    REQUIRES_RESERVATION = 5, "RequiresReservation";
    /// Its limits come before those of the partition's QOS.
    OVER_PART_QOS = 6, "OverPartQOS";
    /// Waiting jobs are not planned.
    NO_RESERVE = 7, "NoReserve";
    /// Its usage does not decay.
    NO_DECAY = 8, "NoDecay";
    /// Under `safe`, `UsageFactor` counts towards what a job may still use.
    USAGE_FACTOR_SAFE = 9, "UsageFactorSafe";
    /// Limits are percentages. Stored, not enforced.
    RELATIVE = 10, "Relative";
}

impl QosFlags {
    /// True if every flag of `other` is set.
    #[must_use]
    pub const fn has(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

/// What preemption does to a job of a QOS.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreemptMode {
    /// What happens to a preempted job; `Cluster` leaves it to the cluster.
    pub action: Preempted,
    /// `GANG`.
    pub gang: bool,
    /// `WITHIN`: jobs of the same QOS may preempt each other.
    pub within: bool,
}

/// What happens to a preempted job.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Preempted {
    /// Whatever `PreemptMode` of the cluster says.
    #[default]
    Cluster,
    /// `CANCEL`.
    Cancel,
    /// `REQUEUE`.
    Requeue,
    /// `SUSPEND`.
    Suspend,
}

/// A quality of service.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Qos {
    /// Its name.
    pub name: String,
    /// `Description`.
    pub description: String,
    /// `Priority`.
    pub priority: u32,
    /// `Flags`.
    pub flags: QosFlags,
    /// Its limits.
    pub limits: Limits,
    /// `UsageFactor` in millionths.
    pub usage_factor: u64,
    /// `UsageThreshold` in millionths.
    pub usage_threshold: Option<u64>,
    /// `LimitFactor` in millionths: what the limits of associations are multiplied by.
    pub limit_factor: Option<u64>,
    /// `GraceTime` in seconds.
    pub grace_secs: u32,
    /// The QOS whose jobs its jobs may preempt.
    pub preempt: BTreeSet<String>,
    /// `PreemptMode`.
    pub preempt_mode: PreemptMode,
    /// `PreemptExemptTime` in seconds.
    pub preempt_exempt_secs: Option<u32>,
}

impl Qos {
    /// A QOS with no limits and Slurm's defaults.
    #[must_use]
    pub fn new(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            description: name.to_owned(),
            priority: 0,
            flags: QosFlags::default(),
            limits: Limits::default(),
            usage_factor: ONE,
            usage_threshold: None,
            limit_factor: None,
            grace_secs: 0,
            preempt: BTreeSet::new(),
            preempt_mode: PreemptMode::default(),
            preempt_exempt_secs: None,
        }
    }
}
