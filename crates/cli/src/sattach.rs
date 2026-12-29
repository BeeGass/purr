//! `sattach`: joins the streams of a running step from a second place. The step goes on
//! whatever becomes of this command, and `srun` keeps its streams.

mod session;
#[cfg(test)]
mod tests;

use std::fmt::Write as _;

use purr_conf::grammar;
use purr_core::hostlist;
use purr_core::msg::JobSel;
use purr_core::step::{FromStep, Knock, Watched};
use purr_core::view::JobFilter;

use self::session::{Session, open};
use crate::args::Args;
use crate::ctl::{CtlError, Target};
use crate::facts::{Facts, People};
use crate::running::named;
use crate::{Stop, complain};

const OPTIONS: &str = "error-filter= help:h input-filter= label:l layout: output-filter= pty: \
quiet:Q usage:u verbose:v version:V";

const HELP: &str = "\
Usage: sattach [options] <jobid.stepid>
  -l, --label               the number of the task before each of its lines
      --layout              where the tasks of the step are, and nothing else
      --input-filter=TASK   what is typed goes to this task only
      --output-filter=TASK  of standard output, only what this task writes
      --error-filter=TASK   of standard error, only what this task writes
      --pty                 keys go to the terminal of task zero as they are typed
  -Q, --quiet               no warnings
  -v, --verbose             accepted
      --help, --usage       this text
  -V, --version             the version
";

const USAGE: &str = "Usage: sattach [options] <jobid.stepid>";

#[derive(Debug, Default, PartialEq)]
struct Options {
    step: u32,
    label: bool,
    layout: bool,
    pty: bool,
    quiet: bool,
    input: Option<u32>,
    output: Option<u32>,
    error: Option<u32>,
}

fn fail(what: impl std::fmt::Display) -> Stop {
    Stop::error("sattach", what)
}

fn parse(args: Vec<String>) -> Result<(Options, JobSel), Stop> {
    let args = Args::command("sattach", OPTIONS, HELP, args, &[])?;
    let [operand] = &args.operands[..] else {
        return Err(fail(format_args!("too many parameters\n{USAGE}")));
    };
    let unread = || {
        fail(format_args!(
            "Failed to parse stepid from command line options\n{USAGE}"
        ))
    };
    let (job, step) = operand.split_once('.').ok_or_else(unread)?;
    if matches!(step, "batch" | "extern" | "interactive") {
        return Err(fail("Cannot be used with extern or batch steps"));
    }
    let job = grammar::job_sel(job).map_err(|_| unread())?;
    let filter = |name: &str| {
        let number = |v: &str| {
            let bad = || fail(format_args!("Invalid numeric value \"{v}\" for {name}."));
            v.parse().map_err(|_| bad())
        };
        args.get(name).map(number).transpose()
    };
    let options = Options {
        step: step.parse().map_err(|_| unread())?,
        label: args.has("label"),
        layout: args.has("layout"),
        pty: args.has("pty"),
        quiet: args.has("quiet"),
        input: filter("input-filter")?,
        output: filter("output-filter")?,
        error: filter("error-filter")?,
    };
    if options.pty && (options.input.or(options.output).or(options.error)).is_some() {
        let why = "--pty cannot be used with --input-filter, --output-filter or --error-filter";
        return Err(fail(why));
    }
    Ok((options, job))
}

/// The layout as Slurm prints it. `names` are the nodes of the job.
fn layout(watched: &Watched, names: &[&str]) -> String {
    let name = |rank: u32| names.get(rank as usize).copied().unwrap_or("?");
    let tasks: u32 = watched.layout.iter().map(|n| n.tasks).sum();
    let nodes: Vec<&str> = watched.layout.iter().map(|n| name(n.rank)).collect();
    let mut out = format!(
        "Job step layout:\n\t{tasks} tasks, {} nodes ({})\n\n",
        nodes.len(),
        hostlist::compress(&nodes)
    );
    for (at, node) in watched.layout.iter().enumerate() {
        let name = name(node.rank);
        let _ = write!(out, "\tNode {at} ({name}), {} task(s): ", node.tasks);
        for task in node.first_task..node.first_task + node.tasks {
            let _ = write!(out, "{task} ");
        }
        out.push('\n');
    }
    out
}

/// Why the step cannot be had.
fn no_step(why: impl std::fmt::Display) -> i32 {
    complain!("sattach", "Could not get job step info: {why}");
    1
}

fn attach(options: &Options, sel: &JobSel) -> Result<i32, CtlError> {
    let home = Target::own();
    let view = home.connect()?.jobs(JobFilter {
        jobs: vec![sel.clone()],
        ..JobFilter::default()
    })?;
    let job = match named(&view, sel) {
        Ok(job) => job,
        Err(why) => return Ok(no_step(why)),
    };
    let people = People::default();
    let facts = Facts {
        view: &view,
        config: None,
        people: &people,
    };
    let names = facts.node_names(job);
    let Some(&first) = names.first() else {
        return Ok(no_step("Job/step already completing or completed"));
    };
    let knock = Knock::Watch {
        job: job.id,
        step: options.step,
    };
    let (end, watched) = match open(&home, first, &knock) {
        Ok((end, FromStep::Watching(watched))) => (end, watched),
        Ok((_, FromStep::Refused(why))) => return Ok(no_step(why)),
        Ok(_) => return Ok(no_step("Unexpected message received")),
        Err(why) => return Ok(no_step(format_args!("{first}: {why}"))),
    };
    if options.layout {
        crate::emit(&layout(&watched, &names));
        return Ok(0);
    }
    let session = Session::new(options, job.id, &watched);
    Ok(session.run(&home, &knock, &names, end, &watched))
}

/// Runs the command and returns its exit status.
pub fn run(args: Vec<String>) -> i32 {
    let (options, job) = match parse(args) {
        Ok(parsed) => parsed,
        Err(stop) => return stop.report(),
    };
    attach(&options, &job).unwrap_or_else(no_step)
}
