//! `purr undo`: takes back a cancellation.

use std::fmt::Write as _;

use purr_conf::grammar;
use purr_core::msg::{ApiError, Back, JobSel, Reply, Request, Restored};

use crate::agent;
use crate::args::Args;
use crate::ctl::{self, CtlError, Target};
use crate::json::Json;
use crate::{Stop, multi, text};

const CMD: &str = "purr undo";

const OPTIONS: &str = "clusters=M json? help:h version:V";

const HELP: &str = "\
Usage: purr undo [--json] [JOBID...]

Takes back a cancellation. A job that had not run waits again where it did, with its id,
priority and age. One that had run is queued again and starts from the beginning, as after
`scontrol requeue`. Jobs that were cancelled because they waited for one of these come back
with it. Without ids, what you cancelled last. The site can set UndoWindow to limit
how long you have or to turn undo off. Otherwise you can undo while the job is retained.

  -M, --clusters=NAME   of this cluster
      --json            JSON
";

struct Options {
    jobs: Vec<JobSel>,
    clusters: Option<String>,
    json: bool,
}

fn parse(args: Vec<String>) -> Result<Options, Stop> {
    let args = Args::command(CMD, OPTIONS, HELP, args, &[])?;
    let fail = |m: String| Stop::error(CMD, m);
    let words = args
        .operands
        .iter()
        .map(|word| grammar::job_items(word).map_err(|why| Stop::error(CMD, why)))
        .collect::<Result<Vec<_>, _>>()?;
    let jobs = words
        .into_iter()
        .flatten()
        .map(|word| grammar::job_sel(word).map_err(|_| fail(format!("Invalid job id: {word}"))));
    Ok(Options {
        jobs: jobs.collect::<Result<_, _>>()?,
        clusters: args.get("clusters").map(str::to_owned),
        json: args.has("json"),
    })
}

/// `12`, or `12_3` for a task of an array.
fn label(job: &Restored) -> String {
    job.array
        .map_or_else(|| job.job.to_string(), |a| format!("{}_{}", a.base, a.task))
}

/// What became of each job, in a line each.
fn words(back: &[Restored]) -> String {
    let mut out = String::new();
    for job in back {
        let who = format!("job {} ({})", label(job), text::safe(&job.name));
        let what = match (job.how, job.after) {
            (_, Some(after)) => {
                format!("{who} is back too; it was cancelled because it waited for job {after}")
            }
            (Back::Waiting, None) => format!("{who} is back in the queue, where it was"),
            (Back::Restarted, None) => format!(
                "{who} had run when it was cancelled: it is queued again and starts from the \
                 beginning"
            ),
            (Back::Stopping, None) => format!(
                "{who} is still ending: once it is gone it is queued again and starts from the \
                 beginning"
            ),
        };
        let _ = writeln!(out, "{what}");
    }
    out
}

fn job(j: &mut Json, job: &Restored) {
    j.raw("job_id", job.job);
    if let Some(a) = job.array {
        j.raw("array_job_id", a.base);
        j.raw("array_task_id", a.task);
    }
    j.str("name", &job.name);
    let how = match job.how {
        Back::Waiting => "waiting",
        Back::Restarted => "restarted",
        Back::Stopping => "stopping",
    };
    j.str("how", how);
    if let Some(after) = job.after {
        j.raw("after", after);
    }
}

/// The lines for a program, one job each, or the whole as one document.
fn json(back: &[Restored], failed: &[(JobSel, ApiError)], compact: bool) -> String {
    if compact {
        return back.iter().map(|b| Json::compact(|j| job(j, b))).collect();
    }
    Json::document(|j| {
        j.arr("jobs", |j| {
            for b in back {
                j.obj("", |j| job(j, b));
            }
        });
        j.arr("errors", |j| {
            for (sel, why) in failed {
                j.obj("", |j| {
                    j.str("job_id", &sel.to_string());
                    j.str("code", why.code.name());
                    j.str("message", why.code.text());
                    if let Some(detail) = ctl::detail(why) {
                        j.str("detail", detail);
                    }
                });
            }
        });
    })
}

