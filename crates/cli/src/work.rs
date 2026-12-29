//! Report progress and checkpoint completion from a running batch script.

use purr_core::ids::{JobId, Run};
use purr_core::job::Job;
use purr_core::msg::{Reply, Request};
use purr_core::work::Update;

use crate::json::Json;
use crate::{agent, ctl, multi};

const HELP: &str = "\
Usage: purr progress STEPS [--checkpoint-every N]
       purr checkpoint ID
       purr yield JOBID

Report a cumulative step count from a running job. With --stall-after, the
controller requests a save if this count stops advancing. A repeated count
does not postpone the deadline. Supply a positive checkpoint interval with
the first report to protect work near its next save during policy preemption.

Submit a batch script with --save-and-yield and handle SIGTERM. After saving
the checkpoint, run purr checkpoint ID from the handler and exit. The next
attempt receives the ID in PURR_RESUME_FROM. Without confirmation the job
is held. The application is responsible for making the checkpoint durable.

purr yield asks one such job to save and return its resources.
";

pub(crate) fn own() -> Result<Run, String> {
    let number = |key| std::env::var(key).ok().and_then(|s| s.parse::<u32>().ok());
    let job = number("SLURM_JOB_ID").ok_or("run this command inside a job")?;
    let attempt = match std::env::var_os("SLURM_RESTART_COUNT") {
        None => 0,
        Some(_) => number("SLURM_RESTART_COUNT").ok_or("invalid attempt number")?,
    };
    Ok(Run {
        job: JobId(job),
        attempt,
    })
}

fn send(command: &str, value: &str, every: Option<&str>) -> Result<(), String> {
    let (run, update) = match command {
        "progress" => {
            let steps = value.parse().map_err(|_| "expected a step count")?;
            let update = match every {
                None => Update::Progress(steps),
                Some(n) => Update::Interval(
                    steps,
                    n.parse()
                        .map_err(|_| "expected a positive checkpoint interval")?,
                ),
            };
            (own()?, update)
        }
        "checkpoint" => (own()?, Update::Checkpoint(value.to_owned())),
        _ => {
            let selector = purr_conf::grammar::job_sel(value).map_err(|e| e.to_string())?;
            let target =
                multi::single("purr yield", None).map_err(|_| "choose a single cluster")?;
            let jobs = target
                .connect()
                .and_then(|mut c| c.look_up(vec![selector]))
                .map_err(|e| e.to_string())?;
            let [job] = jobs.jobs.as_slice() else {
                return Err("name one job or one task of an array".into());
            };
            (job.run(), Update::Yield)
        }
    };
    let target = multi::single("purr", None).map_err(|_| "choose a single cluster")?;
    let mut connection = target.connect().map_err(|e| e.to_string())?;
    // The local memory guard signals the script without waiting for a
    // controller round trip. Its notice may cross the first acknowledgement.
    let retry = matches!(update, Update::Checkpoint(_))
        && std::env::var("PURR_COOPERATIVE_GUEST").as_deref() == Ok("1");
    let mut delays = [10, 20, 40, 80, 160, 320].into_iter();
    let reply = loop {
        let reply = connection
            .request(Request::Work {
                run,
                update: update.clone(),
            })
            .map_err(|e| e.to_string())?;
        if retry
            && matches!(&reply,Reply::Refused(e) if e.code==purr_core::msg::ErrorCode::JobState)
            && let Some(ms) = delays.next()
        {
            std::thread::sleep(std::time::Duration::from_millis(ms));
            continue;
        }
        break reply;
    };
    match reply {
        Reply::Failed(errors) if errors.is_empty() => Ok(()),
        Reply::Refused(e) => Err(ctl::detail(&e).unwrap_or_else(|| e.code.text()).into()),
        Reply::Submitted { .. }
        | Reply::Estimate { .. }
        | Reply::Reserved(_)
        | Reply::Failed(_)
        | Reply::Event(_)
        | Reply::Accounted(_)
        | Reply::Undone { .. }
        | Reply::Service(_)
        | Reply::Sweep(_)
        | Reply::Dispatch(_)
        | Reply::Federation(_)
        | Reply::Artifact(_, _)
        | Reply::TriggerSet(_) => Err("unexpected response from controller".into()),
    }
}

