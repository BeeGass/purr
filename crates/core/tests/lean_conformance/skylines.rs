//! Skylines on their own: the same random operations on the code and on the model.

use super::words::{list, or_dash, words};
use super::*;

#[derive(Debug, Clone)]
pub(super) enum SkyOp {
    /// Take a share of what is free during a window, in quarters for each dimension, so
    /// that a choice between dimensions can be open at one time and not at another.
    Take(i64, i64, Vec<u32>),
    /// Give back something taken earlier.
    Give(Index),
    Advance(i64),
    Min(i64, i64),
    Next(i64),
    /// The earliest window in which every dimension has the wanted amount.
    All(i64, i64, Vec<u32>),
    /// The earliest window in which one of two dimensions has its amount.
    Any(i64, i64, (usize, u32), (usize, u32)),
}

fn instant() -> impl Strategy<Value = i64> {
    prop_oneof![8 => 0..40_i64, 1 => Just(Time::FAR.0)]
}

fn sky_op(dims: usize) -> impl Strategy<Value = SkyOp> {
    prop_oneof![
        6 => (instant(), instant(), vec(0..5_u32, dims)).prop_map(|(a, b, q)| SkyOp::Take(a, b, q)),
        3 => any::<Index>().prop_map(SkyOp::Give),
        1 => (0..20_i64).prop_map(SkyOp::Advance),
        2 => (instant(), instant()).prop_map(|(a, b)| SkyOp::Min(a, b)),
        1 => instant().prop_map(SkyOp::Next),
        4 => (instant(), 1..20_i64, vec(0..9_u32, dims))
            .prop_map(|(a, len, want)| SkyOp::All(a, len, want)),
        2 => (instant(), 1..20_i64, (0..dims, 0..9_u32), (0..dims, 0..9_u32))
            .prop_map(|(a, len, x, y)| SkyOp::Any(a, len, x, y)),
    ]
}

pub(super) fn sky_problem() -> impl Strategy<Value = (i64, Vec<u32>, Vec<SkyOp>)> {
    (1..4_usize).prop_flat_map(|dims| (0..10_i64, vec(0..9_u32, dims), vec(sky_op(dims), 1..60)))
}

fn numbers(values: &[u32]) -> String {
    words(values, u32::to_string)
}

fn show_vec(values: &[u32]) -> String {
    list(values, u32::to_string)
}

/// Every segment, read through the public questions.
fn dump(sky: &Skyline, dims: usize) -> String {
    let mut out = Vec::new();
    let mut at = sky.next_change(Time(i64::MIN));
    let mut low = vec![0; dims];
    while let Some(t) = at {
        sky.window_min(t, t + Span(1), &mut low);
        out.push(format!("({} {})", t.0, show_vec(&low)));
        at = sky.next_change(t);
    }
    format!("[{}]", out.join(","))
}

pub(super) fn compare_skylines(
    model: &mut Model,
    origin: i64,
    free: &[u32],
    ops: &[SkyOp],
) -> Result<(), TestCaseError> {
    let dims = free.len();
    let mut sky = Skyline::new(Time(origin), free);
    let mut taken: Vec<(Time, Time, Vec<u32>)> = Vec::new();
    let summary = |sky: &Skyline| format!("{} {}", sky.segments(), show_vec(sky.current()));
    model.agree(
        &format!("sky-new {origin} {}", numbers(free)),
        &summary(&sky),
    )?;
    for op in ops {
        match op {
            SkyOp::Take(a, b, quarters) => {
                let (a, b) = (Time(*a), Time(*b));
                if a >= b {
                    continue;
                }
                let mut amount = vec![0; dims];
                sky.window_min(a, b, &mut amount);
                for (x, q) in amount.iter_mut().zip(quarters) {
                    *x = *x * q / 4;
                }
                sky.take(a, b, &amount);
                let line = format!("sky-take {} {} {}", a.0, b.0, numbers(&amount));
                taken.push((a, b, amount));
                model.agree(&line, &summary(&sky))?;
            }
            SkyOp::Give(pick) => {
                if taken.is_empty() {
                    continue;
                }
                let (a, b, amount) = taken.swap_remove(pick.index(taken.len()));
                sky.give(a, b, &amount);
                let line = format!("sky-give {} {} {}", a.0, b.0, numbers(&amount));
                model.agree(&line, &summary(&sky))?;
            }
            SkyOp::Advance(now) => {
                sky.advance(Time(*now));
                // What was taken before `now` cannot be given back any more.
                for t in &mut taken {
                    t.0 = t.0.max(Time(*now));
                }
                model.agree(&format!("sky-advance {now}"), &summary(&sky))?;
            }
            SkyOp::Min(a, b) => {
                let mut low = vec![0; dims];
                sky.window_min(Time(*a), Time(*b), &mut low);
                model.agree(&format!("sky-min {a} {b}"), &show_vec(&low))?;
            }
            SkyOp::Next(t) => {
                let next = sky.next_change(Time(*t)).map(|x| x.0);
                model.agree(&format!("sky-next {t}"), &or_dash(next))?;
            }
            SkyOp::All(from, len, want) => {
                let mut low = vec![0; dims];
                let fits = |m: &[u32]| m.iter().zip(want).all(|(have, want)| have >= want);
                let found = sky.earliest(Time(*from), Span(*len), &mut low, fits);
                let expected =
                    found.map_or_else(|| "-".to_owned(), |t| format!("{} {}", t.0, show_vec(&low)));
                let line = format!("sky-earliest {from} {len} all {}", numbers(want));
                model.agree(&line, &expected)?;
            }
            SkyOp::Any(from, len, (d, x), (e, y)) => {
                let mut low = vec![0; dims];
                let fits = |m: &[u32]| m[*d] >= *x || m[*e] >= *y;
                let found = sky.earliest(Time(*from), Span(*len), &mut low, fits);
                let expected =
                    found.map_or_else(|| "-".to_owned(), |t| format!("{} {}", t.0, show_vec(&low)));
                let line = format!("sky-earliest {from} {len} any {d} {x} {e} {y}");
                model.agree(&line, &expected)?;
            }
        }
        model.agree("sky-dump", &dump(&sky, dims))?;
    }
    Ok(())
}