/// Asks the controller and says what came of it. The status is 1 if anything did not work.
fn undo(cmd: &str, target: &Target, options: &Options) -> Result<i32, CtlError> {
    let request = Request::Undo(options.jobs.clone());
    let (back, failed) = match target.connect()?.request(request)? {
        Reply::Undone { back, failed } => (back, failed),
        Reply::Refused(why) => return Err(CtlError::Refused(why)),
        Reply::Submitted { .. }
        | Reply::Estimate { .. }
        | Reply::Reserved(_)
        | Reply::Failed(_)
        | Reply::Event(_)
        | Reply::Accounted(_)
        | Reply::Service(_)
        | Reply::Sweep(_)
        | Reply::Dispatch(_)
        | Reply::Federation(_)
        | Reply::Artifact(_, _)
        | Reply::TriggerSet(_) => return Err(CtlError::Unexpected),
    };
    let compact = agent::on() && !options.json;
    if options.json || compact {
        crate::emit(&json(&back, &failed, compact));
    } else {
        crate::emit(&words(&back));
    }
    for (sel, why) in &failed {
        if compact {
            agent::Error::refused(why, None).report(Some(&sel.to_string()));
        } else if !options.json {
            let detail = ctl::detail(why).unwrap_or_else(|| why.code.text());
            crate::complain!(cmd, "job {sel}: {detail}");
        }
    }
    Ok(i32::from(!failed.is_empty()))
}

/// Runs the command and returns its exit status.
#[must_use]
pub fn run(args: Vec<String>) -> i32 {
    let options = match parse(args) {
        Ok(options) => options,
        Err(stop) => return stop.report(),
    };
    run_with(CMD, &options)
}

/// The same request and result for the named-job form of `scancel --undo`.
pub(crate) fn scancel(jobs: Vec<JobSel>, clusters: Option<String>) -> i32 {
    run_with(
        "scancel",
        &Options {
            jobs,
            clusters,
            json: false,
        },
    )
}

fn run_with(cmd: &str, options: &Options) -> i32 {
    if options.json {
        agent::as_slurm();
    }
    let target = match multi::single(cmd, options.clusters.as_deref()) {
        Ok(target) => target,
        Err(status) => return status,
    };
    match undo(cmd, &target, options) {
        Ok(status) => status,
        Err(why) => {
            crate::complain!(cmd, "{why}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use purr_core::ids::JobId;
    use purr_core::job::ArrayTask;
    use purr_core::msg::ErrorCode;

    use super::*;

    fn restored(job: u32, how: Back, after: Option<u32>) -> Restored {
        Restored {
            job: JobId(job),
            array: None,
            name: "train\x1b[2J".into(),
            how,
            after: after.map(JobId),
        }
    }

    #[test]
    fn each_job_that_is_back_has_its_line() {
        let mut task = restored(5, Back::Restarted, None);
        task.array = Some(ArrayTask {
            base: JobId(4),
            task: 1,
        });
        let back = [
            restored(3, Back::Waiting, None),
            task,
            restored(7, Back::Stopping, None),
            restored(8, Back::Waiting, Some(3)),
        ];
        assert_eq!(
            words(&back),
            "job 3 (train?[2J) is back in the queue, where it was\n\
             job 4_1 (train?[2J) had run when it was cancelled: it is queued again and starts \
             from the beginning\n\
             job 7 (train?[2J) is still ending: once it is gone it is queued again and starts \
             from the beginning\n\
             job 8 (train?[2J) is back too; it was cancelled because it waited for job 3\n"
        );
        let lines = json(&back[3..], &[], true);
        assert_eq!(
            lines,
            "{\"job_id\":8,\"name\":\"train\\u001b[2J\",\"how\":\"waiting\",\"after\":3}\n"
        );
        let why = ApiError::new(ErrorCode::JobState, "it was not cancelled");
        let document = json(&[], &[(JobSel::job(JobId(2)), why)], false);
        assert!(document.contains("\"code\": \"JOB_STATE\""), "{document}");
        assert!(
            document.contains("\"detail\": \"it was not cancelled\""),
            "{document}"
        );
    }

    #[test]
    fn ids_are_job_ids() {
        let read = |line: &str| parse(line.split_whitespace().map(str::to_owned).collect());
        let ids = |line: &str| read(line).ok().map(|o| o.jobs.len());
        assert_eq!(ids(""), Some(0));
        assert_eq!(ids("3,4_[1-2] 5"), Some(3));
        assert_eq!(ids("3,4_[1,3-4],5"), Some(3));
        assert_eq!(ids("3,,5"), None);
        assert_eq!(ids("x"), None);
    }
}
