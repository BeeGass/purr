//! How much checking there is, in numbers.

use super::WIDTH;
use crate::canvas::{Align, Canvas, Look, Theme, count};
use crate::data::{Problem, Results};

pub(crate) fn checks(results: &Results, theme: &'static Theme) -> Result<String, Problem> {
    let table = results.table("checks.tsv")?;
    let tiles: Vec<_> = table.rows().collect();
    let mut canvas = Canvas::new(theme, WIDTH, 104.0);
    canvas.name("How it is checked");
    let pitch = WIDTH / tiles.len().max(1) as f64;
    for (i, tile) in tiles.iter().enumerate() {
        let left = pitch * i as f64;
        let value = tile.number("value")?;
        let shown = if value >= 1e6 {
            format!("{:.0} million", value / 1e6)
        } else {
            count(value)
        };
        if i > 0 {
            canvas.rule((left - 18.0, 8.0), (left - 18.0, 96.0), theme.grid);
        }
        canvas.text(left, 38.0, Align::Start, Look::Figure, &shown);
        canvas.text(left, 66.0, Align::Start, Look::Label, tile.text("what"));
        canvas.text(left, 84.0, Align::Start, Look::Note, tile.text("more"));
        canvas.describe(&format!(
            "{shown} {}, {}.",
            tile.text("what"),
            tile.text("more")
        ));
    }
    Ok(canvas.finish())
}
