//! What is left of the jobs that `sbatch` has accepted when the controller is killed.

use super::WIDTH;
use crate::canvas::{Align, Canvas, Look, Theme};
use crate::data::{Problem, Results};

const COLUMNS: usize = 25;
const CELL: f64 = 16.0;

pub(crate) fn durability(results: &Results, theme: &'static Theme) -> Result<String, Problem> {
    let table = results.table("crash.tsv")?;
    let mut canvas = Canvas::new(theme, WIDTH, 176.0);
    canvas.heading(
        "What is left when the controller is killed",
        "sbatch has said yes a hundred times, then comes kill -9, and a new start. A full square is a job that is still there.",
    );
    for (i, (system, name)) in [("purr", "purr"), ("slurm", "Slurm")].iter().enumerate() {
        let wanted = [("system", *system), ("variant", "burst")];
        let all = table.uniform_count(&wanted, "acknowledged")?;
        let missing = table.uniform_count(&wanted, "missing")?;
        let kept = all
            .checked_sub(missing)
            .ok_or_else(|| Problem(format!("{system} lost more jobs than it acknowledged")))?;
        let left = i as f64 * (WIDTH / 2.0 + 10.0);
        let color = if i == 0 { theme.accent } else { theme.gray };
        canvas.text(left, 76.0, Align::Start, Look::Label, name);
        canvas.text(
            left + COLUMNS as f64 * CELL - 3.0,
            76.0,
            Align::End,
            Look::Value,
            &format!("{kept} of {all}"),
        );
        for job in 0..all {
            let x = left + (job % COLUMNS) as f64 * CELL;
            let y = 88.0 + (job / COLUMNS) as f64 * CELL;
            let side = CELL - 3.0;
            canvas.raw(&if job < kept {
                format!(r#"<rect x="{x:.1}" y="{y:.1}" width="{side}" height="{side}" rx="3" fill="{color}"/>"#)
            } else {
                format!(
                    r#"<rect x="{:.1}" y="{:.1}" width="{}" height="{}" rx="2.5" fill="none" stroke="{}"/>"#,
                    x + 0.5,
                    y + 0.5,
                    side - 1.0,
                    side - 1.0,
                    theme.base
                )
            });
        }
        canvas.describe(&format!("{name}: {kept} of {all} jobs are there."));
    }
    Ok(canvas.finish())
}
