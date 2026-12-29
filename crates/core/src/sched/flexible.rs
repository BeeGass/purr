//! Flexible run times. Only an explicit minimum allows shortening a job.
//! No probe commits resources or evicts a guest. A successful probe still
//! goes through the ordinary exact allocation and account checks.

use std::sync::Arc;

use super::{Shape, Span, Time};

/// Return the longest feasible grant in whole milliseconds and its placement.
/// For a proof of maximality the successful probes must form a prefix of the
/// interval, as for a fixed reservation window. Even with a heuristic placement
/// oracle the returned grant always has a successful probe of exactly that size.
#[must_use]
pub fn longest_grant<T>(
    minimum: Span,
    cap: Span,
    mut probe: impl FnMut(Span) -> Option<T>,
) -> Option<(Span, T)> {
    if minimum.0 < 0 || cap < minimum {
        return None;
    }
    if let Some(full) = probe(cap) {
        return Some((cap, full));
    }
    if cap == minimum {
        return None;
    }
    let mut best = probe(minimum)?;
    let (mut low, mut high) = (minimum.0, cap.0);
    while high - low > 1 {
        let mid = low + (high - low) / 2;
        if let Some(found) = probe(Span(mid)) {
            low = mid;
            best = found;
        } else {
            high = mid;
        }
    }
    Some((Span(low), best))
}

impl Shape {
    /// Keep the preferred constraint on exactly the same time interval.
    fn duration(&mut self, wall: Span, grace: Span) {
        self.stay.limit = wall + grace;
        if let Some(other) = &mut self.preferred {
            Arc::make_mut(other).stay = self.stay;
        }
    }

    /// For an earliest-start query, all that has to fit is the minimum.
    pub(super) fn use_minimum(&mut self, grace: Span) {
        if let Some(minimum) = self.minimum() {
            self.duration(minimum, grace);
        }
    }

    /// What the allocation will get, excluding the site's grace period.
    pub(super) fn grant(&self, grace: Span) -> Option<Span> {
        self.minimum().map(|_| Span(self.stay.limit.0 - grace.0))
    }

    /// Try the full duration first. If that does not fit and the minimum
    /// does, keep the longest successful probe. Each probe checks the whole
    /// window again, including licences, the topology and existing plans.
    /// Failure leaves the shape at its minimum for future placement.
    pub(super) fn fit_time<T>(
        &mut self,
        start: Time,
        latest: Time,
        grace: Span,
        mut probe: impl FnMut(&Self) -> Option<T>,
    ) -> Option<T> {
        let Some(minimum) = self.minimum() else {
            return probe(self);
        };
        let maximum = Span(self.stay.limit.0 - grace.0);
        let cap = if latest.is_far() {
            maximum
        } else {
            maximum.min(latest + minimum - start)
        };
        let result = longest_grant(minimum, cap, |wall| {
            self.duration(wall, grace);
            probe(self)
        });
        self.duration(result.as_ref().map_or(minimum, |p| p.0), grace);
        result.map(|p| p.1)
    }
}
