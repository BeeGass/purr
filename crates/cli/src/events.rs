//! `purr events`: what happens in the cluster, as lines of JSON.

mod otlp;

use std::io::{ErrorKind, Write};

use purr_conf::grammar;
use purr_core::cluster::{NodeAdmin, PartitionState};
use purr_core::job::{EndCause, Exit};
use purr_core::news::{News, NewsFilter, NewsView, Step, What};
use purr_core::scope::End;
use purr_core::view::{Answer, Query};
use purr_core::work::Notice;

use crate::agent;
use crate::args::{self, Args};
use crate::ctl::{CtlError, Target};
use crate::facts::People;
use crate::json::Json;
use crate::{Stop, multi};

const CMD: &str = "purr events";

const OPTIONS: &str = "clusters=M follow:f jobs=j since= user=u otlp= help:h version:V +scope=";

const HELP: &str = "\
Usage: purr events [OPTIONS]

Prints what happens to jobs, nodes and partitions, one JSON object a line and in the order in
which it happened. Each has a \"position\", the \"time\" in seconds since 1970 and the
\"event\": submitted, held, released, changed, started, suspended, resumed, ending, requeued
finished or restored for a job; node or partition when the state of one was changed.

  -f, --follow          go on with what happens next, also after a restart of the controller
      --since=POSITION  start after this position; with 0, or without --follow, with
                        the last 16384 retained events, including across restarts
  -j, --jobs=JOB,...    only these jobs or arrays
  -u, --user=USER,...   only jobs of these users
  -M, --clusters=NAME   of this cluster
      --otlp=URL        send each job as a trace, and numbers about the cluster as metrics, to
                        an OpenTelemetry collector (OTLP/JSON over http) instead of printing

Whoever remembers the last position and comes back with it misses nothing. If it was away for
too long, the first line says so: {\"event\":\"gap\",\"from\":POSITION,\"to\":POSITION}. What
is the case now is known to `squeue --json` and `sinfo --json`.
";

struct Options {
    filter: NewsFilter,
    follow: bool,
    clusters: Option<String>,
    otlp: Option<String>,
}

fn parse(args: Vec<String>) -> Result<Options, Stop> {
    let args = Args::command(CMD, OPTIONS, HELP, args, &[])?;
    let fail = |m: String| Stop::error(CMD, m);
    if let Some(word) = args.operands.first() {
        return Err(fail(format!("unexpected argument '{word}'")));
    }
    // Empty items are kept: -j "" from an unset variable is a mistake, not "everything".
    let list = |name| args.get(name).into_iter().flat_map(|l| l.split(','));
    let jobs = list("jobs")
        .map(|word| grammar::job_sel(word).map_err(|_| fail(format!("Invalid job id: {word}"))));
    let uids = list("user").map(|name| {
        let uid = args::whose(name);
        uid.ok_or_else(|| fail(format!("Invalid user: {name}")))
    });
    let since = args.get("since").map(|p| {
        let position = p.parse::<u64>();
        position.map_err(|_| fail(format!("Invalid position: {p}")))
    });
    let follow = args.has("follow");
    Ok(Options {
        filter: NewsFilter {
            since: since.transpose()?.or_else(|| (!follow).then_some(0)),
            jobs: jobs.collect::<Result<_, _>>()?,
            uids: uids.collect::<Result<_, _>>()?,
            scope: args.get("scope").map(agent::within),
        },
        follow,
        clusters: args.get("clusters").map(str::to_owned),
        otlp: args.get("otlp").map(str::to_owned),
    })
}

fn exit(j: &mut Json, exit: Exit) {
    j.raw("exit_code", exit.code);
    j.raw("signal", exit.signal);
}

/// Why the end of a job was ordered, in a word.
fn cause_name(cause: EndCause) -> &'static str {
    match cause {
        EndCause::Done => "done",
        EndCause::Released(_) => "released",
        EndCause::Cancelled(_) => "cancelled",
        EndCause::Requeue { .. } => "requeue",
        EndCause::ClientGone => "client_gone",
        EndCause::NodeFail => "node_fail",
        EndCause::Yield => "yield",
        EndCause::GpuIdle => "gpu_idle",
        EndCause::ScopeEnded => "scope_ended",
        EndCause::UsageLimit => "usage_limit",
    }
}

fn step(j: &mut Json, step: &Step, people: &People) {
    match step {
        Step::Submitted(Some(tasks)) => j.raw("array_tasks", tasks),
        Step::Started {
            partition,
            nodes,
            cpus,
        } => {
            j.str("partition", partition);
            j.str("nodes", nodes);
            j.raw("cpus", cpus);
        }
        Step::Ending(cause) => {
            j.str("cause", cause_name(*cause));
            if let EndCause::Cancelled(by) = cause {
                j.str("by", &people.user(*by));
            }
        }
        Step::Requeued(held) => j.raw("held", held),
        Step::Work(Notice::Advanced(p)) => crate::work::progress(j, *p),
        Step::Work(Notice::Displaced(action)) => j.str("mode", action.name()),
        Step::Work(Notice::Delayed(item)) => crate::work::warning(j, *item),
        Step::Work(Notice::Idle(item)) => crate::work::idle_warning(j, *item),
        Step::Finished {
            state,
            exit: status,
            reason,
        } => {
            j.str("job_state", state.name());
            j.str("reason", reason.name());
            exit(j, *status);
        }
        _ => {}
    }
}

