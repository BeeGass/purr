//! How many short jobs a second go through.

use super::{SYSTEMS, WIDTH};
use crate::canvas::{Align, Canvas, Look, Theme, count};
use crate::data::{Problem, Results};

pub(crate) fn archived_throughput(
    results: &Results,
    theme: &'static Theme,
) -> Result<String, Problem> {
    draw(results, theme, true)
}

pub(crate) fn throughput(results: &Results, theme: &'static Theme) -> Result<String, Problem> {
    draw(results, theme, false)
}

fn draw(results: &Results, theme: &'static Theme, archive: bool) -> Result<String, Problem> {
    let table = results.table("burst.tsv")?;
    let mut canvas = Canvas::new(theme, WIDTH, 178.0);
    let left = if archive {
        canvas.heading(
            "A thousand jobs that do nothing",
            "Jobs per second, from the first submission until the last job is over. Each job has an sbatch of its own.",
        );
        130.0
    } else {
        canvas.heading(
            "Completed jobs per second",
            "Mean rates from first submission to last completion. Each job has its own sbatch. Batch sizes and rounds are shown below.",
        );
        295.0
    };
    let mut rates = Vec::new();
    for (system, name) in SYSTEMS {
        let wanted = [("metric", "burst_separate_idle"), ("system", system)];
        let rate = table.mean(&wanted, "jobs_per_s")?;
        let mut sample = String::new();
        if !archive {
            let jobs = table.uniform_count(&wanted, "jobs")?;
            if jobs == 0 || jobs != table.uniform_count(&wanted, "completed")? {
                return Err(Problem(format!("incomplete burst round for {system}")));
            }
            let rounds = table.matching(&wanted).count();
            let unit = if rounds == 1 { "round" } else { "rounds" };
            sample = format!("{} jobs × {rounds} {unit}", count(jobs as f64));
        }
        rates.push((name, rate, sample));
    }
    let most = rates.iter().map(|(_, rate, _)| *rate).fold(1.0, f64::max);
    canvas.rule((left, 62.0), (left, 170.0), theme.base);
    for (i, (name, rate, sample)) in rates.iter().enumerate() {
        let y = 70.0 + 36.0 * i as f64;
        let color = if i == 0 { theme.accent } else { theme.gray };
        let length = rate / most * (770.0 - left);
        let value = if *rate < 10.0 {
            format!("{rate:.1}")
        } else {
            count(*rate)
        };
        canvas.text(118.0, y + 14.5, Align::End, Look::Label, name);
        if !sample.is_empty() {
            canvas.text(left - 12.0, y + 14.5, Align::End, Look::Note, sample);
            canvas.describe(&format!("{name} measured {sample}."));
        }
        canvas.draw_bar(left, y, length, 20.0, color);
        canvas.text(
            left + length + 10.0,
            y + 14.5,
            Align::Start,
            Look::Value,
            &value,
        );
        canvas.describe(&format!("{name}: {value} jobs per second."));
    }
    Ok(canvas.finish())
}
