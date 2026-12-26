//! How long people wait for what they do most.

use super::{SYSTEMS, WIDTH};
use crate::canvas::{Align, Canvas, Log, Look, Theme, time};
use crate::data::{Problem, Results};

/// What is waited for, more about it, and the name of the measurement.
const ROWS: [(&str, &str, &str); 6] = [
    (
        "A job is accepted",
        "sbatch",
        "sbatch_sequential_latency_held",
    ),
    ("A command has run", "srun true", "srun_true_latency"),
    (
        "The next job starts",
        "after one that has just ended",
        "submit_to_start_idle_back_to_back",
    ),
    (
        "A small job starts",
        "beside a large one that waits",
        "submit_to_start_behind_blocked_job",
    ),
    ("An empty queue is listed", "squeue", "squeue_empty_latency"),
    ("10,000 jobs are listed", "squeue", "squeue_all"),
];

const TOP: f64 = 104.0;
const PITCH: f64 = 44.0;
const SCALE: Log = Log {
    values: (0.1, 100_000.0),
    places: (300.0, WIDTH - 30.0),
};

pub(crate) fn latency(results: &Results, theme: &'static Theme) -> Result<String, Problem> {
    let table = results.table("commands.tsv")?;
    let bottom = TOP + PITCH * (ROWS.len() as f64 - 0.5);
    let mut canvas = Canvas::new(theme, WIDTH, bottom + 40.0);
    canvas.heading(
        "Nothing waits for a timer",
        "How long it takes until something has happened. Each step to the right is ten times as long.",
    );

    let mut x = 5.0;
    for ((_, name), room) in SYSTEMS.iter().zip([70.0, 116.0, 0.0]) {
        mark(&mut canvas, x, 66.0, name);
        canvas.text(x + 13.0, 70.5, Align::Start, Look::Label, name);
        x += room;
    }

    for value in SCALE.tens() {
        let x = SCALE.at(value);
        canvas.rule((x, TOP - 16.0), (x, bottom), theme.grid);
        let name = match value {
            v if v < 1000.0 => format!("{v} ms"),
            v => format!("{} s", v / 1000.0),
        };
        canvas.text(x, bottom + 20.0, Align::Middle, Look::Note, &name);
    }

    for (i, (what, more, metric)) in ROWS.iter().enumerate() {
        let y = TOP + PITCH * i as f64;
        canvas.text(0.0, y + 1.0, Align::Start, Look::Label, what);
        canvas.text(0.0, y + 17.0, Align::Start, Look::Note, more);
        let y = y + 4.0;
        let mut values = Vec::new();
        for (system, name) in SYSTEMS {
            let median = table.mean(&[("metric", metric), ("system", system)], "p50")?;
            values.push((median, name));
        }
        let said: Vec<_> = values
            .iter()
            .map(|(v, name)| format!("{name} {}", time(*v)))
            .collect();
        canvas.describe(&format!("{what} ({more}): {}.", said.join("; ")));
        let purr = values[0].0;
        let slowest = values.iter().map(|(v, _)| *v).fold(0.0, f64::max);
        canvas.line(&[(SCALE.at(purr), y), (SCALE.at(slowest), y)], theme.grid);
        for (value, name) in values.iter().rev() {
            mark(&mut canvas, SCALE.at(*value), y, name);
        }
        canvas.text(
            SCALE.at(purr) - 13.0,
            y + 4.5,
            Align::End,
            Look::Value,
            &time(purr),
        );
        canvas.text(
            SCALE.at(slowest) + 13.0,
            y + 4.5,
            Align::Start,
            Look::Label,
            &time(slowest),
        );
    }
    Ok(canvas.finish())
}

fn mark(canvas: &mut Canvas, x: f64, y: f64, name: &str) {
    let theme = canvas.theme;
    match name {
        "purr" => canvas.dot(x, y, theme.accent),
        "Slurm, tuned" => canvas.dot(x, y, theme.gray),
        _ => canvas.ring(x, y, theme.gray),
    }
}
