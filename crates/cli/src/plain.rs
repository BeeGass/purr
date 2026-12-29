//! The plain commands: `purr run`, `purr batch` and those that follow a job. They are for people
//! who have never used Slurm, for scripts, and for programs that are told in one sentence how
//! to run something.
//!
//! They know few options, each with a name that says what it is, and a job says what it needs:
//! there are no defaults to be surprised by. What they do is what `srun`, `sbatch` and the
//! others do, with the same code.

use purr_conf::grammar;
use purr_core::msg::JobSel;

use crate::args::Args;
use crate::ctl::Target;
use crate::{Stop, multi};

mod lists;
mod service;
mod start;
mod track;

pub use lists::{history, queue};
pub use service::{off, on};
pub use start::{batch, run};
pub use track::{cancel, logs, status, wait};
pub(crate) use track::{exit_status, said};

/// Ends a command that could not ask, or was refused: says why and returns the status.
fn failed(cmd: &str, why: impl std::fmt::Display) -> i32 {
    crate::complain!(cmd, "{why}");
    1
}

/// The cluster of `-M` or `SLURM_CLUSTERS`, or else the own one.
fn cluster(cmd: &str, args: &Args) -> Result<Target, i32> {
    let named = args.get("clusters").map(str::to_owned);
    let named = multi::list(named, &|name| std::env::var(name).ok());
    if args.has("glob") && args.has("clusters") {
        return multi::select_one(cmd, named.as_deref(), true);
    }
    multi::single(cmd, named.as_deref())
}

/// The jobs named on a command line, at least one.
fn jobs(cmd: &str, args: &Args) -> Result<Vec<JobSel>, Stop> {
    let words = args
        .operands
        .iter()
        .map(|word| grammar::job_items(word).map_err(|why| Stop::error(cmd, why)))
        .collect::<Result<Vec<_>, _>>()?;
    let read = |word: &str| {
        let bad = |_| Stop::error(cmd, format_args!("\"{word}\" is not the id of a job"));
        grammar::job_sel(word).map_err(bad)
    };
    let jobs: Vec<JobSel> = words
        .into_iter()
        .flatten()
        .map(read)
        .collect::<Result<_, _>>()?;
    if jobs.is_empty() {
        return Err(Stop::error(cmd, "Which job? Its id is missing"));
    }
    Ok(jobs)
}

/// The one job of a command that is about one.
fn job(cmd: &str, args: &Args) -> Result<JobSel, Stop> {
    let mut jobs = jobs(cmd, args)?;
    match (jobs.pop(), jobs.is_empty()) {
        (Some(job), true) => Ok(job),
        _ => Err(Stop::error(cmd, "One job at a time")),
    }
}

#[cfg(test)]
mod tests;
