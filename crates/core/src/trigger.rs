//! Event triggers (`strigger`): durable registrations, state book, replayable
//! events, and execution effects. Zero I/O.
// GUARDRAIL-ALLOW(DESIGN-PARSE-DONT-VALIDATE): owner=API-DESIGN reason=book tracks keyed records and validates collection emptiness/ids on replay events

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::ids::JobId;
use crate::time::{Span, Time};

/// Stable monotonic identifier of a registered trigger.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct TriggerId(pub u32);

impl TriggerId {
    /// Raw numeric identifier.
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0
    }
}

impl fmt::Display for TriggerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Job lifecycle condition watched by a trigger.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum JobTrigger {
    /// Job reached a final state.
    Fini,
    /// Job ended by reaching its time limit.
    Timeout,
    /// Job ended in a failure state.
    Fail,
    /// Job is approaching its time limit (modified by offset).
    Time,
}

impl JobTrigger {
    /// Canonical uppercase name used by `strigger`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Fini => "FINI",
            Self::Timeout => "TIMEOUT",
            Self::Fail => "FAIL",
            Self::Time => "TIME",
        }
    }
}

/// Node lifecycle condition watched by a trigger.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum NodeTrigger {
    /// Node entered `DOWN` (or `QUARANTINE`).
    Down,
    /// Node entered `DRAIN`.
    Drain,
    /// Draining node finished its last job.
    Drained,
    /// Node returned to `UP`.
    Up,
    /// Node failed or became unresponsive.
    Fail,
}

impl NodeTrigger {
    /// Canonical uppercase name used by `strigger`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Down => "DOWN",
            Self::Drain => "DRAIN",
            Self::Drained => "DRAINED",
            Self::Up => "UP",
            Self::Fail => "FAIL",
        }
    }
}

/// What a trigger watches.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TriggerTarget {
    /// Condition on one specific job.
    Job {
        /// Target job id.
        job: JobId,
        /// Condition to match.
        event: JobTrigger,
    },
    /// Condition on one node, or any node when `node` is `None`.
    Node {
        /// Optional node name; `None` watches all nodes.
        node: Option<String>,
        /// Condition to match.
        event: NodeTrigger,
    },
}

/// Definition of a trigger independent of its assigned id and runtime state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerSpec {
    /// Job or node event watched.
    pub target: TriggerTarget,
    /// Signed offset relative to the event timestamp (for example `-5m` before timeout).
    pub offset: Span,
    /// Executable path to run when the trigger fires.
    pub program: String,
    /// Keep the trigger registered after firing instead of removing it.
    pub perm: bool,
}

/// Client request payload to register a trigger.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerInput {
    /// Desired trigger definition.
    pub spec: TriggerSpec,
}

/// Client request payload to clear one or more matching triggers.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerClear {
    /// Specific trigger id.
    pub id: Option<TriggerId>,
    /// All triggers targeting this job.
    pub job: Option<JobId>,
    /// All triggers owned by this user id.
    pub uid: Option<u32>,
}

/// Read-only filter for listing triggers.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerFilter {
    /// Specific trigger id.
    pub id: Option<TriggerId>,
    /// Triggers targeting this job.
    pub job: Option<JobId>,
    /// Triggers owned by this user id.
    pub uid: Option<u32>,
}

/// Scheduled firing awaiting its due timestamp (after applying `offset`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingFire {
    /// Controller time at which to fire.
    pub due: Time,
    /// Subject argument passed to the trigger program (job id or node name).
    pub subject: String,
}

/// Durable record of a registered trigger.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trigger {
    /// Assigned monotonic id.
    pub id: TriggerId,
    /// Owner user id.
    pub uid: u32,
    /// Owner primary group id.
    pub gid: u32,
    /// Trigger definition.
    pub spec: TriggerSpec,
    /// Registration timestamp.
    pub created: Time,
    /// Armed firing waiting for its offset delay, if any.
    pub pending: Option<PendingFire>,
    /// Number of times this trigger has fired so far.
    pub fired_count: u64,
}

impl Trigger {
    /// Build a public view of this trigger.
    #[must_use]
    pub fn view(&self) -> TriggerView {
        TriggerView::from(self)
    }
}