/// What happened, in a word.
pub(crate) fn kind(what: &What) -> &'static str {
    match what {
        What::Job { step, .. } => match step {
            Step::Submitted(_) => "submitted",
            Step::Held => "held",
            Step::Released => "released",
            Step::Changed => "changed",
            Step::Started { .. } => "started",
            Step::Suspended => "suspended",
            Step::Resumed => "resumed",
            Step::Ending(_) => "ending",
            Step::Requeued(_) => "requeued",
            Step::Finished { .. } => "finished",
            Step::Restored => "restored",
            Step::Work(Notice::Advanced(_)) => "progress",
            Step::Work(Notice::Saved) => "checkpoint",
            Step::Work(Notice::Stalled) => "stalled",
            Step::Work(Notice::Reclaimed) => "gpu_reclaimed",
            Step::Work(Notice::Displaced(_)) => "preempting",
            Step::Work(Notice::Moving) => "moving",
            Step::Work(Notice::Delayed(item)) => item.symptom.label(),
            Step::Work(Notice::Idle(_)) => "gpu_idle_warning",
            Step::Work(Notice::IdleCleared) => "gpu_idle_cleared",
            Step::Work(Notice::Paused(true)) => "gpu_paused",
            Step::Work(Notice::Paused(false)) => "gpu_resumed",
        },
        What::Scope { ended: Some(_), .. } => "scope_ended",
        What::Scope { ended: None, .. } => "scope_opened",
        What::Node { .. } => "node",
        What::Partition { .. } => "partition",
    }
}

/// One event as a line of JSON.
pub(crate) fn line(news: &News, people: &People) -> String {
    Json::line(|j| {
        j.raw("position", news.position);
        let (secs, ms) = (news.at.0.div_euclid(1000), news.at.0.rem_euclid(1000));
        j.raw("time", format_args!("{secs}.{ms:03}"));
        j.str("event", kind(&news.what));
        match &news.what {
            What::Job {
                id,
                attempt,
                array,
                name,
                uid,
                scope,
                step: what,
            } => {
                j.raw("job_id", id);
                if let Some(array) = array {
                    j.raw("array_job_id", array.base);
                    j.raw("array_task_id", array.task);
                }
                j.str("name", name);
                j.str("user_name", &people.user(*uid));
                if let Some(scope) = scope {
                    j.str("scope", scope);
                }
                j.raw("restart_cnt", attempt);
                step(j, what, people);
            }
            What::Scope { uid, path, ended } => {
                j.str("scope", path);
                j.str("user_name", &people.user(*uid));
                match ended {
                    Some(End::Stopped(by)) => {
                        j.str("cause", "stopped");
                        j.str("by", &people.user(*by));
                    }
                    Some(End::LeaseExpired) => j.str("cause", "lease_expired"),
                    Some(End::Won(job)) => {
                        j.str("cause", "won");
                        j.raw("job_id", job);
                    }
                    Some(End::Unused) => j.str("cause", "unused"),
                    None => {}
                }
            }
            What::Node {
                name,
                admin,
                reason,
            } => {
                j.str("node", name);
                let state = match admin {
                    NodeAdmin::Up => "UP",
                    NodeAdmin::Drain => "DRAIN",
                    NodeAdmin::Down => "DOWN",
                    NodeAdmin::Soak => "SOAK",
                    NodeAdmin::Quarantine => "QUARANTINE",
                };
                j.str("state", state);
                j.str("reason", reason.as_deref().unwrap_or_default());
            }
            What::Partition { name, state } => {
                j.str("partition", name);
                let state = match state {
                    PartitionState::Up => "UP",
                    PartitionState::Down => "DOWN",
                    PartitionState::Drain => "DRAIN",
                    PartitionState::Inactive => "INACTIVE",
                };
                j.str("state", state);
            }
        }
    })
}

/// The line that says what was not told.
pub(crate) fn gap_line(from: u64, to: u64) -> String {
    Json::line(|j| {
        j.str("event", "gap");
        j.raw("from", from);
        j.raw("to", to);
    })
}

fn lines(view: &NewsView, people: &People) -> String {
    let gap = view.gap.map(|(from, to)| gap_line(from, to));
    let news = view.news.iter().map(|n| line(n, people));
    gap.into_iter().chain(news).collect()
}

