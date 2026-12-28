//! Fenced administrative node restart requests. The durable ticket belongs
//! to one job-free dispatch, never to a daemon process or a network link.
use serde::{Deserialize, Serialize};

use crate::time::Time;

/// What happens on a verified return.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum After {
    /// Keep the administrative state from before the request.
    Preserve,
    /// Return to service, including required health qualification.
    Resume,
    /// Remain unavailable until an operator explicitly resumes the node.
    Down,
}

/// One administrative order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Order {
    /// Drain while waiting for the last workload.
    pub asap: bool,
    /// End current jobs under the node-loss policy before dispatch.
    pub force: bool,
    /// State after verification.
    pub after: After,
    /// Administrator-supplied explanation.
    pub reason: String,
}

/// A stored restart. Failed and requested-down nodes need explicit release.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Phase {
    /// Await an idle connected node.
    Waiting,
    /// Waiting for an independent kernel boot identity.
    Issued(String, Time),
    /// Waiting for the startup health result on this new boot.
    Checking(String, Time),
    /// A failure or intentional next state. Do not auto-resume.
    Blocked,
}

/// Administrative record for a single node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// Journal position of the unique request.
    pub ticket: u64,
    /// Identity that ordered the restart.
    pub uid: u32,
    /// Original request.
    pub order: Order,
    /// Issuance or completion state.
    pub phase: Phase,
    /// Configured at request time. A reload cannot replace the executable.
    pub program: String,
}

impl Record {
    /// Is scheduler admission fenced already?
    #[must_use]
    pub fn blocks(&self) -> bool {
        self.order.asap || self.order.force || self.phase != Phase::Waiting
    }
}

/// A single committed reboot or post-boot verification.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dispatch {
    /// Unique journal position.
    pub ticket: u64,
    /// Only valid on this boot.
    pub boot: String,
    /// Never invoke a stale program.
    pub until: Time,
    /// Health checks run after observing a new boot.
    pub check: bool,
    /// The controller's pinned site program.
    pub program: String,
}

/// Decide whether one fresh registration proves the machine changed boots.
#[must_use]
pub fn changed(old: &str, new: &str, now: Time, until: Time) -> bool {
    !old.is_empty() && !new.is_empty() && old != new && now < until
}

/// A zero watermark denotes no receipt on this boot. Journal positions
/// start at one and must strictly advance even after a lost reply.
#[must_use]
pub fn fresh_ticket(saved: u64, incoming: u64) -> bool {
    saved < incoming
}