/// Public view returned by `Query::Triggers`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerView {
    /// Assigned monotonic id.
    pub id: TriggerId,
    /// Owner user id.
    pub uid: u32,
    /// Owner primary group id.
    pub gid: u32,
    /// Trigger definition.
    pub spec: TriggerSpec,
    /// Registration timestamp.
    pub created: Time,
    /// Armed firing waiting for its offset delay, if any.
    pub pending: Option<PendingFire>,
    /// Number of times this trigger has fired so far.
    pub fired_count: u64,
}

impl From<&Trigger> for TriggerView {
    fn from(t: &Trigger) -> Self {
        Self {
            id: t.id,
            uid: t.uid,
            gid: t.gid,
            spec: t.spec.clone(),
            created: t.created,
            pending: t.pending.clone(),
            fired_count: t.fired_count,
        }
    }
}

/// State book of all registered triggers with a monotonic `next_id` counter.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerBook {
    /// Registered triggers by id.
    pub triggers: BTreeMap<TriggerId, Trigger>,
    /// Next numeric identifier to assign (monotonic, starting at `1`).
    pub next_id: u32,
}

impl Default for TriggerBook {
    fn default() -> Self {
        Self {
            triggers: BTreeMap::new(),
            next_id: 1,
        }
    }
}

impl TriggerBook {
    /// Next trigger id that will be assigned.
    #[must_use]
    pub const fn next_id(&self) -> TriggerId {
        TriggerId(self.next_id)
    }

    /// Look up a trigger by id.
    #[must_use]
    pub fn get(&self, id: TriggerId) -> Option<&Trigger> {
        self.triggers.get(&id)
    }

    /// Number of registered triggers.
    #[must_use]
    pub fn len(&self) -> usize {
        self.triggers.len()
    }

    /// True if no triggers are registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.triggers.is_empty()
    }

    /// Iterate over registered triggers in ascending id order.
    pub fn iter(&self) -> impl Iterator<Item = (&TriggerId, &Trigger)> {
        self.triggers.iter()
    }

    /// Apply one replayable [`TriggerEvent`] to this book.
    ///
    /// # Errors
    /// Returns [`TriggerBookError`] when the event contradicts current book state.
    pub fn apply(&mut self, event: &TriggerEvent) -> Result<(), TriggerBookError> {
        match event {
            TriggerEvent::Set(trigger) => {
                if trigger.id.0 == 0 {
                    return Err(TriggerBookError::ZeroId);
                }
                if self.triggers.contains_key(&trigger.id) {
                    return Err(TriggerBookError::Duplicate(trigger.id));
                }
                self.next_id = self.next_id.max(trigger.id.0.saturating_add(1));
                self.triggers.insert(trigger.id, Trigger::clone(trigger));
            }
            TriggerEvent::Cleared(id) => {
                if self.triggers.remove(id).is_none() {
                    return Err(TriggerBookError::Missing(*id));
                }
            }
            TriggerEvent::Armed { id, pending } => {
                let Some(trigger) = self.triggers.get_mut(id) else {
                    return Err(TriggerBookError::Missing(*id));
                };
                trigger.pending = Some(pending.clone());
            }
            TriggerEvent::Disarmed(id) => {
                let Some(trigger) = self.triggers.get_mut(id) else {
                    return Err(TriggerBookError::Missing(*id));
                };
                trigger.pending = None;
            }
            TriggerEvent::Fired { id, remove, .. } => {
                if !self.triggers.contains_key(id) {
                    return Err(TriggerBookError::Missing(*id));
                }
                if *remove {
                    self.triggers.remove(id);
                } else if let Some(trigger) = self.triggers.get_mut(id) {
                    trigger.pending = None;
                    trigger.fired_count = trigger.fired_count.saturating_add(1);
                }
            }
        }
        Ok(())
    }
}

/// Contradiction encountered when applying a replayable [`TriggerEvent`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TriggerBookError {
    /// A trigger id was zero.
    ZeroId,
    /// A `Set` event reused an existing trigger id.
    Duplicate(TriggerId),
    /// An event referenced a trigger id that is not registered.
    Missing(TriggerId),
}

const _: () = assert!(std::mem::size_of::<TriggerBookError>() <= 8);

