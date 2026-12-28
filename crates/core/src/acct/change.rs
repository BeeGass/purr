//! What changes the accounts. A change carries the new record, not the request, so that a
//! replay judges nothing again. Variants are only added at the end.

use serde::{Deserialize, Serialize};

use super::{Account, Assoc, Qos, Resource, User};
use crate::time::{Span, Time};

/// One change to the database or to what was used.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Change {
    /// A new account, or new facts about one.
    PutAccount(String, Account),
    /// An account is gone.
    DropAccount(String),
    /// A new user, or new facts about one.
    PutUser(String, User),
    /// A user is gone.
    DropUser(String),
    /// A new association, or a changed one.
    PutAssoc(u32, Assoc),
    /// An association is gone, with its usage.
    DropAssoc(u32),
    /// A new QOS, or a changed one.
    PutQos(u32, Qos),
    /// A QOS is gone, with its usage.
    DropQos(u32),
    /// An attempt of a job is over, and this is what it used.
    Used(Box<Charge>),
    /// The usage of these starts anew (`RawUsage=0`). What is taken from an association is
    /// taken from those above it too.
    Reset {
        /// Associations.
        assocs: Vec<u32>,
        /// QOS.
        qos: Vec<u32>,
        /// `PriorityDecayHalfLife` then.
        half_life: Span,
    },
    /// All usage starts anew: `PriorityUsageResetPeriod`.
    ResetAll(Time),
    /// An association has another parent now: what it has used goes with it.
    Moved {
        /// The association.
        assoc: u32,
        /// Its parent before.
        from: u32,
        /// `PriorityDecayHalfLife` then.
        half_life: Span,
    },
    /// A new cluster resource, or updated attributes for one.
    PutResource(String, Resource),
    /// A cluster resource was removed.
    DropResource(String),
}

/// What one attempt of a job held, and whom it is charged to.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Charge {
    /// When the attempt ended.
    pub at: Time,
    /// How long it ran, not counting suspension.
    pub ran: Span,
    /// `PriorityDecayHalfLife` then.
    pub half_life: Span,
    /// Billing resources held.
    pub billing: u64,
    /// Every kind of resource held.
    pub tres: Vec<(String, u64)>,
    /// `UsageFactor` of the job's QOS in millionths.
    pub factor: u64,
    /// The job's association and all above it.
    pub assocs: Vec<u32>,
    /// The QOS of the job and of its partition, and whether their usage decays.
    pub qos: Vec<(u32, bool)>,
}
