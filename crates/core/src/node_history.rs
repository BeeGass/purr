//! Historical node availability spans and reservation intervals persisted
//! alongside job history for `sreport` utilization reports. Zero I/O.

use serde::{Deserialize, Serialize};

use crate::cluster::NodeAdmin;
use crate::time::Time;

/// Out-of-service category recorded for a node availability span.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum NodeSpanKind {
    /// Node was `DOWN`.
    Down,
    /// Node was `DRAIN`.
    Drain,
    /// Node was in qualification `SOAK`.
    Soak,
    /// Node was isolated in `QUARANTINE`.
    Quarantine,
}

impl NodeSpanKind {
    /// Canonical uppercase label.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Down => "DOWN",
            Self::Drain => "DRAIN",
            Self::Soak => "SOAK",
            Self::Quarantine => "QUARANTINE",
        }
    }

    /// Map an administrative node state to a span kind, or `None` for `UP`.
    #[must_use]
    pub const fn from_admin(admin: NodeAdmin) -> Option<Self> {
        match admin {
            NodeAdmin::Up => None,
            NodeAdmin::Down => Some(Self::Down),
            NodeAdmin::Drain => Some(Self::Drain),
            NodeAdmin::Soak => Some(Self::Soak),
            NodeAdmin::Quarantine => Some(Self::Quarantine),
        }
    }
}

/// An active out-of-service span currently open on a node in [`crate::state::State`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenNodeSpan {
    /// Out-of-service state category.
    pub kind: NodeSpanKind,
    /// When the node entered this state.
    pub start: Time,
    /// Optional administrative reason recorded when the span opened.
    pub reason: Option<String>,
}

/// A closed out-of-service span emitted to the history store.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeSpan {
    /// Node name.
    pub node: String,
    /// Out-of-service state category.
    pub kind: NodeSpanKind,
    /// Span start time.
    pub start: Time,
    /// Span end time.
    pub end: Time,
    /// Optional administrative reason.
    pub reason: Option<String>,
}

/// A closed reservation interval emitted to the history store.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResvSpan {
    /// Reservation name.
    pub name: String,
    /// Interval start time.
    pub start: Time,
    /// Interval end time.
    pub end: Time,
    /// Nodes covered by the reservation.
    pub nodes: Vec<String>,
}

/// One record written to the node/reservation history archive.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HistoryEntry {
    /// A closed node out-of-service span.
    Node(NodeSpan),
    /// A closed reservation interval.
    Reservation(ResvSpan),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_admin_states_and_round_trips() {
        assert_eq!(NodeSpanKind::from_admin(NodeAdmin::Up), None);
        assert_eq!(
            NodeSpanKind::from_admin(NodeAdmin::Down),
            Some(NodeSpanKind::Down)
        );
        assert_eq!(
            NodeSpanKind::from_admin(NodeAdmin::Drain),
            Some(NodeSpanKind::Drain)
        );
        assert_eq!(
            NodeSpanKind::from_admin(NodeAdmin::Soak),
            Some(NodeSpanKind::Soak)
        );
        assert_eq!(
            NodeSpanKind::from_admin(NodeAdmin::Quarantine),
            Some(NodeSpanKind::Quarantine)
        );
        let entry = HistoryEntry::Node(NodeSpan {
            node: "n0".to_owned(),
            kind: NodeSpanKind::Down,
            start: Time::from_secs(10),
            end: Time::from_secs(70),
            reason: Some("fan fault".to_owned()),
        });
        let encoded = postcard::to_stdvec(&entry);
        assert!(encoded.is_ok());
        if let Ok(bytes) = encoded {
            assert_eq!(
                postcard::from_bytes::<HistoryEntry>(&bytes).ok(),
                Some(entry)
            );
        }
    }
}
