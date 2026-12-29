//! The bounded event stream is part of the same transactions and snapshot as
//! the state it describes. The controller publishes a batch only after sync.

use std::collections::VecDeque;
use std::sync::Arc;

use purr_core::event::Event;
use purr_core::news::News;
use purr_core::state::State;
use serde::{Deserialize, Serialize};

use crate::Store;
use crate::format::{NEWS, encode, record};

/// Maximum number of externally visible changes kept through recovery.
pub const RETAINED: usize = 16_384;

/// Cursor bounds and the projection seen by a subscriber. Positions can skip
/// internal events, so the bounds cannot be inferred from the first or last item.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Journal {
    pub(crate) through: u64,
    forgotten: u64,
    recent: VecDeque<Arc<News>>,
}

impl Journal {
    /// Start after an older state that did not persist news.
    #[must_use]
    pub fn after(position: u64) -> Self {
        Self {
            through: position,
            forgotten: position,
            recent: VecDeque::new(),
        }
    }

    /// First cursor from which the full suffix is available.
    #[must_use]
    pub const fn oldest(&self) -> u64 {
        self.forgotten
    }

    /// Last event covered, including internal events.
    #[must_use]
    pub const fn position(&self) -> u64 {
        self.through
    }

    /// Newest entries in chronological order.
    #[must_use]
    pub const fn entries(&self) -> &VecDeque<Arc<News>> {
        &self.recent
    }

    /// Add a contiguous batch of covered positions. The news itself may be sparse.
    pub fn extend(&mut self, through: u64, changes: &[Arc<News>]) {
        self.through = through;
        for item in changes {
            self.recent.push_back(Arc::clone(item));
            if self.recent.len() > RETAINED
                && let Some(expired) = self.recent.pop_front()
            {
                self.forgotten = expired.position;
            }
        }
    }

    pub(crate) fn valid(&self, applied: u64) -> bool {
        let mut last = self.forgotten;
        self.through == applied
            && self.forgotten <= applied
            && self.recent.len() <= RETAINED
            && self.recent.iter().all(|n| {
                let ok = last < n.position && n.position <= applied;
                last = n.position;
                ok
            })
    }

    /// Old log records carry no projection. Report a gap up to the first
    /// transaction with coverage instead of promising those events on replay.
    pub(crate) fn align(&mut self, applied: u64) {
        if self.through != applied {
            *self = Self::after(applied);
        }
    }

    pub(crate) fn replay(
        &mut self,
        before: u64,
        applied: u64,
        changes: &[Arc<News>],
    ) -> Result<(), String> {
        let mut last = before;
        if before < self.through
            || before >= applied
            || changes.iter().any(|n| {
                let invalid = n.position <= last || n.position > applied;
                last = n.position;
                invalid
            })
        {
            return Err("inconsistent event cursor in the journal".into());
        }
        self.align(before);
        self.extend(applied, changes);
        Ok(())
    }
}

impl Store {
    /// On opening a store this is exactly the committed prefix available for
    /// replay. Subsequent calls include pending commits and must not be served.
    #[must_use]
    pub fn journal(&self) -> &Journal {
        &self.journal
    }

    /// Append the projection once, before the same commit as the original events.
    /// Use the batch produced by [`purr_core::machine::Core::with_news`]. The
    /// state at commit time only gives the cursor, not earlier job identities.
    pub fn append_news(&mut self, events: &[Event], state: &State, changes: &[Arc<News>]) {
        if events.is_empty() {
            return;
        }
        let before = state.applied - events.len() as u64;
        self.journal.align(before);
        self.journal.extend(state.applied, changes);
        record(&mut self.pending.buf, NEWS, |out| {
            encode(&(before, changes), out);
        });
    }
}
