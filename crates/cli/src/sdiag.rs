//! sdiag: the controller's counters, under Slurm's headings where they mean the same.

use std::fmt::Write;

use purr_core::time::Time;
use purr_core::view::{Answer, Query, StatsView};
use purr_net::ClientMsg;

use crate::agent;
use crate::args::Args;
use crate::ctl::{CtlError, Target};
use crate::json::{Json, Num};
use crate::{Stop, multi, text};

const OPTIONS: &str = "all:a no-trunc: reset:r sort-by-id:i sort-by-time:t sort-by-time2:T cluster=M \
clusters= json? yaml? help:h usage: version:V";

const HELP: &str = "\
Usage: sdiag [options]
  -a, --all             all counters (the default)
  -r, --reset           start the counters anew; for operators
  -i, --sort-by-id      sort requests by name
  -t, --sort-by-time    sort requests by total time
  -T, --sort-by-time2   sort requests by average time
  -M, --cluster=name    the cluster to ask
      --json            JSON
  -h, --help            this text
  -V, --version         the version
";

/// The order of the requests; by count unless asked otherwise.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Sort {
    #[default]
    Count,
    Name,
    Total,
    Average,
}

/// Figures worked out from the counters.
struct Figures {
    /// Scheduling passes of both kinds.
    passes: u64,
    mean_us: u64,
    depth: u64,
    per_minute: u64,
    /// Requests as (name, count, total and mean microseconds), sorted.
    requests: Vec<(String, u64, u64, u64)>,
}

fn figures(stats: &StatsView, sort: Sort) -> Figures {
    let passes = stats.sched.full_passes + stats.sched.continued;
    let minutes = ((stats.now - stats.started).secs() / 60).max(1);
    let each = stats.requests.iter().map(|(name, count, total)| {
        let mean = total.checked_div(*count).unwrap_or(0);
        (name.clone(), *count, *total, mean)
    });
    let mut requests: Vec<_> = each.collect();
    requests.sort_by(|a, b| {
        let by_name = a.0.cmp(&b.0);
        let largest = |a: u64, b: u64| b.cmp(&a);
        match sort {
            Sort::Count => largest(a.1, b.1),
            Sort::Total => largest(a.2, b.2),
            Sort::Average => largest(a.3, b.3),
            Sort::Name => by_name,
        }
        .then(by_name)
    });
    Figures {
        passes,
        mean_us: stats.sched_us[2].checked_div(passes).unwrap_or(0),
        depth: stats.sched.examined.checked_div(passes).unwrap_or(0),
        per_minute: passes / minutes.unsigned_abs(),
        requests,
    }
}

fn banner(t: Time) -> String {
    format!("{} ({})", text::date_banner(t), t.secs())
}

fn render(stats: &StatsView, sort: Sort) -> String {
    let f = figures(stats, sort);
    let rule = "*".repeat(55);
    let [last, longest, _] = stats.sched_us;
    let [batches, bytes, sync_us] = stats.log;
    let mut out = format!(
        "{rule}\nsdiag output at {}\nData since      {}\n{rule}\n",
        banner(stats.now),
        banner(stats.started),
    );
    let _ = write!(
        out,
        "Server memory (KB):   {}\n\n\
         Jobs submitted: {}\nJobs started:   {}\nJobs finished:  {}\n\n\
         Job states ts:  {}\nJobs pending:   {}\nJobs running:   {}\n\n\
         Main schedule statistics (microseconds):\n\
         \tLast cycle:   {last}\n\tMax cycle:    {longest}\n\tTotal cycles: {}\n\
         \tMean cycle:   {}\n\tMean depth cycle:  {}\n\tCycles per minute: {}\n\
         \tLast queue length: {}\n\n",
        stats.rss_kb,
        stats.submitted,
        stats.started_jobs,
        stats.finished,
        banner(stats.now),
        stats.pending,
        stats.running,
        f.passes,
        f.mean_us,
        f.depth,
        f.per_minute,
        stats.queued,
    );
    let _ = write!(
        out,
        "Scheduler passes\n\
         \tFrom the head of the queue: {}\n\tContinued: {}\n\tQueue entries examined: {}\n\
         \tSettled by a remembered failure: {}\n\tPlans made: {}\n\n\
         State log\n\
         \tBatches written: {batches}\n\tBytes written: {bytes}\n\tMean sync time: {}\n\n\
         Remote Procedure Call statistics by message type\n",
        stats.sched.full_passes,
        stats.sched.continued,
        stats.sched.examined,
        stats.sched.remembered,
        stats.sched.planned,
        sync_us.checked_div(batches).unwrap_or(0),
    );
    for (name, count, total, mean) in f.requests {
        let _ = writeln!(
            out,
            "\t{name:<40} count:{count:<6} ave_time:{mean:<6} total_time:{total}"
        );
    }
    let m = stats.mail;
    if m != purr_core::mail::Summary::default() {
        let _ = writeln!(
            out,
            "\nJob mail (durable totals)\n\tPending: {}\n\tAccepted by MailProg: {}\n\tExhausted: {}\n\tUncertain attempts: {}\n\tDropped: {}",
            m.pending, m.accepted, m.failed, m.uncertain, m.dropped
        );
    }
    out
}

fn json(stats: &StatsView, cluster: &str, compact: bool) -> String {
    Json::shaped(compact, |j| {
        members(j, stats);
        j.trailer(&["sdiag"], cluster);
    })
}

