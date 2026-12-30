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

fn draw_all() -> Result<(), Problem> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (results_dir, assets_dir, skip_missing) = match args.as_slice() {
        [] => ("bench/results", "docs/assets", false),
        [results, assets] => (results.as_str(), assets.as_str(), true),
        _ => {
            return Err(Problem(
                "usage: purr-plots [RESULTS_DIR ASSETS_DIR]".to_owned(),
            ));
        }
    };
    let results = Results::new(results_dir.into());
    let assets = Path::new(assets_dir);
    std::fs::create_dir_all(assets)
        .map_err(|e| Problem(format!("{}: {e}", assets.display())))?;
    for (name, draw) in FIGURES {
        for theme in [&LIGHT, &DARK] {
            let svg = match draw(&results, theme) {
                Ok(svg) => svg,
                Err(_) if skip_missing => continue,
                Err(err) => return Err(err),
            };
            let path = assets.join(format!("{name}-{}.svg", theme.name));
            std::fs::write(&path, svg)
                .map_err(|e| Problem(format!("{}: {e}", path.display())))?;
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
