//! Wall-clock instants and durations, in milliseconds.

use std::ops::{Add, Sub};

use serde::{Deserialize, Serialize};

/// Far enough to mean "never", small enough that adding two of them is safe.
const FAR: i64 = i64::MAX / 4;

/// Milliseconds since the Unix epoch.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct Time(pub i64);

/// A duration in milliseconds. [`Span::UNLIMITED`] stands for "no limit".
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct Span(pub i64);

impl Time {
    /// Eligibility for a configured cancellation window. Unknown timestamps
    /// and clock rollback cannot extend the caller's rights. See PurrProofs.Undo.
    #[must_use]
    pub fn permits_undo(self, cancelled: Option<Self>, width: Span) -> bool {
        cancelled.is_some_and(|t| self >= t && self < t + width)
    }

    /// Later than any real instant.
    pub const FAR: Self = Self(FAR);

    /// The instant `secs` seconds after the epoch.
    #[must_use]
    pub const fn from_secs(secs: i64) -> Self {
        Self(secs * 1000)
    }

    /// Whole seconds since the epoch, rounded down.
    #[must_use]
    pub const fn secs(self) -> i64 {
        self.0.div_euclid(1000)
    }

    /// True for [`Time::FAR`] and anything past it.
    #[must_use]
    pub const fn is_far(self) -> bool {
        self.0 >= FAR
    }
}

impl Span {
    /// No limit.
    pub const UNLIMITED: Self = Self(FAR);

    /// A span of `secs` seconds.
    #[must_use]
    pub const fn from_secs(secs: i64) -> Self {
        Self(secs * 1000)
    }

    /// A span of `mins` minutes.
    #[must_use]
    pub const fn from_mins(mins: i64) -> Self {
        Self(mins * 60_000)
    }

    /// Whole seconds, rounded down.
    #[must_use]
    pub const fn secs(self) -> i64 {
        self.0.div_euclid(1000)
    }

    /// True for [`Span::UNLIMITED`] and anything longer.
    #[must_use]
    pub const fn is_unlimited(self) -> bool {
        self.0 >= FAR
    }
}

impl Add<Span> for Time {
    type Output = Self;
    fn add(self, rhs: Span) -> Self {
        Self(self.0.saturating_add(rhs.0).min(FAR))
    }
}

impl Sub<Span> for Time {
    type Output = Self;
    fn sub(self, rhs: Span) -> Self {
        Self(self.0.saturating_sub(rhs.0))
    }
}

impl Sub for Time {
    type Output = Span;
    fn sub(self, rhs: Self) -> Span {
        Span(self.0.saturating_sub(rhs.0))
    }
}

impl Add for Span {
    type Output = Self;
    fn add(self, rhs: Self) -> Self {
        Self(self.0.saturating_add(rhs.0).min(FAR))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unlimited_stays_unlimited() {
        let end = Time::from_secs(1_800_000_000) + Span::UNLIMITED;
        assert!(end.is_far());
        assert!((end + Span::UNLIMITED).is_far());
        assert!((Span::UNLIMITED + Span::from_secs(1)).is_unlimited());
    }

    #[test]
    fn seconds_round_down_on_both_sides_of_the_epoch() {
        assert_eq!(Time(1999).secs(), 1);
        assert_eq!(Time(-1).secs(), -1);
    }
}
