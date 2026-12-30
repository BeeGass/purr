//! Power-saving idle timer and occupied-node suspend refusal model (`T6.2.2.1`).
//!
//! Tracks node idle timestamps against `SuspendTime` and refuses to suspend any
//! node holding active runs, draining jobs, or already transitioning.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::ids::NodeIdx;
use crate::time::{Span, Time};

/// Power state of one node under site power saving.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PowerState {
    /// Powered on and ready.
    Awake,
    /// Suspend hook triggered; awaiting confirmation.
    Suspending,
    /// Powered down / sleeping.
    Suspended,
    /// Resume hook triggered for a queued job.
    Resuming,
}

/// Per-node power-save tracking entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodePower {
    /// Current power state.
    pub state: PowerState,
    /// Time the node last became completely idle (`None` while occupied).
    pub idle_since: Option<Time>,
    /// Number of active runs currently assigned.
    pub active_runs: u32,
}

impl Default for NodePower {
    fn default() -> Self {
        Self {
            state: PowerState::Awake,
            idle_since: None,
            active_runs: 0,
        }
    }
}

/// Tracks power-save eligibility and transitions across cluster nodes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PowerSaveBook {
    suspend_after: Span,
    nodes: BTreeMap<NodeIdx, NodePower>,
}

impl PowerSaveBook {
    /// Create a power-save tracker with idle threshold `suspend_after`.
    #[must_use]
    pub fn new(suspend_after: Span) -> Self {
        Self {
            suspend_after,
            nodes: BTreeMap::new(),
        }
    }

    /// Update occupancy on `node` at `now`.
    pub fn set_runs(&mut self, node: NodeIdx, active_runs: u32, now: Time) {
        let entry = self.nodes.entry(node).or_default();
        entry.active_runs = active_runs;
        if active_runs == 0 {
            entry.idle_since.get_or_insert(now);
        } else {
            entry.idle_since = None;
        }
    }

    /// True if `node` is awake, unoccupied, and idle for at least `suspend_after`.
    #[must_use]
    pub fn eligible_to_suspend(&self, node: NodeIdx, now: Time) -> bool {
        if self.suspend_after.0 <= 0 {
            return false;
        }
        let Some(entry) = self.nodes.get(&node) else {
            return false;
        };
        entry.state == PowerState::Awake
            && entry.active_runs == 0
            && entry
                .idle_since
                .is_some_and(|since| now.0.saturating_sub(since.0) >= self.suspend_after.0)
    }

    /// Begin suspending `node`; returns `false` if occupied, busy, or not yet idle enough.
    pub fn begin_suspend(&mut self, node: NodeIdx, now: Time) -> bool {
        if !self.eligible_to_suspend(node, now) {
            return false;
        }
        if let Some(entry) = self.nodes.get_mut(&node) {
            entry.state = PowerState::Suspending;
            return true;
        }
        false
    }

    /// Confirm suspend hook succeeded.
    pub fn finish_suspend(&mut self, node: NodeIdx, ok: bool) {
        if let Some(entry) = self.nodes.get_mut(&node)
            && entry.state == PowerState::Suspending
        {
            entry.state = if ok {
                PowerState::Suspended
            } else {
                PowerState::Awake
            };
        }
    }

    /// Begin resuming a suspended node for pending work.
    pub fn begin_resume(&mut self, node: NodeIdx) -> bool {
        if let Some(entry) = self.nodes.get_mut(&node)
            && entry.state == PowerState::Suspended
        {
            entry.state = PowerState::Resuming;
            return true;
        }
        false
    }

    /// Confirm resume hook completed.
    pub fn finish_resume(&mut self, node: NodeIdx, ok: bool, now: Time) {
        if let Some(entry) = self.nodes.get_mut(&node)
            && entry.state == PowerState::Resuming
        {
            entry.state = if ok {
                PowerState::Awake
            } else {
                PowerState::Suspended
            };
            if ok && entry.active_runs == 0 {
                entry.idle_since = Some(now);
            }
        }
    }

    /// Current state of `node`.
    #[must_use]
    pub fn state(&self, node: NodeIdx) -> PowerState {
        self.nodes.get(&node).map_or(PowerState::Awake, |e| e.state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn power_save_refuses_occupied_suspend_and_recovers_state() {
        let mut book = PowerSaveBook::new(Span::from_secs(60));
        let n0 = NodeIdx(0);
        // Occupied node cannot suspend even after threshold.
        book.set_runs(n0, 1, Time::from_secs(0));
        assert!(!book.begin_suspend(n0, Time::from_secs(120)));

        // Idle node waits full 60s threshold.
        book.set_runs(n0, 0, Time::from_secs(100));
        assert!(!book.begin_suspend(n0, Time::from_secs(159)));
        assert!(book.begin_suspend(n0, Time::from_secs(160)));
        assert_eq!(book.state(n0), PowerState::Suspending);

        // Failed suspend keeps node awake.
        book.finish_suspend(n0, false);
        assert_eq!(book.state(n0), PowerState::Awake);

        // Successful suspend + resume cycle.
        assert!(book.begin_suspend(n0, Time::from_secs(161)));
        book.finish_suspend(n0, true);
        assert_eq!(book.state(n0), PowerState::Suspended);
        assert!(book.begin_resume(n0));
        book.finish_resume(n0, true, Time::from_secs(200));
        assert_eq!(book.state(n0), PowerState::Awake);
    }
}
