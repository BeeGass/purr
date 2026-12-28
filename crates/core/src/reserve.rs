//! Reservations: nodes that are kept for some users, or for maintenance, for a while.

use serde::{Deserialize, Serialize};

use crate::time::{Span, Time};

/// How many occurrences of periods are looked at to find a time that suits. What does not fit
/// between them by then never will.
const LOOKED_AT: usize = 200;

/// A time that may come again and again.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Period {
    /// When it begins for the first time.
    pub from: Time,
    /// When that is over.
    pub until: Time,
    /// After which time it comes again, which is longer than it lasts.
    pub every: Option<Span>,
}

impl Period {
    /// Its first occurrence that is not over at a time: from when until when.
    #[must_use]
    pub fn next(&self, at: Time) -> Option<(Time, Time)> {
        if at < self.until {
            return Some((self.from, self.until));
        }
        let every = self.every?;
        let shift = Span(((at - self.until).0 / every.0 + 1) * every.0);
        Some((self.from + shift, self.until + shift))
    }

    /// When it next begins or ends.
    #[must_use]
    pub fn turn(&self, now: Time) -> Option<Time> {
        let (from, until) = self.next(now)?;
        Some(if now < from { from } else { until })
    }

    /// True if one of its occurrences overlaps one of the other's.
    #[must_use]
    pub fn meets(&self, other: &Self) -> bool {
        let mut at = Time(i64::MIN);
        for _ in 0..LOOKED_AT {
            let (Some(a), Some(b)) = (self.next(at), other.next(at)) else {
                return false;
            };
            if a.0 < b.1 && b.0 < a.1 {
                return true;
            }
            // Past whichever is over first.
            at = a.1.min(b.1);
        }
        false
    }

    /// True if it is that time.
    #[must_use]
    pub fn is_on(&self, now: Time) -> bool {
        self.next(now).is_some_and(|(from, _)| from <= now)
    }
}

/// How long a run may last.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Stay {
    /// At most.
    pub limit: Span,
    /// The time of its reservation, if it has one. It starts while that is on, and ends with it
    /// at the latest.
    pub within: Option<Period>,
    /// It does not start so shortly before the end of its reservation that less than this would
    /// be left for it.
    pub least: Span,
    /// Except in a reservation that is no longer than this from beginning to end. This is the
    /// same for all, or a run could find a place where a shorter one finds none.
    pub short: Span,
    /// It never starts if less than this would be left, since it could not be over by then.
    pub floor: Span,
}

impl Stay {
    /// When a run is over that starts at a time.
    #[must_use]
    pub fn until(&self, at: Time) -> Time {
        let end = at + self.limit;
        let own = self.within.and_then(|own| own.next(at));
        own.map_or(end, |(_, until)| end.min(until))
    }

    /// When a run is over at the latest that may have to wait for so long before it starts.
    #[must_use]
    pub fn until_late(&self, at: Time, wait: Span) -> Time {
        let limit = self.limit + wait;
        Self { limit, ..*self }.until(at)
    }

    /// The earliest start, not before `at`, of a run that meets none of the reservations of
    /// others.
    pub fn opening<'a>(
        &self,
        others: impl Iterator<Item = &'a Period> + Clone,
        mut at: Time,
    ) -> Option<Time> {
        for _ in 0..LOOKED_AT {
            if let Some(own) = self.within {
                let (from, until) = own.next(at)?;
                if at < from {
                    at = from;
                }
                let short = until - from <= self.short;
                let least = if short { self.floor } else { self.least };
                if until - at < least.max(self.floor) {
                    at = until;
                    continue;
                }
            }
            let end = self.until(at);
            let met = others.clone().filter_map(|p| p.next(at));
            let met = met.filter(|(from, _)| *from < end);
            let next = met.map(|(_, until)| until).fold(at, Time::max);
            if next == at {
                return Some(at);
            }
            if next.is_far() {
                // That one never ends.
                return None;
            }
            at = next;
        }
        None
    }
}