/// Runs `purr progress`, `purr checkpoint` or `purr yield`.
#[must_use]
pub fn run(command: &str, args: &[String]) -> i32 {
    let (value, every) = match args {
        [value] => (value, None),
        [value, flag, every] if command == "progress" && flag == "--checkpoint-every" => {
            (value, Some(every.as_str()))
        }
        [value, interval]
            if command == "progress" && interval.starts_with("--checkpoint-every=") =>
        {
            (value, interval.strip_prefix("--checkpoint-every="))
        }
        _ => {
            crate::emit(HELP);
            return 1;
        }
    };
    if matches!(value.as_str(), "-h" | "--help") {
        crate::emit(HELP);
        return 0;
    }
    match send(command, value, every) {
        Ok(()) => {
            if agent::on() {
                agent::ok();
            }
            0
        }
        Err(why) => {
            crate::complain!("purr", "{command}: {why}");
            1
        }
    }
}

pub(crate) fn progress(j: &mut Json, p: purr_core::work::Progress) {
    j.raw("steps", p.steps);
    if let Some(n) = p.every {
        j.raw("checkpoint_every", n);
        j.raw("steps_to_checkpoint", n.get() - p.steps % n);
    }
    if let Some(rate) = p.rate {
        j.raw("milli_steps_per_second", rate);
    }
}

/// Only extend the document when a job has opted in or sent reports.
pub(crate) fn warning(j: &mut Json, warning: purr_core::work::Warning) {
    use purr_core::work::Symptom;
    j.str("symptom", warning.symptom.label());
    j.raw("node_index", warning.node.0);
    j.raw("observed_ms", warning.at.0);
    match warning.symptom {
        Symptom::Clock(device, mhz) => {
            j.raw("device", device);
            j.raw("clock_mhz", mhz);
        }
        Symptom::Launch(id, ms) | Symptom::Fence(id, ms) => {
            j.str("step", &crate::phases::step(id));
            j.raw("elapsed_ms", ms);
        }
    }
}

pub(crate) fn idle_warning(j: &mut Json, item: purr_core::work::IdleWarning) {
    j.raw("observed_ms", item.at.0);
    j.raw("idle_ms", item.observed.0);
    j.raw("warning_ms", item.threshold.0);
    if let Some(end) = item.limit {
        j.raw("limit_ms", end.0);
    }
}

pub(crate) fn fields(j: &mut Json, job: &Job) {
    if job.spec.save_and_yield {
        j.raw("save_and_yield", true);
    }
    if let Some(interval) = job.spec.stall_after {
        j.raw("stall_after_s", interval.secs());
    }
    let Some(work) = &job.work else { return };
    if let Some(item) = work.idle_warning {
        j.obj("gpu_idle_warning", |j| idle_warning(j, item));
    }
    if job.spec.save_and_yield && job.alloc.as_ref().is_some_and(|a| a.guest) {
        j.raw("guest_frozen", !work.pause.nodes.is_empty());
        j.raw("guest_frozen_nodes", work.pause.nodes.len());
        j.raw("guest_completed_pause_ms", work.pause.total.0);
    }
    if !work.warnings.is_empty() {
        j.arr("warnings", |j| {
            for item in &work.warnings {
                j.obj("", |j| warning(j, *item));
            }
        });
    }
    if let Some(m) = work.relocation {
        j.obj("relocation", |j| {
            j.raw("attempt", m.attempt);
            j.raw("for_job", m.target.job.0);
            j.raw("for_attempt", m.target.attempt);
            j.raw("source_node_index", m.source.0);
            j.raw("planned_node_index", m.destination.0);
            j.raw("until_ms", m.until.0);
        });
    }
    if let Some(p) = work.sample(job.attempt) {
        j.obj("progress", |j| {
            progress(j, p);
            j.raw("at_ms", p.at.0);
        });
    }
    if let Some(attempt) = work.stalled {
        j.raw("stalled_attempt", attempt);
    }
    if let Some(attempt) = work.reclaimed {
        j.raw("gpu_reclaimed_attempt", attempt);
    }
    if let Some(d) = work.displaced {
        j.obj("preemption", |j| {
            j.raw("attempt", d.attempt);
            j.raw("for_job", d.for_run.job.0);
            j.raw("for_attempt", d.for_run.attempt);
            j.str("mode", d.action.name());
        });
    }
    if let Some(c) = &work.checkpoint {
        j.obj("checkpoint", |j| {
            j.str("id", &c.id);
            j.raw("attempt", c.attempt);
            j.raw("at_ms", c.at.0);
        });
    }
}
