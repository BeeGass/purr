use super::*;
use proptest::prelude::*;

#[test]
fn a_half_life_halves() {
    let half = Span::from_mins(60);
    let v = 1_000_000_000_u128;
    assert_eq!(decayed(v, half, half), v / 2);
    assert_eq!(decayed(v, half + half, half), v / 4);
    // Half way the value is 1/sqrt(2) of it.
    let got = decayed(v, Span::from_mins(30), half);
    assert!(got.abs_diff(707_106_781) <= 1, "{got}");
    assert_eq!(decayed(v, Span(0), half), v);
    assert_eq!(decayed(v, half, Span(0)), v);
    assert_eq!(decayed(u128::MAX, Span::from_mins(60 * 200), half), 0);
}

#[test]
fn what_is_gathered_over_one_half_life_has_decayed_on_the_way() {
    let half = Span::from_secs(1000);
    // rate * H / ln 2 * (1 - 1/2)
    let got = gathered(1000, half, half);
    let want = (1000.0 * 1_000_000.0 / std::f64::consts::LN_2 / 2.0) as u128;
    assert!(got.abs_diff(want) <= 2, "{got} {want}");
    // A short run is nearly the product, and without decay it is exactly that.
    let short = gathered(7, Span::from_secs(1), half);
    assert!(short.abs_diff(7000) <= 3, "{short}");
    assert_eq!(gathered(7, half, Span(0)), 7_000_000);
}

proptest! {
    #[test]
    fn decaying_is_the_same_in_one_step_or_two(
        v in 0_u128..(1 << 90),
        a in 0_i64..10_000_000,
        b in 0_i64..10_000_000,
        half in 1_i64..10_000_000,
    ) {
        let half = Span(half);
        let at_once = decayed(v, Span(a + b), half);
        let twice = decayed(decayed(v, Span(a), half), Span(b), half);
        // Rounding loses a little with each step, never much.
        let slack = (v >> 28) + 4;
        prop_assert!(at_once.abs_diff(twice) <= slack, "{at_once} {twice}");
    }

    #[test]
    fn gathering_grows_with_time_and_never_beyond_the_product(
        rate in 0_u128..(1 << 40),
        ran in 0_i64..100_000_000,
        half in 1_i64..100_000_000,
    ) {
        let (ran, half) = (Span(ran), Span(half));
        let got = gathered(rate, ran, half);
        prop_assert!(got <= gathered(rate, ran, Span(0)).saturating_add(rate));
        prop_assert!(got <= gathered(rate, ran + Span(1000), half).saturating_add(rate));
    }
}