/// Nodes that are kept for somebody.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reservation {
    /// Its name.
    pub name: String,
    /// When.
    pub period: Period,
    /// Names of the nodes, in order.
    pub nodes: Vec<String>,
    /// Users whose jobs can use it.
    pub uids: Vec<u32>,
    /// Groups whose members' jobs can use it.
    pub gids: Vec<u32>,
    /// The nodes are not to be used but to be worked on.
    pub maintenance: bool,
    /// Licences that are kept for its jobs, by name, and how many of each.
    #[serde(deserialize_with = "crate::format::since_3")]
    #[serde(skip_serializing_if = "crate::format::before_3")]
    pub licenses: Vec<(String, u32)>,
    /// Optional free-text comment (`Comment=`).
    #[serde(
        deserialize_with = "crate::format::since_6",
        skip_serializing_if = "crate::format::before_6"
    )]
    pub comment: Option<String>,
    /// Accounts permitted to use this reservation (`Accounts=`).
    #[serde(
        deserialize_with = "crate::format::since_6",
        skip_serializing_if = "crate::format::before_6"
    )]
    pub accounts: Vec<String>,
    /// Partitions permitted to use this reservation (`PartitionName=` allow-list).
    #[serde(
        deserialize_with = "crate::format::since_6",
        skip_serializing_if = "crate::format::before_6"
    )]
    pub allowed_partitions: Vec<String>,
    /// QOS associated with this reservation (`QOS=`).
    #[serde(
        deserialize_with = "crate::format::since_6",
        skip_serializing_if = "crate::format::before_6"
    )]
    pub qos: Option<String>,
    /// Required node features (`Features=`).
    #[serde(
        deserialize_with = "crate::format::since_6",
        skip_serializing_if = "crate::format::before_6"
    )]
    pub features: Vec<String>,
    /// `NO_HOLD_JOBS_AFTER_END` flag: do not hold jobs queued against an expired reservation.
    #[serde(
        deserialize_with = "crate::format::since_6",
        skip_serializing_if = "crate::format::before_6"
    )]
    pub no_hold_jobs_after: bool,
    /// `Purge_Comp=` duration after which an empty reservation is purged early.
    #[serde(
        deserialize_with = "crate::format::since_6",
        skip_serializing_if = "crate::format::before_6"
    )]
    pub purge_comp: Option<Span>,
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn period() -> impl Strategy<Value = Period> {
        (0..50_i64, 1..20_i64, proptest::option::of(1..40_i64)).prop_map(|(from, lasts, pause)| {
            Period {
                from: Time(from),
                until: Time(from + lasts),
                every: pause.map(|p| Span(lasts + p)),
            }
        })
    }

    /// Asks for every single instant, far enough to see all that repeats.
    fn covers(p: &Period, t: i64) -> bool {
        let since = t - p.from.0;
        let lasts = (p.until - p.from).0;
        since >= 0 && since % p.every.map_or(i64::MAX, |e| e.0) < lasts
    }

    #[test]
    fn nothing_opens_after_a_reservation_that_never_ends() {
        let kept = Period {
            from: Time(100),
            until: Time::FAR,
            every: None,
        };
        let stay = |limit| Stay {
            limit: Span(limit),
            ..Stay::default()
        };
        assert_eq!(
            stay(100).opening([&kept].into_iter(), Time(0)),
            Some(Time(0))
        );
        assert_eq!(stay(101).opening([&kept].into_iter(), Time(0)), None);
        assert_eq!(stay(1).opening([&kept].into_iter(), Time(100)), None);
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2000))]

        #[test]
        fn openings_are_the_first_that_suit(
            own in proptest::option::of(period()),
            others in proptest::collection::vec(period(), 0..3),
            at in 0..100_i64,
            limit in 1..30_i64,
            least in 1..10_i64,
            short in 0..20_i64,
            floor in 1..4_i64,
        ) {
            let stay = Stay {
                limit: Span(limit),
                within: own,
                least: Span(least),
                short: Span(short),
                floor: Span(floor),
            };
            // How long a run would last, instant by instant.
            let lasts = |start: i64| match &own {
                Some(p) => (start..start + limit).take_while(|t| covers(p, *t)).count() as i64,
                None => limit,
            };
            let suits = |start: i64| {
                // How long it could last there if it had no limit.
                let left = |p| (start..start + 50).take_while(|t| covers(p, *t)).count() as i64;
                let is_short = |p: &Period| (p.until - p.from).0 <= short;
                let enough = |p: &Period| if is_short(p) { floor } else { least.max(floor) };
                let mut all = start..start + lasts(start);
                own.as_ref().is_none_or(|p| left(p) >= enough(p))
                    && all.all(|t| !others.iter().any(|p| covers(p, t)))
            };
            let found = stay.opening(others.iter(), Time(at));
            let first = (at..at + 3000).find(|t| suits(*t));
            prop_assert_eq!(found.map(|t| t.0).filter(|t| *t < at + 3000), first);
            if let Some(start) = first {
                prop_assert_eq!(stay.until(Time(start)).0, start + lasts(start));
            }
            for (p, q) in own.iter().zip(&others) {
                let both = (0..4000).any(|t| covers(p, t) && covers(q, t));
                prop_assert_eq!((p.meets(q), q.meets(p)), (both, both));
            }
            for p in own.iter().chain(&others) {
                prop_assert_eq!(p.is_on(Time(at)), covers(p, at));
                let turn = (at + 1..at + 200).find(|t| covers(p, *t) != covers(p, *t - 1));
                prop_assert_eq!(p.turn(Time(at)).map(|t| t.0), turn);
            }
        }
    }
}
