//! `purr outcome`: what a job found, for whoever asks later.

use std::fmt::Write as _;

use purr_conf::grammar;
use purr_core::msg::{JobChange, JobSel, Reply, Request};
use purr_core::outcome::{self, Entries};

use crate::args::Args;
use crate::ctl::{self, CtlError, Target};
use crate::json::Json;
use crate::{Stop, agent, multi, text};

const CMD: &str = "purr outcome";

const OPTIONS: &str = "clusters=M job=j json? help:h version:V";

const HELP: &str = "\
Usage: purr outcome [--job=ID] [NAME=VALUE...]

Records what a job found: scontrol show job, sacct --json and purr agent run show it, and
--dependency=afterif:ID:NAME.lt.VALUE can ask for it. An empty value (NAME=) takes a name out.
Without NAME=VALUE it prints what is recorded. A program may instead write such lines to the
file named by PURR_OUTCOME, which is read when the job ends.

  -j, --job=ID          of this job; by default the one this runs in
  -M, --clusters=NAME   of this cluster
      --json            print it as JSON

Names are letters, digits, `_`, `-` and `.`, up to 32 of them; values up to 256 bytes.
";

struct Options {
    job: JobSel,
    clusters: Option<String>,
    entries: Entries,
    json: bool,
}

/// The words that record something, checked before anything is sent.
fn entries(words: &[String]) -> Result<Entries, String> {
    let mut entries = Entries::new();
    for word in words {
        let Some((key, value)) = word.split_once('=') else {
            return Err(format!("not NAME=VALUE: {word}"));
        };
        if !outcome::valid_key(key) {
            return Err(format!("not a name: {key}"));
        }
        if value.len() > outcome::VALUE || value.contains(char::is_control) {
            return Err(format!(
                "the value of {key} is too long or has control characters"
            ));
        }
        entries.retain(|e| e.0 != key);
        entries.push((key.to_owned(), value.to_owned()));
    }
    if entries.len() > outcome::MOST {
        return Err(format!("at most {} names", outcome::MOST));
    }
    Ok(entries)
}

/// The job this runs in. A task of an array names itself as such: the id of the first one
/// alone would mean the whole array.
fn own(var: impl Fn(&str) -> Option<String>) -> Option<String> {
    let task = var("SLURM_ARRAY_JOB_ID").zip(var("SLURM_ARRAY_TASK_ID"));
    task.map(|(array, task)| format!("{array}_{task}"))
        .or_else(|| var("SLURM_JOB_ID"))
}

fn parse(args: Vec<String>, var: impl Fn(&str) -> Option<String>) -> Result<Options, Stop> {
    let args = Args::command(CMD, OPTIONS, HELP, args, &[])?;
    let fail = |m: String| Stop::error(CMD, m);
    let word = args
        .get("job")
        .map(str::to_owned)
        .or_else(|| own(&var))
        .ok_or_else(|| fail("not in a job: name it with --job".to_owned()))?;
    let job = grammar::job_sel(&word).map_err(|_| fail(format!("Invalid job id: {word}")))?;
    Ok(Options {
        job,
        clusters: args.get("clusters").map(str::to_owned),
        entries: entries(&args.operands).map_err(fail)?,
        json: args.has("json"),
    })
}

/// Asks for the job and prints what it recorded.
fn print(target: &Target, options: &Options) -> Result<i32, CtlError> {
    let view = target.connect()?.look_up(vec![options.job.clone()])?;
    let Some(job) = view.jobs.first() else {
        crate::complain!(CMD, "Invalid job id specified");
        return Ok(1);
    };
    let found: Vec<(&str, &str)> = outcome::of(&job.spec.labels).collect();
    let compact = agent::on() && !options.json;
    let out = if options.json || compact {
        Json::shaped(compact, |j| {
            j.raw("job_id", job.id);
            j.obj("outcome", |j| {
                for (name, value) in &found {
                    j.str(name, value);
                }
            });
        })
    } else {
        let mut out = String::new();
        for (name, value) in found {
            let _ = writeln!(out, "{}={}", name, text::safe(value));
        }
        out
    };
    crate::emit(&out);
    Ok(0)
}

fn record(target: &Target, options: &Options) -> Result<i32, CtlError> {
    let request = Request::Update {
        jobs: options.job.clone(),
        changes: vec![JobChange::Outcome(options.entries.clone())],
    };
    let why = match target.connect()?.request(request)? {
        Reply::Failed(failed) => failed.into_iter().next().map(|f| f.1),
        Reply::Refused(why) => Some(why),
        Reply::Submitted { .. }
        | Reply::Estimate { .. }
        | Reply::Reserved(_)
        | Reply::Event(_)
        | Reply::Accounted(_)
        | Reply::Undone { .. }
        | Reply::Service(_)
        | Reply::Sweep(_)
        | Reply::Dispatch(_)
        | Reply::Federation(_)
        | Reply::Artifact(_, _)
        | Reply::TriggerSet(_) => return Err(CtlError::Unexpected),
    };
    let Some(why) = why else {
        return Ok(0);
    };
    if agent::on() {
        agent::Error::refused(&why, None).report(Some(&options.job.to_string()));
    } else {
        let said = ctl::detail(&why).unwrap_or_else(|| why.code.text());
        crate::complain!(CMD, "job {}: {said}", options.job);
    }
    Ok(1)
}

/// Runs the command and returns its exit status.
#[must_use]
pub fn run(args: Vec<String>) -> i32 {
    let options = match parse(args, |name| std::env::var(name).ok()) {
        Ok(options) => options,
        Err(stop) => return stop.report(),
    };
    if options.json {
        agent::as_slurm();
    }
    let target = match multi::single(CMD, options.clusters.as_deref()) {
        Ok(target) => target,
        Err(status) => return status,
    };
    let done = if options.entries.is_empty() {
        print(&target, &options)
    } else {
        record(&target, &options)
    };
    done.unwrap_or_else(|why| {
        crate::complain!(CMD, "{why}");
        1
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(line: &str, job: Option<&str>) -> Result<Options, Stop> {
        let args = line.split_whitespace().map(str::to_owned).collect();
        parse(args, |name| {
            job.filter(|_| name == "SLURM_JOB_ID").map(str::to_owned)
        })
    }

    #[test]
    fn a_job_records_names_and_values() {
        let options = read("loss=0.5 loss=0.4 model=a=b gone=", Some("7"))
            .ok()
            .unwrap();
        assert_eq!(options.job.to_string(), "7");
        let said: Vec<(&str, &str)> = options.entries.iter().map(|(k, v)| (&**k, &**v)).collect();
        assert_eq!(said, [("loss", "0.4"), ("model", "a=b"), ("gone", "")]);
        let options = read("--job=12_3", None).ok().unwrap();
        assert_eq!(options.job.to_string(), "12_3");
        for (wrong, job) in [("loss=1", None), ("loss", Some("7")), ("a b=1", Some("7"))] {
            assert!(matches!(read(wrong, job), Err(Stop::Fail(_))), "{wrong}");
        }
    }

    #[test]
    fn a_task_of_an_array_speaks_for_itself_alone() {
        // The first task has the id of the array.
        let vars = |name: &str| {
            let value = match name {
                "SLURM_JOB_ID" | "SLURM_ARRAY_JOB_ID" => "4",
                "SLURM_ARRAY_TASK_ID" => "0",
                _ => return None,
            };
            Some(value.to_owned())
        };
        let options = parse(vec!["loss=1".into()], vars).ok().unwrap();
        assert_eq!(options.job.to_string(), "4_0");
    }
}
