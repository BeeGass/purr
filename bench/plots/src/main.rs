//! Draws the figures of the README and of the documentation, each once for light and once for dark
//! pages: the charts from the measurements in `bench/results`, the diagrams and the terminal
//! sessions from the files beside this program. Run it from the root of the repository:
//!
//! ```text
//! cargo run --manifest-path bench/plots/Cargo.toml
//! ```

mod canvas;
mod data;
mod diagrams;
mod figures;
mod terminal;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use canvas::{DARK, LIGHT, Theme};
use data::{Problem, Results};
use figures::release;

type Figure = fn(&Results, &'static Theme) -> Result<String, Problem>;

/// What the documentation shows, and where its measurements are. What only changes with the
/// hardware, or takes a cluster, is not measured again for each release.
const CURRENT: [(&str, &str, Figure); 11] = [
    ("latency", "0.2.2", release::latency),
    ("throughput", "0.2.2", figures::throughput),
    ("load", "0.2.2", release::load),
    ("storage", "0.2.2", release::storage),
    ("durability", "0.2.2", figures::durability),
    ("footprint", "0.2.2", release::footprint),
    ("scheduler", "0.2.2", figures::scheduler),
    ("checks", "0.2.2", figures::checks),
    ("cluster", "format7", release::cluster),
    ("shards", "format7", release::shards),
    ("lending", ".", figures::gpu),
];

/// The figures of 0.1.0, which stay as they were.
const FIRST: [(&str, Figure); 7] = [
    ("latency", figures::latency),
    ("throughput", figures::archived_throughput),
    ("scheduler", figures::scheduler),
    ("gpu", figures::gpu),
    ("footprint", figures::footprint),
    ("durability", figures::durability),
    ("checks", figures::checks),
];

const ASSETS: &str = ".assets";
const DIAGRAMS: &str = "bench/plots/diagrams";
const SESSIONS: &str = "bench/plots/terminal";

fn draw_all() -> Result<(), Problem> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (results, assets) = match args.as_slice() {
        [] => return draw_documentation(),
        // For a look at what a new run of the benchmarks says.
        [results, assets] => (results, assets),
        _ => {
            let usage = "usage: purr-plots [RESULTS_DIR ASSETS_DIR]";
            return Err(Problem(usage.to_owned()));
        }
    };
    let new = CURRENT.into_iter().map(|(name, _, draw)| (name, draw));
    for (name, draw) in new {
        if let Err(Problem(why)) = figure(&Results::new(results.into()), assets, name, draw) {
            eprintln!("{name} is left out: {why}");
        }
    }
    Ok(())
}

fn draw_documentation() -> Result<(), Problem> {
    for (name, source) in files(DIAGRAMS, "svg")? {
        for theme in [&LIGHT, &DARK] {
            let svg = diagrams::themed(&source, theme)?;
            write(&format!("{ASSETS}/diagrams"), &name, theme, &svg)?;
        }
    }
    for (name, source) in files(SESSIONS, "txt")? {
        let (title, session) = source.split_once('\n').unwrap_or_default();
        if let Some(long) = session
            .lines()
            .find(|l| l.chars().count() > terminal::COLUMNS)
        {
            return Err(Problem(format!("{name}: too long for a line: {long}")));
        }
        for theme in [&LIGHT, &DARK] {
            let svg = terminal::draw(title, session, theme);
            write(&format!("{ASSETS}/terminal"), &name, theme, &svg)?;
        }
    }
    let measured = Path::new("bench/results");
    for (name, draw) in FIRST {
        figure(&Results::new(measured.into()), ASSETS, name, draw)?;
    }
    for (name, from, draw) in CURRENT {
        let assets = format!("{ASSETS}/figures");
        figure(&Results::new(measured.join(from)), &assets, name, draw)?;
    }
    Ok(())
}

fn figure(results: &Results, assets: &str, name: &str, draw: Figure) -> Result<(), Problem> {
    for theme in [&LIGHT, &DARK] {
        write(assets, name, theme, &draw(results, theme)?)?;
    }
    Ok(())
}

/// The files of a directory that end like this: their names without the end, and what is in them.
fn files(dir: &str, end: &str) -> Result<Vec<(String, String)>, Problem> {
    let bad = |path: &Path, e: std::io::Error| Problem(format!("{}: {e}", path.display()));
    let entries = std::fs::read_dir(dir).map_err(|e| bad(Path::new(dir), e))?;
    let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    paths.retain(|path| path.extension().is_some_and(|e| e == end));
    paths.sort();
    let read = |path: &PathBuf| {
        let text = std::fs::read_to_string(path).map_err(|e| bad(path, e))?;
        let name = path.file_stem().unwrap_or_default();
        Ok((name.to_string_lossy().into_owned(), text))
    };
    paths.iter().map(read).collect()
}

fn write(assets: &str, name: &str, theme: &Theme, svg: &str) -> Result<(), Problem> {
    let path = Path::new(assets).join(format!("{name}-{}.svg", theme.name));
    std::fs::create_dir_all(assets)
        .and_then(|()| std::fs::write(&path, svg))
        .map_err(|e| Problem(format!("{}: {e}", path.display())))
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
