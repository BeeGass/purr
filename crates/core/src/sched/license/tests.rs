//! The pool against counting instant by instant.

use proptest::prelude::*;

use super::*;
use crate::time::Span;

const TOTAL: [u32; 2] = [3, 5];

/// Far enough to see all that the histories here can hold.
const HORIZON: i64 = 400;

fn configured() -> Vec<(String, u32)> {
    vec![("a".into(), TOTAL[0]), ("b".into(), TOTAL[1])]
}

fn pool() -> Pool {
    Pool::new(&configured(), false, Time(0))
}

fn list() -> impl Strategy<Value = List> {
    let each = |at: u16| proptest::option::of(1..=TOTAL[usize::from(at)]);
    (each(0), each(1)).prop_map(|(a, b)| {
        let a = a.map(|n| (0, n));
        a.into_iter().chain(b.map(|n| (1, n))).collect()
    })
}

fn period() -> impl Strategy<Value = Period> {
    (0..150_i64, 1..40_i64, proptest::option::of(1..60_i64)).prop_map(|(from, lasts, pause)| {
        Period {
            from: Time(from),
            until: Time(from + lasts),
            every: pause.map(|p| Span(lasts + p)),
        }
    })
}

fn covers(p: &Period, t: i64) -> bool {
    let since = t - p.from.0;
    let lasts = (p.until - p.from).0;
    since >= 0 && since % p.every.map_or(i64::MAX, |e| e.0) < lasts
}

#[derive(Debug)]
struct Plain {
    /// What is held from when until when.
    holds: Vec<(i64, i64, List)>,
    kept: Vec<(u16, Period, List)>,
}

impl Plain {
    fn count(list: &[(u16, u32)], l: u16) -> i64 {
        list.iter()
            .filter(|x| x.0 == l)
            .map(|x| i64::from(x.1))
            .sum()
    }

    fn fits(&self, want: &[(u16, u32)], holder: Option<u16>, t: i64) -> bool {
        want.iter().all(|&(l, n)| {
            let held = self.holds.iter().filter(|h| h.0 <= t && t < h.1);
            let used: i64 = held.map(|h| Self::count(&h.2, l)).sum();
            let others = self.kept.iter().filter(|k| Some(k.0) != holder);
            let on = others.filter(|k| covers(&k.1, t));
            let withheld: i64 = on.map(|k| Self::count(&k.2, l)).sum();
            i64::from(TOTAL[usize::from(l)]) - used - withheld >= i64::from(n)
        })
    }

    fn choose(&self, needs: &Needs, holder: Option<u16>, from: i64, until: i64) -> Option<usize> {
        needs
            .iter()
            .position(|want| (from..until).all(|t| self.fits(want, holder, t)))
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(3000))]

    #[test]
    fn the_pool_counts_as_counting_instant_by_instant_does(
        running in proptest::collection::vec((1..120_i64, list()), 0..5),
        planned in proptest::collection::vec((0..150_i64, 1..60_i64, list()), 0..4),
        kept in proptest::collection::vec((0..2_u16, period(), list()), 0..3),
        needs in proptest::collection::vec(list(), 1..3),
        holder in proptest::option::of(0..2_u16),
        from in 0..150_i64,
        limit in 1..80_i64,
    ) {
        let mut pool = pool();
        let mut plain = Plain { holds: Vec::new(), kept: Vec::new() };
        for (holder, period, held) in &kept {
            pool.keep(*holder, *period, &pool.named(held));
            if !held.is_empty() {
                plain.kept.push((*holder, *period, held.clone()));
            }
        }
        for (job, (until, held)) in running.iter().enumerate() {
            pool.take(JobId(job as u32), held, Time(0), Time(*until));
            plain.holds.push((0, *until, held.clone()));
        }
        for (start, lasts, held) in &planned {
            let job = JobId(1000 + plain.holds.len() as u32);
            pool.reserve(job, held, Time(*start), Time(start + lasts));
            plain.holds.push((*start, start + lasts, held.clone()));
        }

        let chosen = pool.choose(&needs, holder, Time(from), Time(from + limit));
        prop_assert_eq!(chosen, plain.choose(&needs, holder, from, from + limit));

        let stay = Stay { limit: Span(limit), ..Stay::default() };
        let found = pool.earliest(&needs, holder, stay, Time(from));
        let first = (from..HORIZON).find_map(|at| {
            Some((Time(at), plain.choose(&needs, holder, at, at + limit)?))
        });
        // Past the horizon only what repeats is left, and that the pool may give up on.
        prop_assert_eq!(found.filter(|(at, _)| at.0 < HORIZON), first);
    }
}

