//! Free resources of one node as a step function of time.
//!
//! A skyline is a list of segments. Segment `i` covers `[times[i], times[i + 1])`,
//! the last one extends for ever, and the first one also covers everything before
//! it. Each segment stores one free amount per resource dimension.
//!
//! The two questions the scheduler asks are answered by one scan over the
//! segments: what is free during a whole window ([`Skyline::window_min`]), and
//! when does a window that is good enough first open ([`Skyline::earliest`]).
//! Lean model: `proof/PurrProofs/Skyline.lean`.

use crate::time::{Span, Time};

/// Free amounts of one node over time.
#[derive(Clone, Debug, Default)]
pub struct Skyline {
    dims: usize,
    times: Vec<Time>,
    free: Vec<u32>,
}

impl Skyline {
    /// A node with nothing planned: `free` is available for ever.
    #[must_use]
    pub fn new(origin: Time, free: &[u32]) -> Self {
        Self {
            dims: free.len(),
            times: vec![origin],
            free: free.to_vec(),
        }
    }

    /// Makes `self` equal to `other`, reusing its memory.
    pub fn copy_from(&mut self, other: &Self) {
        self.dims = other.dims;
        self.times.clone_from(&other.times);
        self.free.clone_from(&other.free);
    }

    /// Number of segments.
    #[must_use]
    pub fn segments(&self) -> usize {
        self.times.len()
    }

    /// When the last segment begins, after which nothing changes.
    #[must_use]
    pub fn last_change(&self) -> Time {
        self.times[self.times.len() - 1]
    }

    /// When the first segment begins.
    #[must_use]
    pub fn origin(&self) -> Time {
        self.times[0]
    }

    /// What is free in the first segment.
    #[must_use]
    pub fn current(&self) -> &[u32] {
        self.at(0)
    }

    fn at(&self, i: usize) -> &[u32] {
        &self.free[i * self.dims..(i + 1) * self.dims]
    }

    /// Index of the segment that contains `t`.
    fn segment(&self, t: Time) -> usize {
        self.times.partition_point(|s| *s <= t).saturating_sub(1)
    }

    /// First instant after segment `i`.
    fn end_of(&self, i: usize) -> Time {
        self.times.get(i + 1).copied().unwrap_or(Time::FAR)
    }

    /// Makes `t` a segment boundary and returns the index of the segment starting there.
    fn split(&mut self, t: Time) -> usize {
        let i = self.segment(t);
        if self.times[i] >= t {
            return i;
        }
        self.times.insert(i + 1, t);
        let (from, to) = (i * self.dims, (i + 1) * self.dims);
        // Duplicate the segment: append a copy, then rotate it into place.
        self.free.extend_from_within(from..to);
        self.free[to..].rotate_right(self.dims);
        i + 1
    }

    fn change(&mut self, from: Time, until: Time, f: impl Fn(&mut u32, u32), amount: &[u32]) {
        debug_assert_eq!(amount.len(), self.dims);
        if from >= until {
            return;
        }
        let first = self.split(from);
        let last = if until.is_far() {
            self.times.len()
        } else {
            self.split(until)
        };
        for seg in self.free[first * self.dims..last * self.dims].chunks_exact_mut(self.dims) {
            for (have, a) in seg.iter_mut().zip(amount) {
                f(have, *a);
            }
        }
    }

    /// Takes `amount` out during `[from, until)`. The caller has checked that it fits.
    pub fn take(&mut self, from: Time, until: Time, amount: &[u32]) {
        self.change(
            from,
            until,
            |have, a| {
                debug_assert!(*have >= a, "skyline would go negative");
                *have = have.saturating_sub(a);
            },
            amount,
        );
    }

    /// Puts `amount` back during `[from, until)` and merges segments that became equal.
    pub fn give(&mut self, from: Time, until: Time, amount: &[u32]) {
        self.change(from, until, |have, a| *have += a, amount);
        self.merge();
    }

    fn merge(&mut self) {
        let d = self.dims;
        let mut kept = 1;
        for i in 1..self.times.len() {
            let (a, b) = ((kept - 1) * d, i * d);
            if self.free[a..a + d] != self.free[b..b + d] {
                self.times[kept] = self.times[i];
                self.free.copy_within(b..b + d, kept * d);
                kept += 1;
            }
        }
        self.times.truncate(kept);
        self.free.truncate(kept * d);
    }

    /// Forgets everything before `now`.
    pub fn advance(&mut self, now: Time) {
        let i = self.segment(now);
        if i > 0 {
            self.times.drain(..i);
            self.free.drain(..i * self.dims);
        }
        if self.times[0] < now {
            self.times[0] = now;
        }
    }

    /// Writes to `out` the least amount free at any instant of `[from, until)`.
    pub fn window_min(&self, from: Time, until: Time, out: &mut [u32]) {
        let mut i = self.segment(from);
        out.copy_from_slice(self.at(i));
        while self.end_of(i) < until {
            i += 1;
            lower(out, self.at(i));
        }
    }

    /// The earliest `start >= from` such that `fits` accepts what is free during all of
    /// `[start, start + length)`, or `None` if there is none. `low` receives that amount.
    #[must_use]
    pub fn earliest(
        &self,
        from: Time,
        length: Span,
        low: &mut [u32],
        fits: impl Fn(&[u32]) -> bool,
    ) -> Option<Time> {
        self.earliest_until(from, |start| start + length, low, fits)
    }

    /// The same for a window that ends at `until(start)`, which is later than `start` and must
    /// not be earlier for a later one.
    ///
    /// `fits` must be monotone: if it accepts some amounts it accepts larger ones.
    /// That is what makes both shortcuts below valid: a window can only open at `from`
    /// or where a segment begins, and a segment that is not good enough by itself rules
    /// out every window that touches it.
    pub(super) fn earliest_until(
        &self,
        from: Time,
        until: impl Fn(Time) -> Time,
        low: &mut [u32],
        fits: impl Fn(&[u32]) -> bool,
    ) -> Option<Time> {
        let mut first = self.segment(from);
        let mut start = from;
        'open: loop {
            let until = until(start);
            low.copy_from_slice(self.at(first));
            let mut i = first;
            loop {
                if !fits(low) {
                    // Skip past segment i if it fails alone, otherwise try the next opening.
                    first = if fits(self.at(i)) { first + 1 } else { i + 1 };
                    start = *self.times.get(first)?;
                    continue 'open;
                }
                if self.end_of(i) >= until {
                    return Some(start);
                }
                i += 1;
                lower(low, self.at(i));
            }
        }
    }

    /// The first segment boundary after `t`.
    #[must_use]
    pub fn next_change(&self, t: Time) -> Option<Time> {
        self.times
            .get(self.times.partition_point(|s| *s <= t))
            .copied()
    }
}

fn lower(acc: &mut [u32], other: &[u32]) {
    for (a, b) in acc.iter_mut().zip(other) {
        *a = (*a).min(*b);
    }
}

#[cfg(test)]
mod tests;
