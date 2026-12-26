//! How long the scheduler thinks, against the size of the cluster.

use std::collections::BTreeMap;

use super::WIDTH;
use crate::canvas::{Align, Canvas, Log, Look, Theme, count, time};
use crate::data::{Problem, Results};

const X: Log = Log {
    values: (10.0, 10_000.0),
    places: (64.0, 590.0),
};
const Y: Log = Log {
    values: (0.1, 1000.0),
    places: (300.0, 74.0),
};

pub(crate) fn scheduler(results: &Results, theme: &'static Theme) -> Result<String, Problem> {
    let table = results.table("scheduler.tsv")?;
    // The easiest and the hardest of the queues that were tried, for each number of nodes.
    let mut range: BTreeMap<u32, (f64, f64)> = BTreeMap::new();
    for row in table.matching(&[("queued", "10000")]) {
        let ms = row.number("full_ms")?;
        let (easy, hard) = range.entry(row.number("nodes")? as u32).or_insert((ms, ms));
        *easy = easy.min(ms);
        *hard = hard.max(ms);
    }

    let mut canvas = Canvas::new(theme, WIDTH, 346.0);
    canvas.heading(
        "One look at 10,000 waiting jobs",
        "Time of one pass of the scheduler over the whole queue, on nodes that are all busy, for six kinds of queues.",
    );
    for value in Y.tens() {
        canvas.rule(
            (X.places.0, Y.at(value)),
            (X.places.1, Y.at(value)),
            theme.grid,
        );
        let name = if value < 1000.0 {
            format!("{value} ms")
        } else {
            "1 s".to_owned()
        };
        canvas.text(
            X.places.0 - 10.0,
            Y.at(value) + 4.0,
            Align::End,
            Look::Note,
            &name,
        );
    }
    for value in X.tens() {
        let unit = if value < X.values.1 { "" } else { " nodes" };
        let name = count(value) + unit;
        canvas.text(
            X.at(value),
            Y.places.0 + 20.0,
            Align::Middle,
            Look::Note,
            &name,
        );
    }

    let line = |part: fn(&(f64, f64)) -> f64| -> Vec<(f64, f64)> {
        let points = range.iter();
        points
            .map(|(nodes, both)| (X.at(f64::from(*nodes)), Y.at(part(both))))
            .collect()
    };
    let (easy, hard) = (line(|both| both.0), line(|both| both.1));
    canvas.band(&easy, &hard, theme.accent);
    let labels = [
        (hard, "The hardest", "all different, 2 to 16 nodes each"),
        (easy, "The easiest", "all alike, a part of one node"),
    ];
    for (points, name, more) in labels {
        canvas.line(&points, theme.accent);
        let Some((x, y)) = points.last().copied() else {
            return Err(Problem("scheduler.tsv is empty".to_owned()));
        };
        let ms = Y.value(y);
        canvas.dot(x, y, theme.accent);
        canvas.text(x + 14.0, y + 4.5, Align::Start, Look::Value, &time(ms));
        canvas.text(x + 72.0, y + 4.5, Align::Start, Look::Label, name);
        canvas.text(x + 72.0, y + 21.0, Align::Start, Look::Note, more);
        canvas.describe(&format!(
            "{name} queue, {more}: {} on 10,000 nodes.",
            time(ms)
        ));
    }
    Ok(canvas.finish())
}
