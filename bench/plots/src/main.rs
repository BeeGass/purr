//! Draws the figures of the README and of the documentation from the measurements in
//! `bench/results`, each once for light and once for dark pages. Run it from the root of the
//! repository:
//!
//! ```text
//! cargo run --manifest-path bench/plots/Cargo.toml
//! ```

mod canvas;
mod data;
mod figures;

use std::path::Path;
use std::process::ExitCode;

use canvas::{DARK, LIGHT, Theme};
use data::{Problem, Results};

type Figure = fn(&Results, &'static Theme) -> Result<String, Problem>;

const FIGURES: [(&str, Figure); 7] = [
    ("latency", figures::latency),
    ("throughput", figures::throughput),
    ("scheduler", figures::scheduler),
    ("gpu", figures::gpu),
    ("footprint", figures::footprint),
    ("durability", figures::durability),
    ("checks", figures::checks),
];

const FORMAT7: [(&str, Figure); 5] = [
    ("latency", figures::format7::latency),
    ("cluster", figures::format7::cluster),
    ("gpu", figures::format7::gpu),
    ("durability", figures::format7::durability),
    ("checks", figures::checks),
];

fn draw_all() -> Result<(), Problem> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [] => {
            draw("bench/results", ".assets", &FIGURES, false)?;
            draw("bench/results/format7", ".assets/format7", &FORMAT7, false)
        }
        [results, assets] => draw(results, assets, &FIGURES, true),
        [flag, results, assets] if flag == "--format7" => draw(results, assets, &FORMAT7, false),
        _ => Err(Problem(
            "usage: purr-plots [[--format7] RESULTS_DIR ASSETS_DIR]".to_owned(),
        )),
    }
}

fn draw(
    results_dir: &str,
    assets_dir: &str,
    figures: &[(&str, Figure)],
    skip_missing: bool,
) -> Result<(), Problem> {
    let results = Results::new(results_dir.into());
    let assets = Path::new(assets_dir);
    std::fs::create_dir_all(assets).map_err(|e| Problem(format!("{}: {e}", assets.display())))?;
    for &(name, render) in figures {
        for theme in [&LIGHT, &DARK] {
            let svg = match render(&results, theme) {
                Ok(svg) => svg,
                Err(_) if skip_missing => continue,
                Err(err) => return Err(err),
            };
            let path = assets.join(format!("{name}-{}.svg", theme.name));
            std::fs::write(&path, svg).map_err(|e| Problem(format!("{}: {e}", path.display())))?;
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    match draw_all() {
        Ok(()) => ExitCode::SUCCESS,
        Err(Problem(what)) => {
            eprintln!("purr-plots: {what}");
            ExitCode::FAILURE
        }
    }
}
