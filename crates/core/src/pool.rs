//! The fence on returning a warmed worker to service. A new process gets a
//! new allocation, and a reusable process must answer a fresh reset challenge.

use crate::ids::Run;

/// All workers of a single client serve one job owner and one exact scope.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tenant {
    /// Owner of the worker allocation.
    pub uid: u32,
    /// Scope selected at submission.
    pub scope: Option<String>,
    /// Charged account.
    pub account: Option<String>,
}

/// The acknowledgement of one completed request in a particular allocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fence {
    /// The controller's current description of the owner.
    pub tenant: Tenant,
    /// Job and attempt, never a reusable slot number.
    pub run: Run,
    /// Request number within the pool.
    pub request: u64,
    /// Single-use challenge sent only after the result.
    pub challenge: u128,
}

impl Fence {
    /// A mismatched, late or failed reset cannot return a process to service.
    /// Trust in the backend's actual scrub is a separate deployment obligation.
    #[must_use]
    pub fn permits(&self, reply: &Self, clean: bool) -> bool {
        clean && self == reply
    }
}