impl fmt::Display for TriggerBookError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZeroId => f.write_str("trigger id must be non-zero"),
            Self::Duplicate(id) => write!(f, "trigger {id} already exists"),
            Self::Missing(id) => write!(f, "trigger {id} does not exist"),
        }
    }
}

impl std::error::Error for TriggerBookError {}

/// Replayable journal event mutating [`TriggerBook`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TriggerEvent {
    /// Register a new trigger.
    Set(Box<Trigger>),
    /// Remove a trigger explicitly.
    Cleared(TriggerId),
    /// Schedule a trigger to fire at `pending.due`.
    Armed {
        /// Trigger id.
        id: TriggerId,
        /// Scheduled firing metadata.
        pending: PendingFire,
    },
    /// Cancel a previously armed firing without removing the trigger.
    Disarmed(TriggerId),
    /// Record that a trigger fired at `at`.
    Fired {
        /// Trigger id.
        id: TriggerId,
        /// Firing timestamp.
        at: Time,
        /// Whether to remove the one-shot trigger afterwards.
        remove: bool,
    },
}

/// Side-effect instruction telling the controller host to run a trigger program.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FiredTrigger {
    /// Trigger id.
    pub id: TriggerId,
    /// Owner user id under which to execute.
    pub uid: u32,
    /// Owner primary group id under which to execute.
    pub gid: u32,
    /// Program path configured on the trigger.
    pub program: String,
    /// Subject argument passed to the program (job id or node name).
    pub subject: String,
    /// Firing timestamp.
    pub at: Time,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(id: u32, perm: bool) -> Trigger {
        Trigger {
            id: TriggerId(id),
            uid: 1000,
            gid: 1000,
            spec: TriggerSpec {
                target: TriggerTarget::Job {
                    job: JobId(42),
                    event: JobTrigger::Fini,
                },
                offset: Span::from_secs(0),
                program: "/usr/local/bin/notify".to_owned(),
                perm,
            },
            created: Time::from_secs(10),
            pending: None,
            fired_count: 0,
        }
    }

    #[test]
    fn book_lifecycle_keeps_monotonic_next_id() {
        let mut book = TriggerBook::default();
        assert_eq!(book.next_id(), TriggerId(1));

        assert!(
            book.apply(&TriggerEvent::Set(Box::new(sample(1, false))))
                .is_ok()
        );
        assert_eq!(book.next_id(), TriggerId(2));
        assert!(
            book.apply(&TriggerEvent::Set(Box::new(sample(5, true))))
                .is_ok()
        );
        assert_eq!(book.next_id(), TriggerId(6));

        let pending = PendingFire {
            due: Time::from_secs(20),
            subject: "42".to_owned(),
        };
        assert!(
            book.apply(&TriggerEvent::Armed {
                id: TriggerId(5),
                pending: pending.clone(),
            })
            .is_ok()
        );
        assert_eq!(
            book.get(TriggerId(5)).and_then(|t| t.pending.clone()),
            Some(pending)
        );

        assert!(
            book.apply(&TriggerEvent::Fired {
                id: TriggerId(5),
                at: Time::from_secs(20),
                remove: false,
            })
            .is_ok()
        );
        let kept = book.get(TriggerId(5));
        assert_eq!(kept.map(|t| t.fired_count), Some(1));
        assert_eq!(kept.and_then(|t| t.pending.as_ref()), None);

        assert!(
            book.apply(&TriggerEvent::Fired {
                id: TriggerId(1),
                at: Time::from_secs(25),
                remove: true,
            })
            .is_ok()
        );
        assert!(book.get(TriggerId(1)).is_none());
        assert_eq!(book.next_id(), TriggerId(6));
    }

    #[test]
    fn rejects_zero_duplicate_and_missing_ids() {
        let mut book = TriggerBook::default();
        assert!(
            book.apply(&TriggerEvent::Set(Box::new(sample(0, false))))
                .is_err()
        );
        assert!(
            book.apply(&TriggerEvent::Set(Box::new(sample(2, false))))
                .is_ok()
        );
        assert!(
            book.apply(&TriggerEvent::Set(Box::new(sample(2, false))))
                .is_err()
        );
        assert!(book.apply(&TriggerEvent::Cleared(TriggerId(9))).is_err());
        assert!(book.apply(&TriggerEvent::Disarmed(TriggerId(9))).is_err());
    }
}
