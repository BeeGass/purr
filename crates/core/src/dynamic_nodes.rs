//! Dynamic node lifecycle model (`T6.2.1.1`, Format-7).
//!
//! Matches `docs/design/format-7.md` and `proof/tla/DynamicNodes.tla`:
//! - Static `slurm.conf` nodes remain untouched.
//! - Dynamic nodes transition `Joining -> Active -> Draining -> Evicted`.
//! - Eviction fails closed while `active_runs > 0` or while `state == Active`.
//! - Duplicate registration fails closed for any non-evicted dynamic node.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::time::Time;

/// Lifecycle state of a dynamically registered node.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DynamicNodeState {
    /// Registered and awaiting controller activation/health check.
    Joining,
    /// Eligible to receive new job placements.
    Active,
    /// Rejects new placements while existing runs finish.
    Draining,
    /// Removed from the active pool after reaching zero active runs.
    Evicted,
}

/// Durable record for a dynamic node stored at the end of [`crate::state::State`] (`since_7`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DynamicNodeRecord {
    /// Unique node name.
    pub name: String,
    /// Partitions this node may join.
    pub partitions: Vec<String>,
    /// Reported logical CPUs.
    pub cpus: u32,
    /// Reported memory in MiB.
    pub mem_mb: u64,
    /// Current lifecycle state.
    pub state: DynamicNodeState,
    /// Number of active runs currently assigned to this node.
    pub active_runs: u32,
    /// Registration timestamp.
    pub registered_at: Time,
}

/// Replayable journal event mutating dynamic node membership (`Event::DynamicNode`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DynamicNodeEvent {
    /// Register a new dynamic node (or re-register an evicted name).
    Join {
        /// Node name.
        name: String,
        /// Target partitions.
        partitions: Vec<String>,
        /// Logical CPUs.
        cpus: u32,
        /// Memory in MiB.
        mem_mb: u64,
        /// Registration time.
        at: Time,
    },
    /// Promote a `Joining` node to `Active`.
    Activate {
        /// Node name.
        name: String,
    },
    /// Transition an `Active` or `Joining` node to `Draining`.
    Drain {
        /// Node name.
        name: String,
    },
    /// Update active run count for lifecycle gating before eviction.
    SetActiveRuns {
        /// Node name.
        name: String,
        /// Active run count on the node.
        runs: u32,
    },
    /// Remove a `Draining` node with zero active runs.
    Evict {
        /// Node name.
        name: String,
    },
}

/// Error returned when a dynamic node transition violates safety invariants.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum DynamicNodeError {
    /// Name is empty or collides with a static node or non-evicted dynamic node.
    InvalidName(String),
    /// Referenced dynamic node does not exist.
    NotFound(String),
    /// Transition is illegal from the node's current lifecycle state.
    InvalidTransition {
        /// Node name.
        name: String,
        /// Current state.
        from: DynamicNodeState,
        /// Attempted action.
        action: &'static str,
    },
    /// Refused to evict a node that still hosts active runs.
    Busy {
        /// Node name.
        name: String,
        /// Remaining active runs.
        active_runs: u32,
    },
}

impl fmt::Display for DynamicNodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName(name) => write!(f, "invalid or duplicate dynamic node '{name}'"),
            Self::NotFound(name) => write!(f, "dynamic node '{name}' not found"),
            Self::InvalidTransition { name, from, action } => {
                write!(f, "cannot {action} dynamic node '{name}' in state {from:?}")
            }
            Self::Busy { name, active_runs } => {
                write!(
                    f,
                    "cannot evict dynamic node '{name}' with {active_runs} active runs"
                )
            }
        }
    }
}

impl std::error::Error for DynamicNodeError {}