/// The `statistics` member of the document.
pub(crate) fn members(j: &mut Json, stats: &StatsView) {
    let f = figures(stats, Sort::Count);
    let at = |t: Time| Num::from(Some(t.secs()));
    let [last, longest, total] = stats.sched_us;
    j.obj("statistics", |j| {
        j.num("req_time", at(stats.now));
        j.num("req_time_start", at(stats.started));
        for (key, value) in [
            ("jobs_submitted", stats.submitted),
            ("jobs_started", stats.started_jobs),
            ("jobs_completed", stats.finished),
            ("jobs_pending", stats.pending),
            ("jobs_running", stats.running),
            ("schedule_cycle_last", last),
            ("schedule_cycle_max", longest),
            ("schedule_cycle_sum", total),
            ("schedule_cycle_total", f.passes),
            ("schedule_cycle_mean", f.mean_us),
            ("schedule_cycle_mean_depth", f.depth),
            ("schedule_cycle_per_minute", f.per_minute),
            ("schedule_queue_length", stats.queued),
        ] {
            j.raw(key, value);
        }
        let m = stats.mail;
        j.obj("job_mail", |j| {
            j.raw("pending", m.pending);
            j.raw("accepted_by_program", m.accepted);
            j.raw("exhausted", m.failed);
            j.raw("uncertain_attempts", m.uncertain);
            j.raw("dropped", m.dropped);
        });
        j.arr("rpcs_by_message_type", |j| {
            for (name, count, total, mean) in &f.requests {
                j.obj("", |j| {
                    j.str("message_type", name);
                    j.raw("count", count);
                    j.raw("average_time", mean);
                    j.raw("total_time", total);
                });
            }
        });
    });
}

fn parse(args: Vec<String>) -> Result<Args, Stop> {
    let args = Args::command("sdiag", OPTIONS, HELP, args, &[])?;
    if args.has("yaml") {
        let why = "sdiag: error: --yaml is not supported, use --json\n";
        Err(Stop::Fail(why.to_owned()))
    } else {
        Ok(args)
    }
}

/// Has the controller start its counters anew.
fn reset(target: &Target) -> i32 {
    let done = target
        .connect()
        .and_then(|mut c| c.command(&ClientMsg::ResetStats));
    match done {
        Ok(Ok(())) => {
            if agent::on() {
                agent::ok();
            }
            0
        }
        Ok(Err(why)) => {
            crate::complain!("sdiag", "{why}");
            1
        }
        Err(why) => {
            multi::unreachable("sdiag", target, &why);
            1
        }
    }
}

/// Runs the command and returns its exit status.
#[must_use]
pub fn run(args: Vec<String>) -> i32 {
    let args = match parse(args) {
        Ok(args) => args,
        Err(stop) => return stop.report(),
    };
    let sort = if args.has("sort-by-id") {
        Sort::Name
    } else if args.has("sort-by-time") {
        Sort::Total
    } else if args.has("sort-by-time2") {
        Sort::Average
    } else {
        Sort::Count
    };
    if args.has("json") {
        agent::as_slurm();
    }
    let list = args.get("cluster").or_else(|| args.get("clusters"));
    let list = multi::list(list.map(str::to_owned), &|name| std::env::var(name).ok());
    let target = match multi::select_one("sdiag", list.as_deref(), !args.has("reset")) {
        Ok(target) => target,
        Err(status) => return status,
    };
    if args.has("reset") {
        return reset(&target);
    }
    let answer = target.connect().and_then(|mut c| c.ask(Query::Stats));
    match answer {
        Ok(Answer::Stats(stats)) => {
            let compact = agent::on() && !args.has("json");
            if args.has("json") || compact {
                crate::emit(&json(&stats, &target.name, compact));
            } else {
                crate::emit(&render(&stats, sort));
            }
            0
        }
        Ok(_) => {
            multi::unreachable("sdiag", &target, &CtlError::Unexpected);
            1
        }
        Err(why) => {
            multi::unreachable("sdiag", &target, &why);
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use purr_core::sched::Stats;

    fn stats() -> StatsView {
        let request = |name: &str, count, total| (name.to_owned(), count, total);
        StatsView {
            now: Time::from_secs(1_800_000_600),
            started: Time::from_secs(1_800_000_000),
            sched: Stats {
                full_passes: 15,
                continued: 5,
                examined: 100,
                ..Stats::default()
            },
            sched_us: [7, 90, 400],
            queued: 3,
            requests: vec![request("Jobs", 2, 90), request("Ping", 5, 10)],
            ..StatsView::default()
        }
    }

    #[test]
    fn means_are_over_all_passes_and_requests_are_ordered() {
        let text = render(&stats(), Sort::Count);
        for line in [
            "Jobs submitted: 0\n",
            "\tTotal cycles: 20\n",
            "\tMean cycle:   20\n",
            "\tMean depth cycle:  5\n",
            "\tCycles per minute: 2\n",
            "\tLast queue length: 3\n",
        ] {
            assert!(text.contains(line), "{line:?} in\n{text}");
        }
        let order = |sort| {
            let requests = figures(&stats(), sort).requests;
            requests.into_iter().map(|r| r.0).collect::<Vec<_>>()
        };
        assert_eq!(order(Sort::Count), ["Ping", "Jobs"]);
        assert_eq!(order(Sort::Total), ["Jobs", "Ping"]);
        assert_eq!(order(Sort::Average), ["Jobs", "Ping"]);
        assert_eq!(order(Sort::Name), ["Jobs", "Ping"]);
        let idle = render(&StatsView::default(), Sort::Count);
        assert!(idle.contains("Mean cycle:   0\n"), "{idle}");
    }
}
