//! What the thing itself costs.

use super::WIDTH;
use crate::canvas::{Align, Canvas, Look, Theme, count};
use crate::data::{Problem, Results};

pub(crate) fn footprint(results: &Results, theme: &'static Theme) -> Result<String, Problem> {
    let table = results.table("footprint.tsv")?;
    let size = results.table("size.tsv")?;
    let both = |queue: &str, column: &str| -> Result<[f64; 2], Problem> {
        let of = |system| table.mean(&[("system", system), ("metric", queue)], column);
        Ok([of("purr")?, of("slurm")?])
    };
    let sizes = |column| -> Result<[f64; 2], Problem> {
        let of = |system| size.mean(&[("system", system)], column);
        Ok([of("purr")?, of("slurm")?])
    };
    let figures = [
        (
            "Memory, 10,000 jobs waiting",
            "MB",
            both("footprint_queue", "memory_mb")?,
        ),
        (
            "Wakes up when idle",
            "times a second",
            both("footprint_empty", "wakeups_per_s")?,
        ),
        ("Daemons to run", "with accounting", sizes("daemons")?),
        ("Lines of code", "without tests", sizes("lines_of_code")?),
    ];
    Ok(panels(
        theme,
        "Small enough to forget about",
        "One controller and one node on the same machine.",
        &figures,
    ))
}

/// One small chart for each number, each with a scale of its own.
pub(super) fn panels(
    theme: &'static Theme,
    title: &str,
    note: &str,
    panels: &[(&str, &str, [f64; 2])],
) -> String {
    let mut canvas = Canvas::new(theme, WIDTH, 172.0);
    canvas.heading(title, note);
    let pitch = (WIDTH + 30.0) / panels.len() as f64;
    for (i, (name, unit, values)) in panels.iter().enumerate() {
        let left = pitch * i as f64;
        let start = left + 44.0;
        let room = pitch - 30.0 - 44.0 - 64.0;
        canvas.text(left, 76.0, Align::Start, Look::Label, name);
        canvas.text(left, 93.0, Align::Start, Look::Note, unit);
        canvas.rule((start, 104.0), (start, 164.0), theme.base);
        let most = values[0].max(values[1]).max(f64::MIN_POSITIVE);
        for (row, (system, value)) in ["purr", "Slurm"].iter().zip(values).enumerate() {
            let y = 108.0 + 28.0 * row as f64;
            let length = value / most * room;
            let color = if row == 0 { theme.accent } else { theme.gray };
            let shown = if *value < 10.0 && value.fract() > 0.049 {
                format!("{value:.1}")
            } else {
                count(*value)
            };
            canvas.text(left, y + 14.0, Align::Start, Look::Note, system);
            canvas.draw_bar(start, y, length, 19.0, color);
            canvas.text(
                start + length.max(1.5) + 7.0,
                y + 14.0,
                Align::Start,
                Look::Value,
                &shown,
            );
            canvas.describe(&format!("{name}, {system}: {shown}."));
        }
    }
    canvas.finish()
}