/// Gives `take` what the controller tells, once or with `--follow` until it goes or `take`
/// wants no more.
fn listen(
    target: &Target,
    options: &mut Options,
    mut take: impl FnMut(&NewsView) -> bool,
) -> Result<(), CtlError> {
    let mut ctl = target.connect()?;
    let mut answer = ctl.ask(Query::News(options.filter.clone()))?;
    loop {
        let Answer::News(view) = answer else {
            return Err(CtlError::Unexpected);
        };
        if !take(&view) || !options.follow {
            return Ok(());
        }
        options.filter.since = Some(view.position);
        answer = match ctl.answer() {
            // It is being restarted, most likely.
            Err(CtlError::Unreachable(e)) if e.kind() != ErrorKind::InvalidData => {
                ctl = target.connect()?;
                ctl.ask(Query::News(options.filter.clone()))?
            }
            answer => answer?,
        };
    }
}

/// Runs the command and returns its exit status.
#[must_use]
pub fn run(args: Vec<String>) -> i32 {
    let mut options = match parse(args) {
        Ok(options) => options,
        Err(stop) => return stop.report(),
    };
    let target = match multi::single(CMD, options.clusters.as_deref()) {
        Ok(target) => target,
        Err(status) => return status,
    };
    let done = match options.otlp.take() {
        Some(url) => otlp::export(&target, options, &url),
        None => print(&target, &mut options).map_err(|e| e.to_string()),
    };
    match done {
        Ok(()) => 0,
        Err(why) => {
            crate::complain!(CMD, "{why}");
            1
        }
    }
}

/// Prints each event as a line.
fn print(target: &Target, options: &mut Options) -> Result<(), CtlError> {
    let people = People::default();
    listen(target, options, |view| {
        let mut out = std::io::stdout().lock();
        let text = lines(view, &people);
        // False once the reader has gone.
        out.write_all(text.as_bytes())
            .and_then(|()| out.flush())
            .is_ok()
    })
}

#[cfg(test)]
mod tests {
    use purr_core::ids::JobId;
    use purr_core::job::{ArrayTask, JobState, Reason};
    use purr_core::time::Time;

    use super::*;

    fn told(what: What) -> String {
        let news = News {
            position: 7,
            at: Time(1_798_263_583_042),
            what,
        };
        line(&news, &People::default())
    }

    fn job(step: Step, array: Option<ArrayTask>) -> String {
        told(What::Job {
            id: JobId(18),
            attempt: 1,
            array,
            name: "a \"b\"".into(),
            uid: 4_000_000,
            scope: None,
            step,
        })
    }

    #[test]
    fn events_are_lines_of_json() {
        let started = Step::Started {
            partition: "gpu".into(),
            nodes: "n[0-1]".into(),
            cpus: 8,
        };
        let task = Some(ArrayTask {
            base: JobId(17),
            task: 5,
        });
        assert_eq!(
            job(started, task),
            "{\"position\":7,\"time\":1798263583.042,\"event\":\"started\",\"job_id\":18,\
             \"array_job_id\":17,\"array_task_id\":5,\"name\":\"a \\\"b\\\"\",\
             \"user_name\":\"4000000\",\"restart_cnt\":1,\"partition\":\"gpu\",\
             \"nodes\":\"n[0-1]\",\"cpus\":8}\n"
        );
        let finished = Step::Finished {
            state: JobState::Failed,
            exit: Exit { code: 3, signal: 0 },
            reason: Reason::NonZeroExitCode,
        };
        assert!(job(finished, None).ends_with(
            "\"restart_cnt\":1,\"job_state\":\"FAILED\",\"reason\":\"NonZeroExitCode\",\
             \"exit_code\":3,\"signal\":0}\n"
        ));
        let cancelled = Step::Ending(EndCause::Cancelled(4_000_001));
        let cancelled = job(cancelled, None);
        assert!(cancelled.ends_with("\"cause\":\"cancelled\",\"by\":\"4000001\"}\n"));
        let down = told(What::Node {
            name: "n3".into(),
            admin: NodeAdmin::Down,
            reason: Some("Not responding".into()),
        });
        assert_eq!(
            down,
            "{\"position\":7,\"time\":1798263583.042,\"event\":\"node\",\"node\":\"n3\",\
             \"state\":\"DOWN\",\"reason\":\"Not responding\"}\n"
        );
        let gap = NewsView {
            position: 9,
            gap: Some((2, 6)),
            news: Vec::new(),
        };
        let gap = lines(&gap, &People::default());
        assert_eq!(gap, "{\"event\":\"gap\",\"from\":2,\"to\":6}\n");
    }

    #[test]
    fn one_can_follow_from_now_or_from_a_position() {
        let read = |line: &str| parse(line.split_whitespace().map(str::to_owned).collect());
        let filter = |line: &str| read(line).map_err(|_| line.to_owned()).unwrap().filter;
        assert_eq!(filter("").since, Some(0));
        assert_eq!(filter("-f").since, None);
        assert_eq!(filter("-f --since=12").since, Some(12));
        let some = filter("-j 3,4_[1-2] -u 0,17");
        assert_eq!((some.jobs.len(), some.uids), (2, vec![0, 17]));
        for wrong in [
            "-j x",
            "--since=-1",
            "more",
            "-u nobody-of-this-name",
            "--jobs=",
            "--user=",
        ] {
            assert!(matches!(read(wrong), Err(Stop::Fail(_))), "{wrong}");
        }
    }
}
