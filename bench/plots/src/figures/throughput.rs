//! How many short jobs a second go through.

use super::{SYSTEMS, WIDTH};
use crate::canvas::{Align, Canvas, Look, Theme, count};
use crate::data::{Problem, Results};

const LEFT: f64 = 130.0;
const ROOM: f64 = 640.0;

pub(crate) fn throughput(results: &Results, theme: &'static Theme) -> Result<String, Problem> {
    let table = results.table("burst.tsv")?;
    let mut canvas = Canvas::new(theme, WIDTH, 178.0);
    canvas.heading(
        "A thousand jobs that do nothing",
        "Jobs per second, from the first submission until the last job is over. Each job has an sbatch of its own.",
    );
    let mut rates = Vec::new();
    for (system, name) in SYSTEMS {
        let wanted = [("metric", "burst_separate_idle"), ("system", system)];
        rates.push((name, table.mean(&wanted, "jobs_per_s")?));
    }
    let most = rates.iter().map(|(_, rate)| *rate).fold(1.0, f64::max);
    canvas.rule((LEFT, 62.0), (LEFT, 170.0), theme.base);
    for (i, (name, rate)) in rates.iter().enumerate() {
        let y = 70.0 + 36.0 * i as f64;
        let color = if i == 0 { theme.accent } else { theme.gray };
        let length = rate / most * ROOM;
        let value = if *rate < 10.0 {
            format!("{rate:.1}")
        } else {
            count(*rate)
        };
        canvas.text(LEFT - 12.0, y + 14.5, Align::End, Look::Label, name);
        canvas.draw_bar(LEFT, y, length, 20.0, color);
        canvas.text(
            LEFT + length + 10.0,
            y + 14.5,
            Align::Start,
            Look::Value,
            &value,
        );
        canvas.describe(&format!("{name}: {value} jobs per second."));
    }
    Ok(canvas.finish())
}
