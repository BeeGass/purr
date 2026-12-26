//! A real GPU, second by second: a job that holds it and one that uses what the first leaves idle.

use super::WIDTH;
use crate::canvas::{Align, Canvas, Look, Theme};
use crate::data::{Problem, Results};

const LEFT: f64 = 196.0;
const RIGHT: f64 = WIDTH - 90.0;
const HIGH: f64 = 74.0;

pub(crate) fn gpu(results: &Results, theme: &'static Theme) -> Result<String, Problem> {
    let table = results.table("gpu.tsv")?;
    let mut seconds = Vec::new();
    for row in table.rows() {
        seconds.push((row.number("owner")?, row.number("guest")?));
    }
    let length = seconds.len().max(1) as f64;
    // As fast as the owner goes when it has the card for itself.
    let mut speeds: Vec<f64> = seconds
        .iter()
        .map(|(owner, _)| *owner)
        .filter(|v| *v > 0.0)
        .collect();
    speeds.sort_by(f64::total_cmp);
    let full = speeds.get(speeds.len() / 2).copied().unwrap_or(1.0);
    // The seconds in which it computed; one in which it began or stopped counts in part.
    let share = |part: fn(&(f64, f64)) -> f64| {
        let busy = |speed: f64| {
            if speed > 0.9 * full {
                1.0
            } else {
                speed / full
            }
        };
        let sum: f64 = seconds.iter().map(|s| busy(part(s))).sum();
        (sum / length * 100.0).round()
    };
    let (owner, guest) = (share(|s| s.0), share(|s| s.1));
    let title = format!(
        "A reserved GPU works {owner:.0}% of the time, and {:.0}% with a guest",
        owner + guest
    );

    let mut canvas = Canvas::new(theme, WIDTH, 290.0);
    canvas.heading(
        &title,
        "Kernels per second on a real card. Its owner computes now and then; a job of a spare partition uses the time between.",
    );
    let lanes = [
        ("Owner", "holds the whole card", theme.other, owner, 72.0),
        (
            "Guest",
            "only while the owner rests",
            theme.accent,
            guest,
            72.0 + HIGH + 26.0,
        ),
    ];
    for (i, (name, more, color, percent, top)) in lanes.into_iter().enumerate() {
        let bottom = top + HIGH;
        canvas.text(0.0, top + 30.0, Align::Start, Look::Label, name);
        canvas.text(0.0, top + 47.0, Align::Start, Look::Note, more);
        canvas.rule((LEFT, top), (RIGHT, top), theme.grid);
        canvas.rule((LEFT, bottom), (RIGHT, bottom), theme.base);
        let place = |second: usize, speed: f64| {
            let x = LEFT + second as f64 / length * (RIGHT - LEFT);
            (x, bottom - (speed / full).min(1.02) * HIGH)
        };
        let points: Vec<_> = seconds
            .iter()
            .enumerate()
            .flat_map(|(at, both)| {
                let speed = if i == 0 { both.0 } else { both.1 };
                [place(at, speed), place(at + 1, speed)]
            })
            .collect();
        canvas.wash(&points, bottom, color);
        canvas.line(&points, color);
        canvas.text(
            RIGHT + 14.0,
            top + 34.0,
            Align::Start,
            Look::Value,
            &format!("{percent:.0}%"),
        );
        canvas.text(
            RIGHT + 14.0,
            top + 50.0,
            Align::Start,
            Look::Note,
            "of the time",
        );
    }
    let axis = 72.0 + 2.0 * HIGH + 26.0 + 20.0;
    for minute in 0..=(seconds.len() / 60) {
        let x = LEFT + minute as f64 * 60.0 / length * (RIGHT - LEFT);
        let name = if minute == 0 {
            "0".to_owned()
        } else {
            format!("{minute} min")
        };
        canvas.text(x, axis, Align::Middle, Look::Note, &name);
    }
    canvas.describe(&format!(
        "Over {} seconds the owner computes {owner:.0} percent of the time and the guest {guest:.0} percent, one after the other.",
        seconds.len()
    ));
    Ok(canvas.finish())
}
