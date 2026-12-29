//! What the configuration says about accounts, priority and fair share.

use serde::{Deserialize, Serialize};

use crate::time::Span;

/// `AccountingStorageEnforce`. `limits`, `qos` and `safe` imply `associations`, and `safe`
/// implies `limits`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal flags (associations, limits, qos, safe)
pub struct Enforce {
    /// Only users with an association may submit.
    pub associations: bool,
    /// Limits of associations and QOS hold.
    pub limits: bool,
    /// Jobs only get a QOS that their association allows.
    pub qos: bool,
    /// A job starts only if its usage minutes can be met entirely.
    pub safe: bool,
}

/// `PriorityUsageResetPeriod`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResetPeriod {
    /// Usage is only decayed.
    #[default]
    None,
    /// Every start of the controller.
    Now,
    /// Every midnight.
    Daily,
    /// Every Sunday.
    Weekly,
    /// On the first of every month.
    Monthly,
    /// On the first of January, April, July and October.
    Quarterly,
    /// On the first of January.
    Yearly,
}

/// The parts of `PriorityFlags` that purr follows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal flags (accrue_always, classic_fair_share, max_tres, small_relative_to_time, raw_assoc, raw_partition, raw_qos, raw_tres)
pub struct PriorityFlags {
    /// Waiting jobs gain age from when they were submitted, whatever held them.
    pub accrue_always: bool,
    /// The classic fair share instead of the fair tree (`NO_FAIR_TREE`).
    pub classic_fair_share: bool,
    /// Factors by TRES weights are of the largest request, not of the partition
    /// (`MAX_TRES` of `TRESBillingWeights`).
    pub max_tres: bool,
    /// `SMALL_RELATIVE_TO_TIME`.
    pub small_relative_to_time: bool,
    /// `NO_NORMAL_ASSOC`, `NO_NORMAL_PART`, `NO_NORMAL_QOS` and `NO_NORMAL_TRES`: the factor
    /// is used as it is written instead of relative to the largest.
    pub raw_assoc: bool,
    /// The same for partitions.
    pub raw_partition: bool,
    /// The same for QOS.
    pub raw_qos: bool,
    /// The same for TRES.
    pub raw_tres: bool,
}

/// Everything the configuration says about accounts and priority.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Policy {
    /// `AccountingStorageEnforce`.
    pub enforce: Enforce,
    /// `PriorityDecayHalfLife`; zero keeps all usage.
    pub half_life: Span,
    /// `PriorityUsageResetPeriod`.
    pub reset: ResetPeriod,
    /// `PriorityCalcPeriod`.
    pub calc_period: Span,
    /// `PriorityFlags`.
    pub flags: PriorityFlags,
    /// `FairShareDampeningFactor`, for the classic fair share.
    pub dampening: u32,
    /// `PriorityWeightTRES`: a weight for each resource.
    pub tres_weights: Vec<(String, u32)>,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            enforce: Enforce::default(),
            half_life: Span::from_mins(7 * 24 * 60),
            reset: ResetPeriod::None,
            calc_period: Span::from_mins(5),
            flags: PriorityFlags::default(),
            dampening: 1,
            tres_weights: Vec::new(),
        }
    }
}