/// Apply one [`DynamicNodeEvent`] to `records`, checking uniqueness against `static_names`.
///
/// # Errors
///
/// Returns [`DynamicNodeError`] if the node name is invalid/collides with a static node,
/// if the referenced dynamic node does not exist, if a state transition is invalid, or if
/// eviction is attempted while runs remain active.
pub fn apply(
    records: &mut Vec<DynamicNodeRecord>,
    static_names: &[String],
    event: &DynamicNodeEvent,
) -> Result<(), DynamicNodeError> {
    match event {
        DynamicNodeEvent::Join {
            name,
            partitions,
            cpus,
            mem_mb,
            at,
        } => {
            if name.is_empty() || static_names.iter().any(|s| s == name) {
                return Err(DynamicNodeError::InvalidName(name.clone()));
            }
            if let Some(existing) = records.iter_mut().find(|r| r.name == *name) {
                if existing.state != DynamicNodeState::Evicted {
                    return Err(DynamicNodeError::InvalidName(name.clone()));
                }
                *existing = DynamicNodeRecord {
                    name: name.clone(),
                    partitions: partitions.clone(),
                    cpus: *cpus,
                    mem_mb: *mem_mb,
                    state: DynamicNodeState::Joining,
                    active_runs: 0,
                    registered_at: *at,
                };
                return Ok(());
            }
            records.push(DynamicNodeRecord {
                name: name.clone(),
                partitions: partitions.clone(),
                cpus: *cpus,
                mem_mb: *mem_mb,
                state: DynamicNodeState::Joining,
                active_runs: 0,
                registered_at: *at,
            });
            Ok(())
        }
        DynamicNodeEvent::Activate { name } => {
            let rec = find_mut(records, name)?;
            if rec.state != DynamicNodeState::Joining {
                return Err(DynamicNodeError::InvalidTransition {
                    name: name.clone(),
                    from: rec.state,
                    action: "activate",
                });
            }
            rec.state = DynamicNodeState::Active;
            Ok(())
        }
        DynamicNodeEvent::Drain { name } => {
            let rec = find_mut(records, name)?;
            if matches!(
                rec.state,
                DynamicNodeState::Joining | DynamicNodeState::Active
            ) {
                rec.state = DynamicNodeState::Draining;
                return Ok(());
            }
            Err(DynamicNodeError::InvalidTransition {
                name: name.clone(),
                from: rec.state,
                action: "drain",
            })
        }
        DynamicNodeEvent::SetActiveRuns { name, runs } => {
            let rec = find_mut(records, name)?;
            if rec.state == DynamicNodeState::Evicted {
                return Err(DynamicNodeError::InvalidTransition {
                    name: name.clone(),
                    from: rec.state,
                    action: "update active runs on",
                });
            }
            rec.active_runs = *runs;
            Ok(())
        }
        DynamicNodeEvent::Evict { name } => {
            let rec = find_mut(records, name)?;
            if rec.state != DynamicNodeState::Draining {
                return Err(DynamicNodeError::InvalidTransition {
                    name: name.clone(),
                    from: rec.state,
                    action: "evict",
                });
            }
            if rec.active_runs > 0 {
                return Err(DynamicNodeError::Busy {
                    name: name.clone(),
                    active_runs: rec.active_runs,
                });
            }
            rec.state = DynamicNodeState::Evicted;
            Ok(())
        }
    }
}

fn find_mut<'a>(
    records: &'a mut [DynamicNodeRecord],
    name: &str,
) -> Result<&'a mut DynamicNodeRecord, DynamicNodeError> {
    records
        .iter_mut()
        .find(|r| r.name == name)
        .ok_or_else(|| DynamicNodeError::NotFound(name.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dynamic_node_join_drain_evict_and_refusals() {
        let statics = vec!["n0".to_owned()];
        let mut recs = Vec::new();
        // Cannot shadow static node.
        assert_eq!(
            apply(
                &mut recs,
                &statics,
                &DynamicNodeEvent::Join {
                    name: "n0".into(),
                    partitions: vec!["batch".into()],
                    cpus: 8,
                    mem_mb: 16_384,
                    at: Time(10),
                },
            ),
            Err(DynamicNodeError::InvalidName("n0".into()))
        );
        // Valid join -> activate -> drain -> refuse busy evict -> idle evict.
        let join = DynamicNodeEvent::Join {
            name: "dyn1".into(),
            partitions: vec!["batch".into()],
            cpus: 16,
            mem_mb: 32_768,
            at: Time(20),
        };
        assert!(apply(&mut recs, &statics, &join).is_ok());
        // Duplicate active join refused.
        assert_eq!(
            apply(&mut recs, &statics, &join),
            Err(DynamicNodeError::InvalidName("dyn1".into()))
        );
        assert!(
            apply(
                &mut recs,
                &statics,
                &DynamicNodeEvent::Activate {
                    name: "dyn1".into()
                }
            )
            .is_ok()
        );
        // Evicting active node refused.
        assert!(matches!(
            apply(
                &mut recs,
                &statics,
                &DynamicNodeEvent::Evict {
                    name: "dyn1".into()
                }
            ),
            Err(DynamicNodeError::InvalidTransition { .. })
        ));
        assert!(
            apply(
                &mut recs,
                &statics,
                &DynamicNodeEvent::SetActiveRuns {
                    name: "dyn1".into(),
                    runs: 2
                }
            )
            .is_ok()
        );
        assert!(
            apply(
                &mut recs,
                &statics,
                &DynamicNodeEvent::Drain {
                    name: "dyn1".into()
                }
            )
            .is_ok()
        );
        assert_eq!(
            apply(
                &mut recs,
                &statics,
                &DynamicNodeEvent::Evict {
                    name: "dyn1".into()
                }
            ),
            Err(DynamicNodeError::Busy {
                name: "dyn1".into(),
                active_runs: 2
            })
        );
        assert!(
            apply(
                &mut recs,
                &statics,
                &DynamicNodeEvent::SetActiveRuns {
                    name: "dyn1".into(),
                    runs: 0
                }
            )
            .is_ok()
        );
        assert!(
            apply(
                &mut recs,
                &statics,
                &DynamicNodeEvent::Evict {
                    name: "dyn1".into()
                }
            )
            .is_ok()
        );
        assert_eq!(recs[0].state, DynamicNodeState::Evicted);
        // Re-join after eviction succeeds.
        assert!(apply(&mut recs, &statics, &join).is_ok());
        assert_eq!(recs[0].state, DynamicNodeState::Joining);
    }
}