#[test]
fn what_is_given_back_is_there_again() {
    let mut pool = pool();
    let all = vec![(0, TOTAL[0])];
    let needs = vec![all.clone()];
    pool.take(JobId(1), &all, Time(0), Time(100));
    assert_eq!(pool.choose(&needs, None, Time(0), Time(1)), None);
    // Past its limit it still holds them.
    assert_eq!(pool.overdue(Time(100)), Some(JobId(1)));
    assert!(pool.set_end(JobId(1), Time(100), Time(101)));
    assert_eq!(pool.choose(&needs, None, Time(100), Time(101)), None);
    assert_eq!(pool.choose(&needs, None, Time(101), Time(102)), Some(0));
    // Given back early, they are there at once.
    pool.free(JobId(1), Time(100));
    assert_eq!(pool.choose(&needs, None, Time(100), Time(200)), Some(0));
    assert_eq!(pool.overdue(Time(1000)), None);
}

#[test]
fn a_run_without_end_does_not_walk_recurring_reservations_for_ever() {
    let mut pool = pool();
    let every = Period {
        from: Time(10),
        until: Time(20),
        every: Some(Span(100)),
    };
    pool.keep(0, every, &[("a".into(), 1)]);
    let needs = vec![vec![(0, TOTAL[0] - 1)]];
    assert_eq!(pool.choose(&needs, None, Time(0), Time::FAR), Some(0));
    let all = vec![vec![(0, TOTAL[0])]];
    assert_eq!(pool.choose(&all, None, Time(0), Time::FAR), None);
    let stay = Stay {
        limit: Time::FAR - Time(0),
        ..Stay::default()
    };
    assert_eq!(pool.earliest(&all, None, stay, Time(0)), None);
}

#[test]
fn requests_that_cannot_be_met_are_refused() {
    let pool = pool();
    assert_eq!(pool.needs("a:2,b"), Ok(vec![vec![(0, 2), (1, 1)]]));
    assert_eq!(pool.needs("b|a:3"), Ok(vec![vec![(1, 1)], vec![(0, 3)]]));
    // A count of zero needs nothing.
    assert_eq!(pool.needs("a:0"), Ok(vec![Vec::new()]));
    assert_eq!(pool.needs(""), Ok(Vec::new()));
    for wrong in ["a:4", "c", "a|b:6", "a,b|b", "A"] {
        assert!(pool.needs(wrong).is_err(), "{wrong}");
    }
    let over = Pool::new(&configured(), true, Time(0));
    assert_eq!(over.needs("a:4"), Ok(vec![vec![(0, 4)]]));
    assert!(over.needs("c").is_err());
}

#[test]
fn stretch_overdue_stops_at_or_past_far_time() {
    let mut pool = pool();
    pool.take(JobId(1), &[(0, 1)], Time(0), Time(10));
    pool.stretch_overdue(Time::FAR);
    pool.stretch_overdue(Time(i64::MAX));
    assert_eq!(pool.overdue(Time::FAR), Some(JobId(1)));
    pool.stretch_overdue(Time::FAR - Span(1));
    assert_eq!(pool.overdue(Time::FAR - Span(1)), None);
    assert_eq!(pool.overdue(Time::FAR), Some(JobId(1)));
}
