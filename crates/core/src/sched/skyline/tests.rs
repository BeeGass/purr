//! Skylines against a model with one entry for each moment.

use super::*;
use proptest::prelude::*;

const HORIZON: i64 = 60;
const CAP: [u32; 3] = [16, 64, 4];

/// The obvious model: one entry per time unit.
#[derive(Clone)]
struct Naive(Vec<[u32; 3]>);

impl Naive {
    fn min(&self, from: i64, until: i64) -> [u32; 3] {
        let mut m = CAP;
        for t in from..until {
            let v = self.0.get(t as usize).copied().unwrap_or(CAP);
            for (a, b) in m.iter_mut().zip(v) {
                *a = (*a).min(b);
            }
        }
        m
    }
}

fn build(ops: &[(i64, i64, [u32; 3])]) -> (Skyline, Naive) {
    let mut sky = Skyline::new(Time(0), &CAP);
    let mut naive = Naive(vec![CAP; HORIZON as usize * 2]);
    for &(from, len, want) in ops {
        let until = from + len;
        let m = naive.min(from, until);
        if want.iter().zip(m).all(|(w, m)| *w <= m) {
            sky.take(Time(from), Time(until), &want);
            for t in from..until {
                for (a, b) in naive.0[t as usize].iter_mut().zip(want) {
                    *a -= b;
                }
            }
        }
    }
    (sky, naive)
}

fn ops() -> impl Strategy<Value = Vec<(i64, i64, [u32; 3])>> {
    proptest::collection::vec(
        (0..HORIZON, 1..30_i64, [0..10_u32, 0..40_u32, 0..3_u32]),
        0..25,
    )
}

proptest! {
    #[test]
    fn window_min_matches_the_naive_model(ops in ops(), from in 0..HORIZON, len in 1..40_i64) {
        let (sky, naive) = build(&ops);
        let mut out = [0; 3];
        sky.window_min(Time(from), Time(from + len), &mut out);
        prop_assert_eq!(out, naive.min(from, from + len));
    }

    #[test]
    fn earliest_is_the_first_window_that_fits(
        ops in ops(), from in 0..HORIZON, len in 1..40_i64, want in [0..17_u32, 0..65_u32, 0..5_u32],
    ) {
        let (sky, naive) = build(&ops);
        let mut low = [0; 3];
        let fits = |m: &[u32]| want.iter().zip(m).all(|(w, m)| w <= m);
        let got = sky.earliest(Time(from), Span(len), &mut low, fits);
        // Everything is free after the last reservation, so a start always exists.
        let expect = (from..HORIZON * 2).find(|s| fits(&naive.min(*s, s + len)));
        prop_assert_eq!(got.map(|t| t.0), expect);
        if let Some(s) = expect {
            prop_assert_eq!(low, naive.min(s, s + len));
        }
    }

    /// Windows that are cut at one time and at every multiple of it.
    #[test]
    fn earliest_knows_windows_that_are_cut(
        ops in ops(), from in 0..HORIZON, len in 1..40_i64, cut in 1..50_i64,
        want in [0..17_u32, 0..65_u32, 0..5_u32],
    ) {
        let (sky, naive) = build(&ops);
        let mut low = [0; 3];
        let until = |s: i64| (s + len).min((s / cut + 1) * cut);
        let fits = |m: &[u32]| want.iter().zip(m).all(|(w, m)| w <= m);
        let got = sky.earliest_until(Time(from), |s| Time(until(s.0)), &mut low, fits);
        let expect = (from..HORIZON * 2).find(|s| fits(&naive.min(*s, until(*s))));
        prop_assert_eq!(got.map(|t| t.0), expect);
    }

    /// The predicate for "one of these devices has room for the whole window" is monotone
    /// but not a plain comparison: each segment may pass on a different device.
    #[test]
    fn earliest_handles_a_choice_between_devices(
        ops in ops(), from in 0..HORIZON, len in 1..40_i64, want in 1..17_u32,
    ) {
        let (sky, naive) = build(&ops);
        let mut low = [0; 3];
        let fits = |m: &[u32]| m[0] >= want || m[1] >= want * 4;
        let got = sky.earliest(Time(from), Span(len), &mut low, fits);
        let expect = (from..HORIZON * 2).find(|s| fits(&naive.min(*s, s + len)));
        prop_assert_eq!(got.map(|t| t.0), expect);
    }

    #[test]
    fn giving_back_restores_the_original(ops in ops(), from in 0..HORIZON, len in 1..30_i64) {
        let (mut sky, naive) = build(&ops);
        let m = naive.min(from, from + len);
        sky.take(Time(from), Time(from + len), &m);
        sky.give(Time(from), Time(from + len), &m);
        let mut out = [0; 3];
        for t in 0..HORIZON * 2 - 1 {
            sky.window_min(Time(t), Time(t + 1), &mut out);
            prop_assert_eq!(out, naive.0[t as usize]);
        }
        for w in sky.times.windows(2) {
            prop_assert!(w[0] < w[1]);
        }
    }

    #[test]
    fn advancing_keeps_the_future(ops in ops(), now in 0..HORIZON) {
        let (mut sky, naive) = build(&ops);
        sky.advance(Time(now));
        let mut out = [0; 3];
        for t in now..HORIZON * 2 - 1 {
            sky.window_min(Time(t), Time(t + 1), &mut out);
            prop_assert_eq!(out, naive.0[t as usize]);
        }
        prop_assert_eq!(sky.current(), &naive.0[now as usize][..]);
    }
}

#[test]
fn reservations_without_end_never_open_up() {
    let mut sky = Skyline::new(Time(0), &[4]);
    sky.take(Time(0), Time::FAR, &[3]);
    let mut low = [0];
    assert_eq!(
        sky.earliest(Time(0), Span(5), &mut low, |m| m[0] >= 2),
        None
    );
    assert_eq!(
        sky.earliest(Time(7), Span::UNLIMITED, &mut low, |m| m[0] >= 1),
        Some(Time(7))
    );
}
